# `@futuretea/tea-lens`

Agent-native code intelligence CLI and detached semantic daemon — built for AI coding agents and developers.

Unlike raw LSP wrappers that force agents to count 0-indexed UTF-16 columns, drown in ungrouped reference dumps, or silently miss callers during partial indexing, `tea-lens` provides **5 intent-level primitives** over a hybrid **L1 (`tree-sitter`) + L3 (persistent LSP daemon)** architecture:

1. **Symbol-first addressing**: `pkg/provider.ts::MagpieProvider.refreshModels` or `pkg/lib.rs:42::compute#2` — zero manual UTF-16 column math.
2. **Disk-First daemon**: automatically synchronizes external disk edits (`git`/editor/agent) via `mtime + size + sha256`, reloads cleanly on manifest/bulk changes, and stays warm across CLI invocations.
3. **Drift-resistant delta diagnostics**: `check --delta` tracks diagnostics by `(file, severity, code, normalized_message, L1_enclosing_symbol, source_line)` so inserting lines above an existing error never creates noisy false positives.
4. **Explicit completeness contract**: every response declares `confidence: "exact" | "partial" | "warming" | "textual"` and cross-checks LSP references/renames against a `.gitignore`-aware whole-word textual scan.
5. **Safe-by-default semantic rename**: dry-run preview by default; `--apply` refuses non-`exact` confidence (unless `--force`), enforces strict workspace confinement + symlink refusal, and writes atomically with full rollback.

## Installation / Build

Requires Rust 1.89+ (`edition = "2024"`):

```bash
cargo build --release
# Binary: target/release/tea-lens
```

Optional L3 semantic backends (auto-detected; `tea-lens` falls back gracefully to L1 `tree-sitter` / textual search when absent):

| Language | Preferred L3 LSP Backend | Install |
|---|---|---|
| Go | `gopls` | `go install golang.org/x/tools/gopls@latest` |
| TypeScript / JS | `tsgo --lsp` (fallback: `typescript-language-server`) | `npm i -g @typescript/native-preview` or `npm i -g typescript-language-server typescript` |
| Rust | `rust-analyzer` | `rustup component add rust-analyzer` |
| Python | `basedpyright-langserver` (fallback: `pyright-langserver`) | `uv tool install basedpyright` or `pipx install basedpyright` or `npm i -g pyright` |
| Java | `jdtls` | `brew install jdtls` (or install Eclipse jdtls on `PATH`) |
| Kotlin | `kotlin-lsp --stdio` (fallback: `kotlin-language-server`) | Install JetBrains `kotlin-lsp` or `brew install kotlin-language-server` |
| Scala | `metals` | `cs install metals` or `brew install scalameta/metals/metals` |
| Swift | `sourcekit-lsp` | Install Xcode / Swift toolchain (`sourcekit-lsp` included) |
| PHP | `intelephense --stdio` (fallback: `phpactor language-server`) | `npm i -g intelephense` or `composer global require phpactor/phpactor` |
| Ruby | `ruby-lsp` (fallback: `solargraph stdio`) | `gem install ruby-lsp` or `gem install solargraph` |
| C# | `roslyn-language-server` (fallback: `csharp-ls`, `OmniSharp`) | `dotnet tool install -g csharp-ls` (or install Roslyn LSP / OmniSharp) |
| C / C++ | `clangd` | `brew install llvm` (macOS) or `apt install clangd` / `winget install LLVM.LLVM` |
| Lua | `lua-language-server` | `brew install lua-language-server` (or install LuaLS on `PATH`) |

## Quick Start

```bash
# 1. Inspect workspace languages, L1 readiness, L3 backends, and daemon state
tea-lens doctor

# 2. Fast L1 AST outline (0ms, never starts daemon)
tea-lens outline src/ --exported

# 3. Single-shot symbol inspection (definition + inferred signature + docs + snippet + impls + ref count)
tea-lens inspect src/lib.rs::compute_score

# 4. Grouped blast-radius analysis (implementations / callers / tests + completeness cross-check)
tea-lens impact src/lib.rs::compute_score

# 5. Incremental delta diagnostics after editing a file (session-isolated, quiet when clean)
tea-lens check src/lib.rs --delta --session main --quiet-when-clean --format agent

# 6. Full workspace native compiler/typecheck (go build / tsc --noEmit / cargo check / basedpyright)
tea-lens check --workspace --fail-on-error

# 7. Semantic rename (dry-run returns plan_hash; --apply verifies plan_hash & --forbid-glob)
tea-lens rename src/lib.rs::compute_score calc_score
tea-lens rename src/lib.rs::compute_score calc_score --apply --plan-hash <hash>
```

All commands support `--format <human|agent|json>` (`--json` is an alias for `--format json`, emitting pure JSON on stdout and structured error JSON on stderr) and `-C, --root <DIR>` to target another workspace directory.

## Daemon Management

The detached daemon starts lazily on the first L3 command (`inspect`, `impact`, `check`, `rename`), isolates workers per `(canonical_worktree_root, language)` with LRU eviction and idle TTL, and stops automatically after extended inactivity.

```bash
tea-lens daemon status
tea-lens daemon endpoint --json
tea-lens daemon warm [--language go|ts|rust|python|java|kotlin|scala|swift|php|ruby|csharp|c|cpp|lua]
tea-lens daemon reload [--all] [--language go|ts|rust|python|java|kotlin|scala|swift|php|ruby|csharp|c|cpp|lua]
tea-lens daemon logs [--lines 80]
tea-lens daemon stop
```

## Configuration & Environment Overrides

- `TEA_LENS_HOME`: Override daemon state directory (socket, PID, logs, `config.json`). Defaults to the platform runtime/cache directory with `0700` permissions.
- `TEA_LENS_GO_LSP`, `TEA_LENS_TS_LSP`, `TEA_LENS_RUST_LSP`, `TEA_LENS_PYTHON_LSP`, `TEA_LENS_JAVA_LSP`, `TEA_LENS_KOTLIN_LSP`, `TEA_LENS_SCALA_LSP`, `TEA_LENS_SWIFT_LSP`, `TEA_LENS_PHP_LSP`, `TEA_LENS_RUBY_LSP`, `TEA_LENS_CSHARP_LSP` (or `TEA_LENS_CS_LSP`), `TEA_LENS_CPP_LSP` (or `TEA_LENS_C_LSP`), `TEA_LENS_LUA_LSP`: Override LSP command + args for a language (e.g. `TEA_LENS_TS_LSP="tsgo --lsp --stdio"`, `TEA_LENS_PYTHON_LSP="basedpyright-langserver --stdio"`, `TEA_LENS_CPP_LSP="clangd --background-index"`).
- `TEA_LENS_ALLOW_WORKSPACE_BINS=1`: Opt in to searching workspace-local `node_modules/.bin`, `.venv/bin` (`venv/bin`), and `vendor/bin` after `PATH` (disabled by default so read-only queries in untrusted repositories never execute repo-supplied binaries).
- `$TEA_LENS_HOME/config.json`: Optional JSON configuration for `idle_ttl_secs`, `max_workers`, `allow_workspace_bins`, and per-language `servers` overrides.

See [docs/protocol.md](docs/protocol.md) for the full JSON response envelope, exit codes, symbol addressing grammar, and A/B agent evaluation protocol.

## License

Apache-2.0
