# Architecture & Primitive Contract

This file defines the current normative architecture boundaries, single-entry security/safety primitives, and system invariants of `@futuretea/tea-lens`. Update it in the same change whenever module boundaries, primitives, or invariants change.

## Module Boundaries & Dependency Direction

`tea-lens` enforces a strict 6-layer unidirectional architecture (mechanically verified by `tea-guard.yaml` `graph.layer_stacks: core-architecture`, file-level `graph.no_cycles: src-no-cycles`, and `graph.forbid_imports: l1-pure-offline`). Upward imports and file-level cycles are forbidden.

```mermaid
flowchart TD
    server["server (src/daemon/server.rs)<br/>IPC listener, daemon lifecycle, request dispatch"]
    commands["commands (src/commands/**)<br/>5 intent primitives (outline/inspect/impact/check/rename), doctor, daemon CLI"]
    runtime["runtime (src/daemon/ipc.rs, pool.rs, sync.rs, diagnostics.rs, ledger.rs)<br/>IPC client/autostart, worker pool, Disk-First sync, Pull/Push convergence, delta ledger"]
    lsp["lsp (src/lsp/**)<br/>Content-Length framing, async LspClient, message dispatch, backend resolution"]
    analysis["analysis (src/syntax/**, src/completeness.rs)<br/>Pure offline L1 tree-sitter AST, SymbolQuery resolution, whole-word completeness"]
    foundation["foundation (src/protocol.rs, error.rs, workspace.rs, cli.rs, sys_unix.rs)<br/>JSON envelope, exit codes, sanitization, confinement, UTF-16 math, audited OS FFI"]

    server --> commands
    server --> runtime
    server --> lsp
    server --> foundation
    commands --> runtime
    commands --> lsp
    commands --> analysis
    commands --> foundation
    runtime --> lsp
    runtime --> analysis
    runtime --> foundation
    lsp --> foundation
    analysis --> foundation
```

- Entrypoints `src/main.rs` and `src/lib.rs` wire top-level CLI/daemon entrypoints only and contain no domain logic.
- `analysis` (`src/syntax/**`, `src/completeness.rs`) stays 100% pure offline: it never imports `lsp`, `daemon`, or `commands` (`graph.forbid_imports: l1-pure-offline`) and never spawns subprocesses (`pattern: boundary/no-subprocess-in-l1`).
- `src/lsp/dispatch.rs` owns shared LSP RPC state (`SharedState`, `PublishedDiagnostics`, `ServerCapabilitiesSummary`, `LspRpcError`) so `src/lsp/client.rs` and `src/lsp/dispatch.rs` remain strictly acyclic.

## Existing Primitives & Single Gates

All production code under `src/` must route through these single-entry primitives rather than calling underlying OS, filesystem, IPC, or subprocess APIs directly.

| Primitive | Single Entry Path | Invariant Enforced | Forbidden Bypass / Automated Guard |
| --- | --- | --- | --- |
| `private-state-dirs` | `src/lsp/backends.rs` (`ensure_secure_state_dir`) | Creates state and Unix fallback socket dirs with `0o700`, refuses symlinks and non-directories, verifies owner `geteuid()`, and tightens permissive modes before use. | Direct `create_dir_all` anywhere under `src/**` outside `src/lsp/backends.rs` (`tea-guard.yaml`: `primitives: private-state-dirs`). |
| `workspace-confinement` | `src/workspace.rs` (`resolve_in_workspace`, `canonicalize_existing_path`, `read_source_bounded`, `read_confined_source`, `read_confined_bounded`) | Confines every target/LSP path strictly inside canonical workspace root, enforces regular-file + `Read::take` caps (4 MiB source / custom cap for `compile_commands.json`), and when `refuse_symlinks = true`, walks every component inside workspace (including OS symlink aliases like `/var` → `/private/var`) to block leaf symlinks, symlinked ancestor dirs, and `..` traversal. | Direct `canonicalize(` or `fs::read_to_string(` anywhere under `src/**` outside `src/workspace.rs` (`tea-guard.yaml`: `primitives: workspace-confinement`, `bounded-source-reads`). |
| `strict-utf16-offsets` | `src/workspace.rs` (`lsp_pos_to_byte_offset_checked`, `utf8_byte_to_utf16_col`) | Validates line bounds, UTF-16 EOL bounds, and surrogate-pair boundaries so out-of-range LSP edit positions fail cleanly instead of clamping to EOF/EOL and corrupting files. | Using unchecked `lsp_pos_to_byte_offset` for mutating edits (`rename_apply.rs` must call `lsp_pos_to_byte_offset_checked`). |
| `atomic-rename-writes` | `src/commands/rename_apply.rs` (`parse_workspace_edit`, `apply_edits_in_memory`, `commit_writes_atomically`) | Rejects `documentChanges` file resource ops and unrecognized entries, verifies `textDocument.version`, enforces pre-commit SHA-256 staleness checks, creates `0o600` temp files in the target directory, verifies non-symlink immediately before `fs::rename`, and rolls back all prior files on error. | Direct `fs::rename(` anywhere under `src/**` outside `src/commands/rename_apply.rs` (`tea-guard.yaml`: `primitives: atomic-rename-writes`). |
| `ipc-socket-entry` | `src/daemon/ipc.rs` (`verify_socket_endpoint_security`, `secure_bound_socket`, `cleanup_stale_socket`, `send_ipc_request`, `request_with_autostart`), `src/daemon/server.rs` (`acquire_daemon_lock`) | UID-scoped `/tmp` fallbacks, `umask(0o077)`, `0o600` + UID + socket-type + non-symlink verification before connect/unlink, exclusive OS `File::try_lock()` on `daemon.lock`, and 32 MiB IPC line cap. | Importing `interprocess` outside `src/daemon/ipc.rs` and `src/daemon/server.rs` (`tea-guard.yaml`: `primitives: ipc-socket-entry`). |
| `audited-unix-ffi` | `src/sys_unix.rs` (`current_euid`, `restrict_process_umask`, `configure_detached_session`, `configure_detached_windows`) | Single audited OS FFI boundary with portable `PosixModeT` (`u16` on macOS/BSD, `u32` on Linux) on Unix, and `SetHandleInformation` (`HANDLE_FLAG_INHERIT` clearing) + `CREATE_NEW_PROCESS_GROUP \| DETACHED_PROCESS` on Windows so detached daemons never inherit parent stdio pipes. Zero `unsafe` anywhere else in `src/`. | Any `unsafe` syntax in `src/**` outside `src/sys_unix.rs` (`tea-guard.yaml`: `pattern: safety/no-unsafe`). |
| `lsp-stdio-framing` | `src/lsp/transport.rs` (`read_lsp_message`, `write_lsp_message`), `src/lsp/client.rs` (`LspClient`) | Enforces 8 KiB header-line cap and 32 MiB payload cap, routes all stdin writes (including server-request replies) through a non-blocking `mpsc` writer task to prevent bidirectional pipe deadlocks, drains stderr lossily as raw bytes, cancels timed-out requests via `$/cancelRequest`, and retries `ContentModified (-32801)` with bounded backoff. | Inline stdin writes from the stdout demux loop or unframed writes to child LSP stdio. |
| `trusted-backend-resolution` | `src/lsp/backends.rs` + `src/lsp/registry.rs` (`resolve_backend`, `resolve_backend_with_opts`, `detect_compiler_binary`, `detect_compiler_binary_with_opts`) | Searches `PATH` and trusted home/system toolchains first (isolating `jdtls -data` under `state_dir/jdtls-data/<hash>` and passing `clangd --compile-commands-dir` for CMake `build/`), probes auto-detected `rustup`/`asdf`/`mise` shims before claiming readiness, treats explicit `TEA_LENS_*_LSP` / `config.json` overrides as authoritative (no silent fallback), and keeps workspace bins (`node_modules/.bin`, `.venv/{bin,Scripts}`, `venv/{bin,Scripts}`) disabled unless explicitly opted in globally (`TEA_LENS_ALLOW_WORKSPACE_BINS=1` / `allow_workspace_bins: true`) or per-request (`--allow-workspace-bins` / IPC `allow_workspace_bins: true`, strictly scoped to that workspace and evicted immediately on trust revocation in `WorkerPool`). | Preferring untrusted workspace `node_modules/.bin`, `.venv/bin`, or `./mvnw`/`./gradlew` by default, leaking workspace-bin trust across workspaces in a shared daemon, or invoking shell wrappers (`tea-guard.yaml`: `pattern: safety/no-shell-exec`). |
| `terminal-sanitization` | `src/error.rs` (`sanitize_inline`, `sanitize_line_preserve_indent`) | Strips ANSI CSI/OSC escapes, C0/C1 controls, and Unicode BiDi overrides from untrusted code snippets, diagnostics, daemon logs, and human CLI error output. | Printing unsanitized repository code, LSP diagnostics, or daemon log lines to human output. |

## Key System Invariants

- **Zero-daemon L1 fast path**: `tea-lens outline`, `tea-lens check --workspace`, and `tea-lens daemon endpoint` never spawn the detached daemon; `tea-lens doctor` probes daemon status read-only without starting it. `DaemonRequest::Outline` also runs pure L1 in-daemon for zero-spawn IPC clients when a daemon is already warm.
- **Explicit completeness & truthfulness**: Every response carries `confidence: exact | partial | warming | textual`. `impact` classifies non-implementation references via Tree-sitter AST (`src/syntax/classify.rs`) into `callers` (invocations/constructors/macros/JSX renders), `tests` (test files and inline test contexts such as Rust `#[cfg(test)]` / `#[test]`, Java `@Test`, Python `test_*`, Go `Test*(t *testing.T)`), `imports`, and `references` (type annotations, function values, declarations, and fallback hits), preserving full conservation (`total_hits == implementations + callers + tests + imports + references`). `impact` and `rename` cross-check all LSP hits against a Unicode whole-word `.gitignore`-aware scan (filtering comments and non-interpolated string literals via `src/syntax/parser.rs` while preserving code inside template/f-string/Java interpolations, scanning `.svelte`/`.vue`/`.astro` templates textually for TS/JS so SFC references cannot produce false `exact`, and counting multiple occurrences per line) and downgrade to `partial` whenever uncovered code occurrences exist (flagging cross-subproject boundaries when `lang_root != workspace`), the scan hits timeout/match cap, or a real L3 sub-request fails.
- **Safe-by-default semantic rename**: `rename` defaults to dry-run preview (`applied: false`) and returns a deterministic `plan_hash` (SHA-256 over target files and before/after bytes). `--forbid-glob` rejects `--apply` atomically whenever any affected file matches a forbidden pattern (never bypassable by `--force`), `--plan-hash` rejects TOCTOU drift before writing, `--apply` refuses unless `confidence == exact` (or explicit `--force`), never falls back to blind textual rename when no L3 LSP is installed, syncs mutated files back to the worker after commit, and reports `mutated_files`.
- **Disk-First sync & session-isolated drift-resistant delta ledger**: `DiskSyncState` tracks `(version, size, mtime_ns, dev, ino, sha256, synced_diag_seq)`, always hashes explicit targets and files within the 2s racy-mtime window, discovers git changes asynchronously via `git status --porcelain=v1 -z`, and only reloads on bulk-change *deltas* (`> 50`). `DiagnosticsLedger` keys snapshots by `(session_id, canonical_workspace, canonical_file)` with bounded LRU eviction (`<= 64` sessions) and `ResetBaseline` support so main sessions, subagents, and workspace rewinds share one LSP worker pool without cross-polluting delta baselines; diagnostics are fingerprinted by `(rel_path, severity, code, normalized_message, L1_enclosing_symbol, trimmed_source_line)` so shifting lines above an error causes zero false delta churn.
- **Zero-noise delta mode & compact agent formatting**: `--format agent` emits dense, sanitized output tailored for coding agents; `check --delta --quiet-when-clean` emits empty stdout and omits `remaining` items when `!deferred && introduced.is_empty()`.
- **Non-blocking deferred diagnostics**: When Pull or Push diagnostics exceed `--wait-ms`, `check` returns immediately with `deferred: true` and `confidence: warming` without advancing `DiagnosticsLedger`, and Push cached fast-paths require `is_fresh_publish` against `expected_version`/`synced_diag_seq`.
- **Single-owner daemon teardown ordering**: On `daemon stop` or signal shutdown, `run_daemon_server` drops `listener`, unlinks `daemon.sock`, removes `daemon.pid`, and drops `daemon.lock` *before* awaiting slow `pool.stop_all().await`, allowing immediate replacement daemon startup.
- **Pure JSON stdout / structured stderr**: With `--json`, stdout emits only the `ResponseEnvelope<T>` JSON object; errors (including Clap usage errors, exit `1`) emit `JsonErrorEnvelope` exclusively to stderr. Under `check --fail-on-error`, missing required LSP/compiler backends exit `2` alongside real error diagnostics.
