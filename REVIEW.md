> **Consumption Protocol**: Before editing code, read `REVIEW.md` top-down from repo root to the target directory. Before design-sensitive changes or touching module/primitive boundaries, also read `CONTRACT.md`. During review, apply these repo-specific passes and severity calibrations alongside `CONTRACT.md`.

# Repository Review Contract

**Typical Failure Mode**: Silent semantic misses reported as `exact`, corrupted or escaping disk writes during `rename --apply`, local multi-user IPC hijacking or daemon teardown stalls, or bidirectional LSP stdio deadlocks.

## Hard-Won Pitfalls

Real traps hit and paid for in this repository during implementation and independent security review:

1. **Dead `rustup`/`asdf`/`mise` proxy shims (`src/lsp/backends.rs`)**: `~/.cargo/bin/rust-analyzer` exists with `+x` even when the `rust-analyzer` toolchain component is not installed. Auto-detection must probe `--version` (or `version` for shimmed `gopls`) before reporting `"ready"`; conversely, explicit `TEA_LENS_*_LSP` / `config.json` overrides must remain authoritative and never silently fall back to auto-detection when missing.
2. **Bidirectional LSP stdio pipe deadlock (`src/lsp/client.rs`, `src/lsp/dispatch.rs`)**: Writing server-initiated request replies (`workspace/configuration`, `window/workDoneProgress/create`) inline onto a locked `ChildStdin` inside the stdout reader deadlocks whenever a large `didOpen`/`didChange` fills the OS pipe buffer concurrently. All stdin writes must flow through the non-blocking `mpsc` writer task.
3. **Daemon lock teardown ordering & transient socket umask (`src/daemon/server.rs`, `src/daemon/ipc.rs`)**: Holding `daemon.lock` across `pool.stop_all().await` (up to 1.7s per LSP worker) causes immediate post-`daemon stop` commands to fail with `daemon_start_timeout`; always drop `listener`, socket, PID, and `daemon.lock` *before* `stop_all()`. Call `restrict_process_umask()` (`0o077`) at Unix daemon startup so newly bound sockets never briefly expose group/world permissions to concurrent clients.
4. **Disk-First racy mtime, Push `!changed` cache, and bulk-dirty thrashing (`src/daemon/sync.rs`, `src/daemon/diagnostics.rs`)**: Equal-length edits (including same-length `rename --apply`) inside a coarse filesystem mtime tick are silently missed unless `(dev, ino)` is tracked and explicit targets / racy-window files (`<= 2s`) are always SHA-256 hashed. Push-mode `!changed` fast-paths must verify `is_fresh_publish` against `expected_version`/`synced_diag_seq` so still-pending deferred edits never return stale v1 diagnostics as `exact`. Fresh workers must baseline existing dirty files rather than infinitely restarting on repos with `> 50` dirty files.
5. **Silent EOF/EOL clamping & symlink aliases in `rename --apply` (`src/workspace.rs`, `src/commands/rename_apply.rs`)**: Unchecked `lsp_pos_to_byte_offset` silently clamps out-of-range lines/columns to EOF/EOL and appends `new_text` into files; always use `lsp_pos_to_byte_offset_checked`. On macOS, `/var` vs `/private/var` aliases can bypass naive `strip_prefix` checks unless ancestor canonicalization walks every component inside `canon_root` for symlinks.
6. **Tree-sitter grammar drift, UTF-8/UTF-16 offsets, and `#[cfg(...)]` semantics (`src/syntax/classify.rs`, `src/syntax/test_context.rs`, `src/completeness.rs`)**: Never assume Tree-sitter node or field names without verifying against installed `node-types.json` / `to_sexp()` (e.g., TS `instantiation_expression` leaves the callee unlabeled, JS ES2025 has a `using_declaration`, Rust macro bodies parse as `token_tree`, Java `string_literal` wraps `string_interpolation`, C++ template methods parse as `template_method`). Always generate 1-based columns via `utf8_byte_to_utf16_col` (never `chars().count()`), advance hand-written lexers by `char::len_utf8()` with recursion caps, and evaluate Rust `#[cfg(...)]` under Kleene 3-valued logic so `cfg(any(test, unix))` and `cfg(not(test))` stay production code. Any default/unparsed classification must fall back to `references`, never `callers`.

## Repo-Specific Review Passes

Beyond standard code/test review and the verification commands in `AGENTS.md`:

1. **Boundary & `tea-guard` gate**: Confirm `tea-guard check --all --format agent` and `tea-guard test --format agent` both pass (`errors=0`, `unresolved=0`, no unjustified ignores or weakened thresholds), and verify all boundary/primitive changes are reflected in `CONTRACT.md`.
2. **IPC & cross-platform `#[cfg]` symmetry**: Audit `#[cfg(unix)]` and `#[cfg(not(unix))]` / `#[cfg(windows)]` branches in `src/sys_unix.rs`, `src/lsp/backends.rs`, `src/daemon/ipc.rs`, `src/daemon/server.rs`, and `src/commands/rename_apply.rs` for UID/mode/symlink enforcement and single-owner lock hygiene.
3. **LSP & Disk-First state machine**: Verify no lock is held across slow I/O (`WorkerPool` map lock dropped before worker mutex; active `Arc::strong_count > 1` workers immune to LRU eviction/reaping), `watch` channels prevent lost wakeups, timeouts map to `lsp_timeout` (`retryable: true`), and `git status` uses async NUL-delimited `-z` parsing.
4. **Completeness & rename safety gates**: Confirm `confidence` downgrades truthfully on uncovered occurrences, scan truncation, indexing, or L3 sub-request failure; confirm `rename --apply` rejects non-`exact` (without `--force`), `documentChanges` resource ops, version mismatches, concurrent disk edits, and workspace/symlink escapes.

## Severity Calibration

Differences from generic P0/P1/P2 definitions for this repository:

- **P0 (Blocker)**: Local IPC socket hijacking/fail-open permissions; file corruption, symlink/workspace escape, or partial un-rolled-back writes in `rename --apply`; LSP stdio/daemon deadlocks; executing untrusted workspace binaries by default on read-only commands.
- **P1 (Must Fix)**: Bypassing a `CONTRACT.md` single-entry primitive or upward layer import; false `confidence: "exact"` when completeness/indexing/L3 failed or stale diagnostics were served; daemon lifecycle races (`daemon stop` / restart thrashing / premature worker eviction); missing ANSI/BiDi sanitization on untrusted human output; broken CLI exit code or `--json` envelope contracts.
- **P2 (Advisory)**: Maintainability polish within `tea-guard` budgets, minor portability refinements, or contract wording clarifications.

## Skip Paths

- `Cargo.lock` (machine-generated lockfile; audit only for non-`crates.io` sources or license changes)
- `target/` (Cargo build artifacts)
- `.tea-guard/tests/` (intentional `pass/` and `fail/` rule test fixtures)
