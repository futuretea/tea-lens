use std::collections::HashMap;
use std::env;
use std::fs::{self, DirBuilder};
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::error::AppError;
use crate::protocol::Language;

/// Custom optional configuration (`$TEA_LENS_HOME/config.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LensConfig {
    #[serde(default)]
    pub idle_ttl_secs: Option<u64>,
    #[serde(default)]
    pub max_workers: Option<usize>,
    /// Explicitly opt in to executing workspace-local `node_modules/.bin` binaries after `PATH`.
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

/// Ensure state dir exists with owner-only `0700` permissions (refusing symlinks and foreign owners).
pub fn ensure_secure_state_dir(dir: &Path) -> Result<(), AppError> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        return verify_secure_dir_meta(dir, &meta);
    }

    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|e| {
        AppError::backend(
            format!("Failed to create state directory `{}`: {e}", dir.display()),
            None,
        )
    })?;

    let meta = fs::symlink_metadata(dir).map_err(|e| {
        AppError::backend(
            format!("Failed to stat state directory `{}`: {e}", dir.display()),
            None,
        )
    })?;
    verify_secure_dir_meta(dir, &meta)
}

fn verify_secure_dir_meta(dir: &Path, meta: &fs::Metadata) -> Result<(), AppError> {
    if meta.file_type().is_symlink() {
        return Err(AppError::refused(
            format!(
                "Refusing to use symlinked state directory `{}`",
                dir.display()
            ),
            None,
        ));
    }
    if !meta.is_dir() {
        return Err(AppError::refused(
            format!("State path `{}` is not a directory", dir.display()),
            None,
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let euid = current_euid();
        if meta.uid() != euid {
            return Err(AppError::refused(
                format!(
                    "Refusing state directory `{}` owned by uid {} (expected {euid}).",
                    dir.display(),
                    meta.uid()
                ),
                None,
            ));
        }
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            // Re-check symlink immediately before tightening permissions.
            let fresh = fs::symlink_metadata(dir).map_err(|e| {
                AppError::refused(format!("Cannot stat `{}`: {e}", dir.display()), None)
            })?;
            if fresh.file_type().is_symlink() || fresh.uid() != euid {
                return Err(AppError::refused(
                    format!("Refusing unsafe state directory `{}`.", dir.display()),
                    None,
                ));
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                AppError::refused(
                    format!(
                        "State directory `{}` has unsafe permissions ({mode:o}) and cannot be tightened to 0700: {e}",
                        dir.display()
                    ),
                    None,
                )
            })?;
        }
    }
    Ok(())
}

pub fn load_config(state_dir: &Path) -> LensConfig {
    let path = state_dir.join("config.json");
    fs::read_to_string(path)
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

fn is_executable_file(path: &Path) -> bool {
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
    if matches!(
        lang.worker_group(),
        Language::TypeScript | Language::JavaScript
    ) {
        let lang_bin = lang_root.join("node_modules").join(".bin");
        dirs.push(lang_bin);
        if workspace_root != lang_root {
            let ws_bin = workspace_root.join("node_modules").join(".bin");
            if !dirs.contains(&ws_bin) {
                dirs.push(ws_bin);
            }
        }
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
    }
    (dirs, ws_dirs)
}

/// Resolve the L3 LSP backend binary for `(workspace_root, language)`.
/// Checks: env override (`TEA_LENS_<LANG>_LSP`), config override, then language-specific auto-detection
/// (for TypeScript: prefers `tsgo --lsp` over `typescript-language-server --stdio`).
pub fn resolve_backend(
    workspace_root: &Path,
    language: Language,
    config: &LensConfig,
) -> Option<ResolvedBackend> {
    resolve_backend_with_opts(workspace_root, workspace_root, language, config, false)
}

/// Same as `resolve_backend`, with explicit per-request `allow_workspace_bins` scoping
/// (e.g. trusted repositories searching `<lang_root>/node_modules/.bin` and `<workspace_root>/node_modules/.bin`).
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
        resolve_auto_backend(group, &extra)
    }?;
    resolved.from_workspace_bin = ws_dirs.iter().any(|d| resolved.command.starts_with(d));
    Some(resolved)
}

fn resolve_env_backend(group: Language, extra: &[PathBuf]) -> Option<Option<ResolvedBackend>> {
    let env_key = match group {
        Language::Go => "TEA_LENS_GO_LSP",
        Language::TypeScript | Language::JavaScript => "TEA_LENS_TS_LSP",
        Language::Rust => "TEA_LENS_RUST_LSP",
    };
    let raw = env::var(env_key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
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

fn resolve_auto_backend(group: Language, extra: &[PathBuf]) -> Option<ResolvedBackend> {
    match group {
        Language::Go => find_executable_in_paths("gopls", extra)
            .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["version"]))
            .map(|command| ResolvedBackend {
                name: "gopls".into(),
                language: Language::Go,
                command,
                args: vec!["serve".into()],
                env: HashMap::new(),
                supports_tsserver_reload: false,
                from_workspace_bin: false,
            }),
        Language::TypeScript | Language::JavaScript => {
            if let Some(tsgo) = find_executable_in_paths("tsgo", extra)
                .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
            {
                return Some(ResolvedBackend {
                    name: "tsgo".into(),
                    language: Language::TypeScript,
                    command: tsgo,
                    args: vec!["--lsp".into(), "--stdio".into()],
                    env: HashMap::new(),
                    supports_tsserver_reload: false,
                    from_workspace_bin: false,
                });
            }
            find_executable_in_paths("typescript-language-server", extra)
                .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
                .map(|command| ResolvedBackend {
                    name: "typescript-language-server".into(),
                    language: Language::TypeScript,
                    command,
                    args: vec!["--stdio".into()],
                    env: HashMap::new(),
                    supports_tsserver_reload: true,
                    from_workspace_bin: false,
                })
        }
        Language::Rust => find_executable_in_paths("rust-analyzer", extra)
            // rustup always installs a `~/.cargo/bin/rust-analyzer` proxy shim even when the
            // rust-analyzer component is missing; verify `--version` succeeds before claiming ready.
            .filter(|p| probe_executable_works(p, &["--version"]))
            .map(|command| ResolvedBackend {
                name: "rust-analyzer".into(),
                language: Language::Rust,
                command,
                args: Vec::new(),
                env: HashMap::new(),
                supports_tsserver_reload: false,
                from_workspace_bin: false,
            }),
    }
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

pub fn install_hint_for(language: Language) -> &'static str {
    match language.worker_group() {
        Language::Go => "go install golang.org/x/tools/gopls@latest",
        Language::TypeScript | Language::JavaScript => {
            "npm i -g @typescript/native-preview (tsgo) or npm i -g typescript-language-server typescript"
        }
        Language::Rust => "rustup component add rust-analyzer",
    }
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
    }
}

/// Detect which supported languages appear to be present in `workspace_root`.
pub fn detect_workspace_languages(workspace_root: &Path) -> Vec<Language> {
    let mut langs = Vec::new();
    if workspace_root.join("go.work").is_file() || workspace_root.join("go.mod").is_file() {
        langs.push(Language::Go);
    }
    if workspace_root.join("tsconfig.json").is_file()
        || workspace_root.join("jsconfig.json").is_file()
        || workspace_root.join("package.json").is_file()
    {
        langs.push(Language::TypeScript);
    }
    if workspace_root.join("Cargo.toml").is_file() {
        langs.push(Language::Rust);
    }
    langs
}
