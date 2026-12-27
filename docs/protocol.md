# `tea-lens` Protocol & Benchmark Specification (v0.1)

## 1. JSON Envelope Contract (`--json`)

Every successful command outputs a single JSON object to `stdout` (schema version `1`):

```json
{
  "schema_version": 1,
  "command": "impact",
  "workspace": "/abs/path/to/repo",
  "language": "rust",
  "backend": "rust-analyzer",
  "confidence": "exact",
  "elapsed_ms": 42,
  "warnings": [],
  "data": {}
}
```

### `confidence` Semantics

| Value | Meaning |
|---|---|
| `exact` | Authoritative L3 backend answered after warmup AND whole-word textual completeness cross-check found no unexplained misses. |
| `partial` | L3 backend answered, but textual cross-check found uncovered code occurrences (listed in `warnings` and `data.completeness.samples`) or one of multiple backends was unavailable. |
| `warming` | L3 backend is still indexing or diagnostic convergence exceeded `--wait-ms` (`deferred: true`). |
| `textual` | No L3 LSP backend installed for this language; response served from L1 `tree-sitter` AST or `.gitignore`-aware textual search. |

### Error Envelope (`stderr` when `--json`)

```json
{
  "error": {
    "code": 1,
    "category": "ambiguous_symbol",
    "message": "Multiple declarations match `handle` in `src/dup.rs`.",
    "retryable": false,
    "hint": "Qualify with `file::Container.Symbol` or `file:line::Symbol`.",
    "candidates": [
      { "file": "src/dup.rs", "line": 2, "col": 17, "kind": "method", "name": "handle", "container": "A", "preview": "impl A { pub fn handle(&self) {} }" }
    ]
  }
}
```

## 2. Exit Codes

| Exit Code | Meaning |
|---:|---|
| `0` | Success (including `rename` dry-run preview and `check` without `--fail-on-error`) |
| `1` | Usage error or ambiguous symbol (with structured `candidates` list) |
| `2` | `check --fail-on-error` found error diagnostics / failing compiler check, or required L3 backend unavailable |
| `3` | Daemon IPC error, LSP process crash, or request timeout |
| `4` | Safety refusal (`rename --apply` on non-`exact` confidence without `--force`, path escaping workspace, symlink target, resource op) |
| `5` | File or symbol not found |
| `130` | Interrupted / cancelled |

## 3. Symbol Addressing Grammar (`<target>`)

Supported target expressions:

- `pkg/provider.ts::maybeSyncDisk` — file + symbol name
- `pkg/provider.ts:112::maybeSyncDisk` — file + 1-indexed line hint + symbol name
- `pkg/provider.ts::MagpieProvider.refreshModels` — file + enclosing container + member
- `pkg/provider.ts:112::maybeSyncDisk#2` — Nth occurrence on line 112 (1-indexed)
- `maybeSyncDisk` — workspace-wide bare symbol (succeeds when unambiguous; otherwise returns exit `1` + candidates)

All positions sent to LSP servers are converted from UTF-8 byte offsets to 0-indexed UTF-16 code units automatically, supporting ASCII, CJK, and surrogate-pair emoji lines.

## 4. Drift-Resistant Delta Diagnostics

`tea-lens check [files...] --delta` maintains a per-`(canonical_workspace, canonical_file)` baseline in the detached daemon. Each diagnostic is fingerprinted as:

```text
sha256(
  relative_path
  | severity
  | code_or_empty
  | normalized_message   (volatile `line N` / `:line:col` tokens replaced with `<loc>`)
  | l1_enclosing_symbol  (innermost tree-sitter declaration covering the line)
  | trimmed_source_line
)[0..16]
```

Multiset diffing (`introduced`, `resolved`) between snapshots eliminates churn when unrelated lines are inserted or deleted above pre-existing diagnostics.

If an LSP server does not converge within `--wait-ms` (default `1200ms`), `check` returns immediately with `deferred: true` and `confidence: "warming"`, leaving the previous baseline intact so the subsequent `check --delta` call delivers the newly converged diff without stalling the agent.

## 5. `tea-eval` A/B Efficacy Benchmark Protocol

Before adding any thin extension integration into `@futuretea/tea`, validate real agent efficiency on 3–5 representative multi-file tasks across Go, TypeScript, and Rust:

### Task Suite
1. **Cross-file interface method rename**: rename a widely used trait/interface method across implementation files and unit tests without breaking callers.
2. **Signature change + blast-radius repair**: add a required parameter to a shared function and repair every call site and test file.
3. **Type-regression diagnosis**: diagnose and fix an indirect type error introduced across imported modules.

### Control vs Treatment
- **Control (Baseline)**: agent equipped with standard `read` / `grep` / `edit` / `bash` tools.
- **Treatment (`tea-lens`)**: same model & prompt, plus `tea-lens` available in `PATH` (`outline`, `inspect`, `impact`, `check --delta`, `rename`).

### Metrics to Record
- **First-try build/test pass rate** (%)
- **Agent turns to completion** (median & p90)
- **Total input + output tokens** (including tool output tokens)
- **Wall-clock latency** (cold daemon vs warm daemon)
- **False-miss rate** (missed callers or unedited references caught by compiler/tests)

Target promotion bar: measurable reduction in turns and/or tokens with equal or higher first-try correctness and zero unflagged missed references.
