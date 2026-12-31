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
    /// Explicitly opt in to executing workspace-local bins (`node_modules/.bin`, `.venv/bin`, `vendor/bin`) after `PATH`.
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
        Language::Php => {
            for r in roots {
                let p = r.join("vendor").join("bin");
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
        _ => {}
    }
    dirs
}

pub(crate) fn fallback_toolchain_dirs(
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
    let group = lang.worker_group();
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    push_trusted_toolchain_dirs(group, home.as_deref(), &mut dirs);
    dirs.extend(ws_dirs.iter().cloned());
    (dirs, ws_dirs)
}

fn push_trusted_toolchain_dirs(group: Language, home: Option<&Path>, dirs: &mut Vec<PathBuf>) {
    match group {
        Language::Go => push_go_toolchain_dirs(home, dirs),
        Language::Rust => push_rust_toolchain_dirs(home, dirs),
        Language::Python => {
            if let Some(h) = home {
                dirs.push(h.join(".local").join("bin"));
            }
        }
        Language::Cpp => {
            #[cfg(target_os = "macos")]
            {
                dirs.push(PathBuf::from("/opt/homebrew/opt/llvm/bin"));
                dirs.push(PathBuf::from("/usr/local/opt/llvm/bin"));
            }
        }
        Language::Scala => push_scala_toolchain_dirs(home, dirs),
        Language::Php => push_php_toolchain_dirs(home, dirs),
        Language::CSharp => {
            if let Some(h) = home {
                dirs.push(h.join(".dotnet").join("tools"));
            }
        }
        _ => {}
    }
}

fn push_go_toolchain_dirs(home: Option<&Path>, dirs: &mut Vec<PathBuf>) {
    if let Some(h) = home {
        dirs.push(h.join("go").join("bin"));
    }
    if let Some(gopath) = env::var_os("GOPATH") {
        for p in env::split_paths(&gopath) {
            dirs.push(p.join("bin"));
        }
    }
}

fn push_rust_toolchain_dirs(home: Option<&Path>, dirs: &mut Vec<PathBuf>) {
    if let Some(cargo_home) = env::var_os("CARGO_HOME") {
        dirs.push(PathBuf::from(cargo_home).join("bin"));
    } else if let Some(h) = home {
        dirs.push(h.join(".cargo").join("bin"));
    }
}

fn push_scala_toolchain_dirs(home: Option<&Path>, dirs: &mut Vec<PathBuf>) {
    if let Some(h) = home {
        dirs.push(h.join(".local").join("share").join("coursier").join("bin"));
        #[cfg(target_os = "macos")]
        dirs.push(
            h.join("Library")
                .join("Application Support")
                .join("Coursier")
                .join("bin"),
        );
    }
    #[cfg(windows)]
    if let Some(local_app) = env::var_os("LOCALAPPDATA") {
        dirs.push(
            PathBuf::from(local_app)
                .join("Coursier")
                .join("data")
                .join("bin"),
        );
    }
}

fn push_php_toolchain_dirs(home: Option<&Path>, dirs: &mut Vec<PathBuf>) {
    if let Some(h) = home {
        dirs.push(
            h.join(".config")
                .join("composer")
                .join("vendor")
                .join("bin"),
        );
        dirs.push(h.join(".composer").join("vendor").join("bin"));
    }
    #[cfg(windows)]
    if let Some(app_data) = env::var_os("APPDATA") {
        dirs.push(
            PathBuf::from(app_data)
                .join("Composer")
                .join("vendor")
                .join("bin"),
        );
    }
}

const ENV_OVERRIDE_KEYS: &[(Language, &[&str])] = &[
    (Language::Go, &["TEA_LENS_GO_LSP"]),
    (Language::TypeScript, &["TEA_LENS_TS_LSP"]),
    (Language::Rust, &["TEA_LENS_RUST_LSP"]),
    (Language::Python, &["TEA_LENS_PYTHON_LSP"]),
    (Language::Java, &["TEA_LENS_JAVA_LSP"]),
    (Language::Kotlin, &["TEA_LENS_KOTLIN_LSP"]),
    (Language::Scala, &["TEA_LENS_SCALA_LSP"]),
    (Language::Swift, &["TEA_LENS_SWIFT_LSP"]),
    (Language::Php, &["TEA_LENS_PHP_LSP"]),
    (Language::Ruby, &["TEA_LENS_RUBY_LSP"]),
    (
        Language::CSharp,
        &["TEA_LENS_CSHARP_LSP", "TEA_LENS_CS_LSP"],
    ),
    (Language::Cpp, &["TEA_LENS_CPP_LSP", "TEA_LENS_C_LSP"]),
    (Language::Lua, &["TEA_LENS_LUA_LSP"]),
];

fn env_override_keys(group: Language) -> &'static [&'static str] {
    let canonical = group.worker_group();
    ENV_OVERRIDE_KEYS
        .iter()
        .find_map(|&(lang, keys)| (lang == canonical).then_some(keys))
        .unwrap_or(&[])
}

pub(crate) fn resolve_env_backend(
    group: Language,
    extra: &[PathBuf],
) -> Option<Option<ResolvedBackend>> {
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

pub(crate) fn resolve_config_backend(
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

pub(crate) fn resolve_core_auto_backend(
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
        _ => None,
    }
}

pub(crate) fn simple_backend(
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

pub(crate) fn is_likely_shim(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains("/shims/") || s.contains("\\shims\\") || s.contains(".asdf") || s.contains(".mise")
}

pub(crate) fn probe_executable_works(path: &Path, args: &[&str]) -> bool {
    std::process::Command::new(path)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
