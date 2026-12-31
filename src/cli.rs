use clap::{Parser, Subcommand};

use crate::protocol::OutputFormat;

#[derive(Debug, Parser)]
#[command(
    name = "tea-lens",
    version,
    about = "Agent-native code intelligence CLI & semantic daemon (symbol-first queries, delta diagnostics, explicit completeness)"
)]
pub struct Cli {
    /// Emit pure JSON to stdout (alias for `--format json`; warnings and errors go to stderr).
    #[arg(long, global = true)]
    pub json: bool,

    /// Output format (`human`, `agent`, or `json`).
    #[arg(long, value_enum, default_value_t = OutputFormat::Human, global = true)]
    pub format: OutputFormat,

    /// Workspace directory override (defaults to current working directory).
    #[arg(short = 'C', long = "root", global = true)]
    pub root: Option<String>,

    /// Opt in to searching workspace bins (`node_modules/.bin`, `.venv/bin`, `vendor/bin`) for this invocation only (trusted repos).
    #[arg(long, global = true)]
    pub allow_workspace_bins: bool,

    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    pub fn effective_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            self.format
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Fast L1 AST outline of a file or directory (zero daemon startup).
    Outline {
        /// Target file or directory path (defaults to current directory).
        #[arg(default_value = ".")]
        path: String,
        /// Show exported/public symbols only.
        #[arg(long)]
        exported: bool,
        /// Maximum symbols shown per file.
        #[arg(long, default_value_t = 60)]
        max_items: usize,
        /// Maximum files scanned when outlining a directory.
        #[arg(long, default_value_t = 40)]
        max_files: usize,
    },

    /// Single-shot symbol bundle: definition, signature/docs, bounded snippet, implementations, and reference count.
    Inspect {
        /// Symbol target (`file[:line]::[Container.]Symbol[#N]` or unambiguous bare `Symbol`).
        target: String,
        /// Number of source snippet lines to include around the definition.
        #[arg(long, default_value_t = 12)]
        context_lines: usize,
        /// L3 query timeout in milliseconds.
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
    },

    /// Grouped blast-radius impact analysis (implementations, callers, tests, imports, references) with completeness cross-check.
    Impact {
        /// Symbol target (`file[:line]::[Container.]Symbol[#N]` or unambiguous bare `Symbol`).
        target: String,
        /// Maximum hits shown per group (`implementations`, `callers`, `tests`, `imports`, `references`).
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// L3 query timeout in milliseconds.
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
    },

    /// Disk-first diagnostics check (incremental delta via daemon, or native compilers via --workspace).
    Check {
        /// File paths to check (defaults to modified source files in git worktree).
        files: Vec<String>,
        /// Highlight newly introduced and resolved diagnostics since the previous check.
        #[arg(long)]
        delta: bool,
        /// Also check local files that import the target file(s) via L1 import graph.
        #[arg(long)]
        dependents: bool,
        /// Run native project compilers/typecheckers (`go build`, `tsc --noEmit`, `cargo check`, `basedpyright`/`mypy`, `mvn`/`gradle`, `sbt`/`mill`, `swift build`, `phpstan`/`psalm`, `srb`/`steep`, `dotnet build`, `cmake --build`, `luacheck`/`lua-language-server`) concurrently.
        #[arg(long)]
        workspace: bool,
        /// Maximum wait time in milliseconds (defaults to 1200ms for file/delta mode, 60000ms for --workspace).
        #[arg(long)]
        wait_ms: Option<u64>,
        /// Maximum diagnostics listed per section.
        #[arg(long, default_value_t = 20)]
        max_items: usize,
        /// Exit with code 2 when any error diagnostic or failing compiler check is present.
        #[arg(long)]
        fail_on_error: bool,
        /// Optional logical session identifier isolating `--delta` diagnostic baselines.
        #[arg(long)]
        session: Option<String>,
        /// Emit empty output (and omit remaining diagnostics) in `--delta` mode when no new diagnostics were introduced.
        #[arg(long)]
        quiet_when_clean: bool,
        /// Clear cached `--delta` diagnostic baselines for `--session` (scoped to workspace/files if given) and exit.
        #[arg(long)]
        reset_baseline: bool,
    },

    /// Semantic symbol rename (dry-run preview by default; requires --apply to write disk).
    Rename {
        /// Symbol target (`file[:line]::[Container.]Symbol[#N]` or unambiguous bare `Symbol`).
        target: String,
        /// Replacement identifier name.
        new_name: String,
        /// Write validated edits atomically to disk (refuses unless confidence is `exact`, or `--force` is passed).
        #[arg(long)]
        apply: bool,
        /// Allow `--apply` even when completeness confidence is `partial` or `warming`.
        #[arg(long)]
        force: bool,
        /// Refuse `--apply` atomically if any affected file matches a forbidden workspace-relative glob (repeatable).
        #[arg(long = "forbid-glob")]
        forbid_globs: Vec<String>,
        /// Require computed rename `plan_hash` to match this preview hash before `--apply` writes disk.
        #[arg(long = "plan-hash")]
        expected_plan_hash: Option<String>,
        /// L3 rename timeout in milliseconds.
        #[arg(long, default_value_t = 15_000)]
        timeout_ms: u64,
    },

    /// Inspect detected languages, L1 readiness, L3 LSP binaries, and daemon status.
    Doctor,

    /// Manage the shared detached tea-lens semantic daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum DaemonAction {
    /// Show daemon status and active workspace LSP workers.
    Status,
    /// Print resolved state directory and local IPC socket endpoint without starting the daemon.
    Endpoint,
    /// Pre-warm LSP worker(s) for the current workspace.
    Warm {
        /// Restrict warmup to one language (`go`, `ts`, `rust`, `python`, `java`, `kotlin`, `scala`, `swift`, `php`, `ruby`, `csharp`, `c`, `cpp`, `lua`).
        #[arg(long)]
        language: Option<String>,
    },
    /// Restart LSP worker(s) and clear cached diagnostic baselines.
    Reload {
        /// Reload workers across all workspaces instead of only the current workspace.
        #[arg(long)]
        all: bool,
        /// Restrict reload to one language (`go`, `ts`, `rust`, `python`, `java`, `kotlin`, `scala`, `swift`, `php`, `ruby`, `csharp`, `c`, `cpp`, `lua`).
        #[arg(long)]
        language: Option<String>,
    },
    /// Gracefully stop the shared tea-lens daemon and all managed LSP workers.
    Stop,
    /// Print recent lines from the daemon log file.
    Logs {
        #[arg(long, default_value_t = 80)]
        lines: usize,
    },
    /// Internal entrypoint used when spawning the detached daemon process.
    #[command(name = "__serve", hide = true)]
    Serve,
}
