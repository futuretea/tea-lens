use serde::{Deserialize, Serialize};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Go,
    TypeScript,
    JavaScript,
    Rust,
    Python,
    Java,
    C,
    Cpp,
}

impl Language {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Go => "go",
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Java => "java",
            Self::C => "c",
            Self::Cpp => "cpp",
        }
    }

    /// Canonical worker language group (TS/JS share one TS server; C/C++ share one `clangd`).
    pub const fn worker_group(self) -> Self {
        match self {
            Self::JavaScript => Self::TypeScript,
            Self::C => Self::Cpp,
            other => other,
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "go" => Some(Self::Go),
            "ts" | "tsx" | "mts" | "cts" => Some(Self::TypeScript),
            "js" | "jsx" | "mjs" | "cjs" => Some(Self::JavaScript),
            "rs" => Some(Self::Rust),
            "py" | "pyi" => Some(Self::Python),
            "java" => Some(Self::Java),
            "c" => Some(Self::C),
            "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "ipp" | "tpp" => Some(Self::Cpp),
            _ => None,
        }
    }

    pub const fn lsp_language_id(self, ext: &str) -> &'static str {
        match self {
            Self::Go => "go",
            Self::Rust => "rust",
            Self::Python => "python",
            Self::Java => "java",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::TypeScript => {
                if ext.eq_ignore_ascii_case("tsx") {
                    "typescriptreact"
                } else {
                    "typescript"
                }
            }
            Self::JavaScript => {
                if ext.eq_ignore_ascii_case("jsx") {
                    "javascriptreact"
                } else {
                    "javascript"
                }
            }
        }
    }

    pub const fn file_extensions(self) -> &'static [&'static str] {
        match self {
            Self::Go => &["go"],
            Self::TypeScript | Self::JavaScript => {
                &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"]
            }
            Self::Rust => &["rs"],
            Self::Python => &["py", "pyi"],
            Self::Java => &["java"],
            Self::C | Self::Cpp => &[
                "c", "h", "cc", "cpp", "cxx", "hpp", "hh", "hxx", "ipp", "tpp",
            ],
        }
    }
}

/// CLI output rendering format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum OutputFormat {
    #[default]
    Human,
    Agent,
    Json,
}

/// First-class semantic completeness contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Exact,
    Partial,
    Warming,
    Textual,
}

impl Confidence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::Partial => "partial",
            Self::Warming => "warming",
            Self::Textual => "textual",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResponseEnvelope<T> {
    pub schema_version: u32,
    pub command: String,
    pub workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub confidence: Confidence,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub data: T,
}

impl<T> ResponseEnvelope<T> {
    pub fn new(
        command: impl Into<String>,
        workspace: impl Into<String>,
        confidence: Confidence,
        elapsed_ms: u64,
        data: T,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            command: command.into(),
            workspace: workspace.into(),
            language: None,
            backend: None,
            confidence,
            elapsed_ms,
            warnings: Vec::new(),
            data,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolCandidate {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutlineItem {
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub exported: bool,
    pub signature: String,
    pub start_line: u32,
    pub end_line: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileOutline {
    pub file: String,
    pub language: String,
    pub total_lines: u32,
    pub total_items: usize,
    pub truncated: bool,
    pub items: Vec<OutlineItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlineData {
    pub files: Vec<FileOutline>,
    pub total_files: usize,
    pub truncated_files: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationHit {
    pub file: String,
    pub line: u32,
    pub col: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InspectData {
    pub symbol: String,
    pub resolved_at: LocationHit,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub definition: Option<LocationHit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    pub implementations: Vec<LocationHit>,
    pub total_implementations: usize,
    pub reference_count: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImpactGroup {
    pub total: usize,
    pub truncated: bool,
    pub items: Vec<LocationHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactData {
    pub symbol: String,
    pub resolved_at: LocationHit,
    pub total_hits: usize,
    pub implementations: ImpactGroup,
    pub callers: ImpactGroup,
    pub tests: ImpactGroup,
    #[serde(default)]
    pub imports: ImpactGroup,
    #[serde(default)]
    pub references: ImpactGroup,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completeness: Option<CompletenessReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletenessReport {
    pub uncovered_count: usize,
    pub uncovered_files: usize,
    pub samples: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

impl DiagnosticSeverity {
    pub const fn from_lsp(val: Option<u64>) -> Self {
        match val {
            Some(1) => Self::Error,
            Some(2) => Self::Warning,
            Some(3) => Self::Info,
            Some(4) => Self::Hint,
            _ => Self::Error,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Hint => "hint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub severity: DiagnosticSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckData {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub checked_files: Vec<String>,
    pub deferred: bool,
    #[serde(default)]
    pub clean: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub introduced: Vec<DiagnosticItem>,
    pub resolved: Vec<DiagnosticItem>,
    pub remaining: Vec<DiagnosticItem>,
    pub remaining_total: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compiler_sections: Vec<CompilerCheckSection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompilerCheckSection {
    pub language: String,
    pub command: String,
    pub exit_code: i32,
    pub ok: bool,
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameFileSummary {
    pub file: String,
    pub edits: usize,
    pub samples: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenameData {
    pub old_name: String,
    pub new_name: String,
    pub applied: bool,
    pub plan_hash: String,
    pub total_files: usize,
    pub total_edits: usize,
    pub files: Vec<RenameFileSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutated_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completeness: Option<CompletenessReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonEndpointData {
    pub state_dir: String,
    pub endpoint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResetBaselineData {
    pub session_id: String,
    pub cleared_entries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendHealth {
    pub language: String,
    pub detected_in_workspace: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_binary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compiler_binary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorData {
    pub l1_tree_sitter: String,
    pub daemon_running: bool,
    pub state_dir: String,
    pub backends: Vec<BackendHealth>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerSummary {
    pub workspace: String,
    pub language: String,
    pub backend: String,
    pub state: String,
    pub opened_docs: usize,
    pub idle_secs: u64,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusData {
    pub running: bool,
    pub pid: Option<u32>,
    pub endpoint: String,
    pub log_path: String,
    pub workers: Vec<WorkerSummary>,
}

/// Heuristic test-file classifier across Go, TypeScript/JS, Rust, Python, Java, and C/C++.
pub fn is_test_file(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    let in_test_dir = lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains("/__tests__/");
    if in_test_dir {
        return true;
    }
    if rel_path.ends_with("IT.java") {
        return true;
    }
    const TEST_SUFFIXES: &[&str] = &[
        "_test.go",
        ".test.ts",
        ".test.tsx",
        ".spec.ts",
        ".spec.tsx",
        ".test.js",
        ".spec.js",
        "_test.rs",
        "_tests.rs",
        "_test.py",
        "test.java",
        "tests.java",
        "_test.c",
        "_test.cc",
        "_test.cpp",
        "_unittest.cc",
        "_unittest.cpp",
    ];
    if TEST_SUFFIXES.iter().any(|s| lower.ends_with(s)) {
        return true;
    }
    file_name.starts_with("test_")
        && matches!(
            file_name.rsplit_once('.').map(|(_, ext)| ext),
            Some("py" | "c" | "cc" | "cpp")
        )
}

/// Directory names always skipped by L1 tree-sitter crawls, completeness scans, and bare-symbol lookup.
pub fn is_ignored_crawl_dir(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | "target"
            | "vendor"
            | "dist"
            | ".git"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".mypy_cache"
            | ".pytest_cache"
            | ".ruff_cache"
            | ".tox"
            | "site-packages"
            | ".gradle"
            | ".mvn"
            | "cmake-build-debug"
            | "cmake-build-release"
            | ".cache"
    )
}
