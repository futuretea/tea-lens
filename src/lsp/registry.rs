use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::protocol::Language;
use crate::workspace::{read_source_bounded, sha256_hex};

/// Custom optional configuration (`$TEA_LENS_HOME/config.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LensConfig {
    #[serde(default)]
    pub idle_ttl_secs: Option<u64>,
    #[serde(default)]
    pub max_workers: Option<usize>,
    /// Explicitly opt in to executing workspace-local bins (`node_modules/.bin`, `.venv/bin`) after `PATH`.
    #[serde(default)]
    pub allow_workspace_bins: bool,
    #[serde(default)]
    pub servers: HashMap<String, ServerOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerOverride {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ResolvedBackend {
    pub name: String,
    pub language: Language,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub supports_tsserver_reload: bool,
    pub from_workspace_bin: bool,
}

#[cfg(unix)]
use crate::sys_unix::current_euid;

pub const DEFAULT_IDLE_TTL_SECS: u64 = 1200; // 20 min
pub const DEFAULT_MAX_WORKERS: usize = 4;

/// Resolve the user-private `tea-lens` state directory (`$TEA_LENS_HOME` or platform runtime/cache dir).
pub fn resolve_state_dir() -> PathBuf {
    if let Ok(explicit) = env::var("TEA_LENS_HOME") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(proj) = ProjectDirs::from("dev", "futuretea", "tea-lens") {
        if let Some(runtime) = proj.runtime_dir() {
            return runtime.to_path_buf();
        }
        return proj.cache_dir().to_path_buf();
    }
    #[cfg(unix)]
    {
        env::temp_dir().join(format!("tea-lens-{}", current_euid()))
    }
    #[cfg(not(unix))]
    {
        env::temp_dir().join("tea-lens")
    }
}

pub fn load_config(state_dir: &Path) -> LensConfig {
    let path = state_dir.join("config.json");
    read_source_bounded(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<LensConfig>(&raw).ok())
        .unwrap_or_default()
}

pub fn env_allows_workspace_bins() -> bool {
    env::var("TEA_LENS_ALLOW_WORKSPACE_BINS")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

pub fn workspace_bins_allowed(config: &LensConfig) -> bool {
    config.allow_workspace_bins || env_allows_workspace_bins()
}

/// Search `PATH` first, then trusted user-home toolchain directories (and optionally workspace bins
/// ONLY when explicitly opted in via config/env).
pub fn find_executable_in_paths(name: &str, fallback_dirs: &[PathBuf]) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() || name.contains(std::path::MAIN_SEPARATOR) {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }

    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            for suffix in suffixes {
                let full = dir.join(format!("{name}{suffix}"));
                if is_executable_file(&full) {
                    return Some(full);
                }
            }
        }
    }

    for dir in fallback_dirs {
        for suffix in suffixes {
            let full = dir.join(format!("{name}{suffix}"));
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn workspace_bin_dirs(workspace_root: &Path, lang_root: &Path, lang: Language) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let roots: Vec<&Path> = if workspace_root == lang_root {
        vec![lang_root]
    } else {
        vec![lang_root, workspace_root]
    };
    match lang.worker_group() {
        Language::TypeScript | Language::JavaScript => {
            for r in roots {
                let p = r.join("node_modules").join(".bin");
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
        Language::Python => {
            let venv_bin = if cfg!(windows) { "Scripts" } else { "bin" };
            for r in roots {
                for venv in [".venv", "venv"] {
                    let p = r.join(venv).join(venv_bin);
                    if !dirs.contains(&p) {
                        dirs.push(p);
                    }
                }
            }
        }
        Language::Go | Language::Rust | Language::Java | Language::C | Language::Cpp => {}
    }
    dirs
}

fn fallback_toolchain_dirs(
    workspace_root: &Path,
    lang_root: &Path,
    lang: Language,
    allow_ws_bins: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let ws_dirs = if allow_ws_bins {
        workspace_bin_dirs(workspace_root, lang_root, lang)
    } else {
        Vec::new()
    };
    match lang.worker_group() {
        Language::TypeScript | Language::JavaScript => {
            dirs.extend(ws_dirs.iter().cloned());
        }
        Language::Python => {
            if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
                dirs.push(PathBuf::from(home).join(".local").join("bin"));
            }
            dirs.extend(ws_dirs.iter().cloned());
        }
        Language::Go => {
            if let Some(home) = env::var_os("HOME") {
                dirs.push(PathBuf::from(home).join("go").join("bin"));
            }
            if let Some(gopath) = env::var_os("GOPATH") {
                for p in env::split_paths(&gopath) {
                    dirs.push(p.join("bin"));
                }
            }
        }
        Language::Rust => {
            if let Some(cargo_home) = env::var_os("CARGO_HOME") {
                dirs.push(PathBuf::from(cargo_home).join("bin"));
            } else if let Some(home) = env::var_os("HOME") {
                dirs.push(PathBuf::from(home).join(".cargo").join("bin"));
            }
        }
        Language::C | Language::Cpp => {
            #[cfg(target_os = "macos")]
            {
                dirs.push(PathBuf::from("/opt/homebrew/opt/llvm/bin"));
                dirs.push(PathBuf::from("/usr/local/opt/llvm/bin"));
            }
        }
        Language::Java => {}
    }
    (dirs, ws_dirs)
}

/// Resolve the L3 LSP backend binary for `(workspace_root, language)`.
pub fn resolve_backend(
    workspace_root: &Path,
    language: Language,
    config: &LensConfig,
) -> Option<ResolvedBackend> {
    resolve_backend_with_opts(workspace_root, workspace_root, language, config, false)
}

/// Same as `resolve_backend`, with explicit per-request `allow_workspace_bins` scoping
/// (e.g. trusted repositories searching `node_modules/.bin` and `.venv/bin`).
pub fn resolve_backend_with_opts(
    workspace_root: &Path,
    lang_root: &Path,
    language: Language,
    config: &LensConfig,
    allow_workspace_bins: bool,
) -> Option<ResolvedBackend> {
    let group = language.worker_group();
    let allow_ws = allow_workspace_bins || workspace_bins_allowed(config);
    let (extra, ws_dirs) = fallback_toolchain_dirs(workspace_root, lang_root, group, allow_ws);

    let mut resolved = if let Some(env_res) = resolve_env_backend(group, &extra) {
        env_res
    } else if let Some(ovr) = config.servers.get(group.as_str()) {
        resolve_config_backend(group, ovr, &extra)
    } else {
        resolve_auto_backend(workspace_root, lang_root, group, &extra)
    }?;
    resolved.from_workspace_bin = ws_dirs.iter().any(|d| resolved.command.starts_with(d));
    Some(resolved)
}

fn env_override_keys(group: Language) -> &'static [&'static str] {
    match group {
        Language::Go => &["TEA_LENS_GO_LSP"],
        Language::TypeScript | Language::JavaScript => &["TEA_LENS_TS_LSP"],
        Language::Rust => &["TEA_LENS_RUST_LSP"],
        Language::Python => &["TEA_LENS_PYTHON_LSP"],
        Language::Java => &["TEA_LENS_JAVA_LSP"],
        Language::C | Language::Cpp => &["TEA_LENS_CPP_LSP", "TEA_LENS_C_LSP"],
    }
}

fn resolve_env_backend(group: Language, extra: &[PathBuf]) -> Option<Option<ResolvedBackend>> {
    let raw = env_override_keys(group)
        .iter()
        .find_map(|key| env::var(key).ok().filter(|v| !v.trim().is_empty()))?;
    let trimmed = raw.trim();
    // Explicit override is authoritative: never silently fall back to auto-detection if missing.
    let mut parts = trimmed.split_whitespace();
    let Some(bin) = parts.next() else {
        return Some(None);
    };
    let Some(resolved) = find_executable_in_paths(bin, extra) else {
        return Some(None);
    };
    let args: Vec<String> = parts.map(str::to_string).collect();
    Some(Some(ResolvedBackend {
        name: Path::new(bin)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(bin)
            .to_string(),
        language: group,
        command: resolved,
        args,
        env: HashMap::new(),
        supports_tsserver_reload: bin.contains("typescript-language-server"),
        from_workspace_bin: false,
    }))
}

fn resolve_config_backend(
    group: Language,
    ovr: &ServerOverride,
    extra: &[PathBuf],
) -> Option<ResolvedBackend> {
    let resolved = find_executable_in_paths(&ovr.command, extra)?;
    Some(ResolvedBackend {
        name: Path::new(&ovr.command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&ovr.command)
            .to_string(),
        language: group,
        command: resolved,
        args: ovr.args.clone(),
        env: ovr.env.clone(),
        supports_tsserver_reload: ovr.command.contains("typescript-language-server"),
        from_workspace_bin: false,
    })
}

fn resolve_auto_backend(
    workspace_root: &Path,
    lang_root: &Path,
    group: Language,
    extra: &[PathBuf],
) -> Option<ResolvedBackend> {
    match group {
        Language::Go => find_executable_in_paths("gopls", extra)
            .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["version"]))
            .map(|command| simple_backend("gopls", Language::Go, command, vec!["serve".into()])),
        Language::TypeScript | Language::JavaScript => resolve_ts_auto_backend(extra),
        Language::Rust => find_executable_in_paths("rust-analyzer", extra)
            .filter(|p| probe_executable_works(p, &["--version"]))
            .map(|command| simple_backend("rust-analyzer", Language::Rust, command, Vec::new())),
        Language::Python => resolve_python_auto_backend(extra),
        Language::Java => resolve_java_auto_backend(lang_root, extra),
        Language::C | Language::Cpp => resolve_cpp_auto_backend(workspace_root, lang_root, extra),
    }
}

fn simple_backend(
    name: &str,
    language: Language,
    command: PathBuf,
    args: Vec<String>,
) -> ResolvedBackend {
    ResolvedBackend {
        name: name.into(),
        language,
        command,
        args,
        env: HashMap::new(),
        supports_tsserver_reload: name == "typescript-language-server",
        from_workspace_bin: false,
    }
}

fn resolve_ts_auto_backend(extra: &[PathBuf]) -> Option<ResolvedBackend> {
    if let Some(tsgo) = find_executable_in_paths("tsgo", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
    {
        return Some(simple_backend(
            "tsgo",
            Language::TypeScript,
            tsgo,
            vec!["--lsp".into(), "--stdio".into()],
        ));
    }
    find_executable_in_paths("typescript-language-server", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
        .map(|command| {
            simple_backend(
                "typescript-language-server",
                Language::TypeScript,
                command,
                vec!["--stdio".into()],
            )
        })
}

fn resolve_python_auto_backend(extra: &[PathBuf]) -> Option<ResolvedBackend> {
    for (bin, cli_companion) in [
        ("basedpyright-langserver", "basedpyright"),
        ("pyright-langserver", "pyright"),
    ] {
        if let Some(command) = find_executable_in_paths(bin, extra)
            .filter(|p| !is_likely_shim(p) || probe_python_shim(p, cli_companion))
        {
            return Some(simple_backend(
                bin,
                Language::Python,
                command,
                vec!["--stdio".into()],
            ));
        }
    }
    None
}

pub(crate) fn resolve_java_auto_backend(
    lang_root: &Path,
    extra: &[PathBuf],
) -> Option<ResolvedBackend> {
    let command = find_executable_in_paths("jdtls", extra)?;
    // jdtls requires a unique per-worker-root `-data` directory to avoid Eclipse lock contention
    // across concurrent monorepo Java subprojects.
    let root_hash = &sha256_hex(lang_root.to_string_lossy().as_bytes())[..16];
    let data_dir = resolve_state_dir().join("jdtls-data").join(root_hash);
    Some(simple_backend(
        "jdtls",
        Language::Java,
        command,
        vec!["-data".into(), data_dir.display().to_string()],
    ))
}

fn resolve_cpp_auto_backend(
    workspace_root: &Path,
    lang_root: &Path,
    extra: &[PathBuf],
) -> Option<ResolvedBackend> {
    let command = find_executable_in_paths("clangd", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))?;
    let mut args = vec!["--background-index".into()];
    if let Some(cc_dir) = resolve_compile_commands_dir(workspace_root, lang_root) {
        args.push(format!("--compile-commands-dir={}", cc_dir.display()));
    }
    Some(simple_backend("clangd", Language::Cpp, command, args))
}

pub(crate) fn resolve_compile_commands_dir(
    workspace_root: &Path,
    lang_root: &Path,
) -> Option<PathBuf> {
    if lang_root.join("compile_commands.json").is_file() {
        return None;
    }
    let lang_build = lang_root.join("build");
    if lang_build.join("compile_commands.json").is_file() {
        return Some(lang_build);
    }
    if workspace_root != lang_root {
        if workspace_root.join("compile_commands.json").is_file() {
            return Some(workspace_root.to_path_buf());
        }
        let ws_build = workspace_root.join("build");
        if ws_build.join("compile_commands.json").is_file() {
            return Some(ws_build);
        }
    }
    None
}

fn probe_python_shim(langserver_path: &Path, companion_cli: &str) -> bool {
    let Some(dir) = langserver_path.parent() else {
        return true;
    };
    let suffixes: &[&str] = if cfg!(windows) {
        &[".exe", ".cmd", ".bat", ""]
    } else {
        &[""]
    };
    for suffix in suffixes {
        let companion = dir.join(format!("{companion_cli}{suffix}"));
        if is_executable_file(&companion) {
            return probe_executable_works(&companion, &["--version"]);
        }
    }
    true
}

fn is_likely_shim(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("/shims/") || s.contains("\\shims\\") || s.contains(".asdf") || s.contains(".mise")
}

fn probe_executable_works(path: &Path, args: &[&str]) -> bool {
    std::process::Command::new(path)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn detect_compiler_binary(
    workspace_root: &Path,
    language: Language,
    config: &LensConfig,
) -> Option<PathBuf> {
    detect_compiler_binary_with_opts(workspace_root, language, config, false)
}

pub fn detect_compiler_binary_with_opts(
    workspace_root: &Path,
    language: Language,
    config: &LensConfig,
    allow_workspace_bins: bool,
) -> Option<PathBuf> {
    let allow_ws = allow_workspace_bins || workspace_bins_allowed(config);
    let (extra, _) = fallback_toolchain_dirs(workspace_root, workspace_root, language, allow_ws);
    match language.worker_group() {
        Language::Go => find_executable_in_paths("go", &extra),
        Language::TypeScript | Language::JavaScript => find_executable_in_paths("tsgo", &extra)
            .or_else(|| find_executable_in_paths("tsc", &extra)),
        Language::Rust => find_executable_in_paths("cargo", &extra),
        Language::Python => find_executable_in_paths("basedpyright", &extra)
            .or_else(|| find_executable_in_paths("pyright", &extra))
            .or_else(|| find_executable_in_paths("mypy", &extra)),
        Language::Java => {
            if workspace_root.join("pom.xml").is_file() {
                find_executable_in_paths("mvn", &extra)
            } else {
                find_executable_in_paths("gradle", &extra)
                    .or_else(|| find_executable_in_paths("mvn", &extra))
            }
        }
        Language::C | Language::Cpp => find_executable_in_paths("cmake", &extra)
            .or_else(|| find_executable_in_paths("clang++", &extra))
            .or_else(|| find_executable_in_paths("clang", &extra))
            .or_else(|| find_executable_in_paths("g++", &extra))
            .or_else(|| find_executable_in_paths("gcc", &extra)),
    }
}
