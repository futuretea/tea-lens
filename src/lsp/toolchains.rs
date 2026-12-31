use std::path::{Path, PathBuf};

use crate::lsp::registry::{
    LensConfig, ResolvedBackend, fallback_toolchain_dirs, find_executable_in_paths, is_likely_shim,
    probe_executable_works, resolve_config_backend, resolve_core_auto_backend, resolve_env_backend,
    resolve_state_dir, simple_backend, workspace_bins_allowed,
};
use crate::protocol::Language;
use crate::workspace::sha256_hex;

const INSTALL_HINTS: &[(Language, &str)] = &[
    (Language::Go, "go install golang.org/x/tools/gopls@latest"),
    (
        Language::TypeScript,
        "npm i -g @typescript/native-preview (tsgo) or npm i -g typescript-language-server typescript",
    ),
    (Language::Rust, "rustup component add rust-analyzer"),
    (
        Language::Python,
        "uv tool install basedpyright (or pipx install basedpyright / npm i -g pyright)",
    ),
    (
        Language::Java,
        "brew install jdtls (or install Eclipse jdtls on PATH)",
    ),
    (
        Language::Kotlin,
        "install JetBrains kotlin-lsp (or brew install kotlin-language-server)",
    ),
    (
        Language::Scala,
        "cs install metals (or brew install scalameta/metals/metals)",
    ),
    (
        Language::Swift,
        "install Xcode / Swift toolchain (includes sourcekit-lsp)",
    ),
    (
        Language::Php,
        "npm i -g intelephense (or composer global require phpactor/phpactor)",
    ),
    (
        Language::Ruby,
        "gem install ruby-lsp (or gem install solargraph)",
    ),
    (
        Language::CSharp,
        "dotnet tool install -g csharp-ls (or install roslyn-language-server / OmniSharp)",
    ),
    (
        Language::Cpp,
        "brew install llvm (macOS) or apt install clangd / winget install LLVM.LLVM",
    ),
    (
        Language::Lua,
        "brew install lua-language-server (or install LuaLS on PATH)",
    ),
];

pub fn install_hint_for(language: Language) -> &'static str {
    let group = language.worker_group();
    INSTALL_HINTS
        .iter()
        .find_map(|&(lang, hint)| (lang == group).then_some(hint))
        .unwrap_or("install a language server and configure TEA_LENS_*_LSP or config.json")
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
/// (e.g. trusted repositories searching `node_modules/.bin`, `.venv/bin`, and `vendor/bin`).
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
        resolve_core_auto_backend(workspace_root, lang_root, group, &extra)
            .or_else(|| resolve_extra_auto_backend(group, &extra))
    }?;
    resolved.from_workspace_bin = ws_dirs.iter().any(|d| resolved.command.starts_with(d));
    Some(resolved)
}

fn resolve_extra_auto_backend(group: Language, extra: &[PathBuf]) -> Option<ResolvedBackend> {
    match group {
        Language::Kotlin => resolve_kotlin_auto_backend(extra),
        Language::Scala => find_executable_in_paths("metals", extra)
            .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
            .map(|cmd| simple_backend("metals", Language::Scala, cmd, Vec::new())),
        Language::Swift => find_executable_in_paths("sourcekit-lsp", extra)
            .filter(|p| probe_executable_works(p, &["--help"]))
            .map(|cmd| simple_backend("sourcekit-lsp", Language::Swift, cmd, Vec::new())),
        Language::Php => resolve_php_auto_backend(extra),
        Language::Ruby => resolve_ruby_auto_backend(extra),
        Language::CSharp => resolve_csharp_auto_backend(extra),
        Language::Lua => find_executable_in_paths("lua-language-server", extra)
            .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
            .map(|cmd| simple_backend("lua-language-server", Language::Lua, cmd, Vec::new())),
        _ => None,
    }
}

fn resolve_kotlin_auto_backend(extra: &[PathBuf]) -> Option<ResolvedBackend> {
    if let Some(cmd) = find_executable_in_paths("kotlin-lsp", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--help"]))
    {
        return Some(simple_backend(
            "kotlin-lsp",
            Language::Kotlin,
            cmd,
            vec!["--stdio".into()],
        ));
    }
    find_executable_in_paths("kotlin-language-server", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--help"]))
        .map(|cmd| simple_backend("kotlin-language-server", Language::Kotlin, cmd, Vec::new()))
}

fn resolve_php_auto_backend(extra: &[PathBuf]) -> Option<ResolvedBackend> {
    if let Some(cmd) = find_executable_in_paths("intelephense", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
    {
        return Some(simple_backend(
            "intelephense",
            Language::Php,
            cmd,
            vec!["--stdio".into()],
        ));
    }
    find_executable_in_paths("phpactor", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
        .map(|cmd| {
            simple_backend(
                "phpactor",
                Language::Php,
                cmd,
                vec!["language-server".into()],
            )
        })
}

fn resolve_ruby_auto_backend(extra: &[PathBuf]) -> Option<ResolvedBackend> {
    if let Some(cmd) = find_executable_in_paths("ruby-lsp", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
    {
        return Some(simple_backend("ruby-lsp", Language::Ruby, cmd, Vec::new()));
    }
    find_executable_in_paths("solargraph", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
        .map(|cmd| simple_backend("solargraph", Language::Ruby, cmd, vec!["stdio".into()]))
}

fn resolve_csharp_auto_backend(extra: &[PathBuf]) -> Option<ResolvedBackend> {
    if let Some(cmd) = find_executable_in_paths("roslyn-language-server", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
    {
        return Some(simple_backend(
            "roslyn-language-server",
            Language::CSharp,
            cmd,
            vec!["--stdio".into(), "--autoLoadProjects".into()],
        ));
    }
    if let Some(cmd) = find_executable_in_paths("csharp-ls", extra)
        .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--help"]))
    {
        return Some(simple_backend(
            "csharp-ls",
            Language::CSharp,
            cmd,
            Vec::new(),
        ));
    }
    for bin in ["OmniSharp", "omnisharp"] {
        if let Some(cmd) = find_executable_in_paths(bin, extra)
            .filter(|p| !is_likely_shim(p) || probe_executable_works(p, &["--version"]))
        {
            return Some(simple_backend(
                "OmniSharp",
                Language::CSharp,
                cmd,
                vec!["--languageserver".into(), "--stdio".into()],
            ));
        }
    }
    None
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
    let group = language.worker_group();
    let allow_ws = allow_workspace_bins || workspace_bins_allowed(config);
    let (extra, _) = fallback_toolchain_dirs(workspace_root, workspace_root, group, allow_ws);
    detect_core_compiler(workspace_root, group, &extra)
        .or_else(|| detect_extra_compiler(workspace_root, group, &extra))
}

fn detect_core_compiler(
    workspace_root: &Path,
    group: Language,
    extra: &[PathBuf],
) -> Option<PathBuf> {
    match group {
        Language::Go => find_executable_in_paths("go", extra),
        Language::TypeScript => find_executable_in_paths("tsgo", extra)
            .or_else(|| find_executable_in_paths("tsc", extra)),
        Language::Rust => find_executable_in_paths("cargo", extra),
        Language::Python => find_executable_in_paths("basedpyright", extra)
            .or_else(|| find_executable_in_paths("pyright", extra))
            .or_else(|| find_executable_in_paths("mypy", extra)),
        Language::Java => detect_jvm_build_tool(workspace_root, extra),
        Language::Cpp => find_executable_in_paths("cmake", extra)
            .or_else(|| find_executable_in_paths("clang++", extra))
            .or_else(|| find_executable_in_paths("clang", extra))
            .or_else(|| find_executable_in_paths("g++", extra))
            .or_else(|| find_executable_in_paths("gcc", extra)),
        _ => None,
    }
}

fn detect_extra_compiler(
    workspace_root: &Path,
    group: Language,
    extra: &[PathBuf],
) -> Option<PathBuf> {
    match group {
        Language::Kotlin => detect_jvm_build_tool(workspace_root, extra)
            .or_else(|| find_executable_in_paths("kotlinc", extra)),
        Language::Scala => {
            if workspace_root.join("build.sbt").is_file() {
                find_executable_in_paths("sbt", extra)
            } else if workspace_root.join("build.sc").is_file() {
                find_executable_in_paths("mill", extra)
            } else {
                detect_jvm_build_tool(workspace_root, extra)
                    .or_else(|| find_executable_in_paths("sbt", extra))
                    .or_else(|| find_executable_in_paths("scalac", extra))
            }
        }
        Language::Swift => find_executable_in_paths("swift", extra),
        Language::Php => detect_php_compiler(workspace_root, extra),
        Language::Ruby => detect_ruby_compiler(workspace_root, extra),
        Language::CSharp => find_executable_in_paths("dotnet", extra),
        Language::Lua => find_executable_in_paths("luacheck", extra)
            .or_else(|| find_executable_in_paths("lua-language-server", extra)),
        _ => None,
    }
}

fn detect_php_compiler(workspace_root: &Path, extra: &[PathBuf]) -> Option<PathBuf> {
    let has_phpstan = workspace_root.join("phpstan.neon").is_file()
        || workspace_root.join("phpstan.neon.dist").is_file();
    let has_psalm = workspace_root.join("psalm.xml").is_file();
    if has_psalm && !has_phpstan {
        return find_executable_in_paths("psalm", extra)
            .or_else(|| find_executable_in_paths("phpstan", extra))
            .or_else(|| find_executable_in_paths("php", extra));
    }
    find_executable_in_paths("phpstan", extra)
        .or_else(|| find_executable_in_paths("psalm", extra))
        .or_else(|| find_executable_in_paths("php", extra))
}

fn detect_ruby_compiler(workspace_root: &Path, extra: &[PathBuf]) -> Option<PathBuf> {
    let has_sorbet = workspace_root.join("sorbet").join("config").is_file();
    let has_steep = workspace_root.join("Steepfile").is_file();
    if has_steep && !has_sorbet {
        return find_executable_in_paths("steep", extra)
            .or_else(|| find_executable_in_paths("srb", extra))
            .or_else(|| find_executable_in_paths("ruby", extra));
    }
    find_executable_in_paths("srb", extra)
        .or_else(|| find_executable_in_paths("steep", extra))
        .or_else(|| find_executable_in_paths("ruby", extra))
}

fn detect_jvm_build_tool(workspace_root: &Path, extra: &[PathBuf]) -> Option<PathBuf> {
    if workspace_root.join("pom.xml").is_file() {
        find_executable_in_paths("mvn", extra)
    } else {
        find_executable_in_paths("gradle", extra).or_else(|| find_executable_in_paths("mvn", extra))
    }
}

/// Resolve native workspace compiler arguments for Kotlin, Scala, Swift, PHP, Ruby, C#, and Lua.
pub fn extra_compiler_args(
    workspace: &Path,
    lang: Language,
    compiler: &Path,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(Vec<String>, String)> {
    let bin = compiler
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(lang.as_str());
    let lower = bin.to_ascii_lowercase();
    match lang {
        Language::Kotlin => kotlin_compiler_args(bin, &lower, warnings, skipped_any),
        Language::Scala => scala_compiler_args(workspace, bin, &lower, warnings, skipped_any),
        Language::Swift => swift_compiler_args(workspace, bin, warnings, skipped_any),
        Language::Php => php_compiler_args(workspace, bin, &lower, warnings, skipped_any),
        Language::Ruby => ruby_compiler_args(workspace, bin, &lower, warnings, skipped_any),
        Language::CSharp => Some((
            vec![
                "build".into(),
                "-v".into(),
                "quiet".into(),
                "--nologo".into(),
            ],
            format!("{bin} build -v quiet --nologo"),
        )),
        Language::Lua => lua_compiler_args(workspace, bin, &lower),
        _ => None,
    }
}

fn kotlin_compiler_args(
    bin: &str,
    lower: &str,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(Vec<String>, String)> {
    if lower.starts_with("gradle") {
        Some((
            vec![
                "-q".into(),
                "compileKotlin".into(),
                "compileTestKotlin".into(),
            ],
            format!("{bin} -q compileKotlin compileTestKotlin"),
        ))
    } else if lower.starts_with("mvn") {
        Some((
            vec!["-q".into(), "test-compile".into()],
            format!("{bin} -q test-compile"),
        ))
    } else {
        *skipped_any = true;
        warnings.push(
            "Kotlin workspace build requires `gradle` or `mvn` on PATH; use file-level `check` with `kotlin-lsp`."
                .into(),
        );
        None
    }
}

fn scala_compiler_args(
    workspace: &Path,
    bin: &str,
    lower: &str,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(Vec<String>, String)> {
    if lower.starts_with("sbt") && workspace.join("build.sbt").is_file() {
        Some((
            vec!["--batch".into(), "compile".into()],
            format!("{bin} --batch compile"),
        ))
    } else if lower.starts_with("mill") && workspace.join("build.sc").is_file() {
        Some((vec!["__.compile".into()], format!("{bin} __.compile")))
    } else if lower.starts_with("gradle") {
        Some((
            vec!["-q".into(), "compileScala".into()],
            format!("{bin} -q compileScala"),
        ))
    } else if lower.starts_with("mvn") {
        Some((
            vec!["-q".into(), "test-compile".into()],
            format!("{bin} -q test-compile"),
        ))
    } else {
        *skipped_any = true;
        warnings.push(
            "Scala workspace build requires `sbt`, `mill`, `gradle`, or `mvn` on PATH.".into(),
        );
        None
    }
}

fn swift_compiler_args(
    workspace: &Path,
    bin: &str,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(Vec<String>, String)> {
    if workspace.join("Package.swift").is_file() {
        Some((vec!["build".into()], format!("{bin} build")))
    } else {
        *skipped_any = true;
        warnings.push(
            "Swift workspace build requires `Package.swift`; use file-level `check` with `sourcekit-lsp` for Xcode projects."
                .into(),
        );
        None
    }
}

fn php_compiler_args(
    workspace: &Path,
    bin: &str,
    lower: &str,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(Vec<String>, String)> {
    if lower.starts_with("phpstan")
        && (workspace.join("phpstan.neon").is_file()
            || workspace.join("phpstan.neon.dist").is_file())
    {
        return Some((
            vec![
                "analyse".into(),
                "--no-progress".into(),
                "--error-format=raw".into(),
            ],
            format!("{bin} analyse --no-progress --error-format=raw"),
        ));
    }
    if lower.starts_with("psalm") && workspace.join("psalm.xml").is_file() {
        return Some((
            vec!["--no-progress".into(), "--output-format=compact".into()],
            format!("{bin} --no-progress --output-format=compact"),
        ));
    }
    *skipped_any = true;
    warnings.push(
        "PHP workspace check requires `phpstan` (`phpstan.neon`) or `psalm` (`psalm.xml`); use file-level `check` with `intelephense`/`phpactor`."
            .into(),
    );
    None
}

fn ruby_compiler_args(
    workspace: &Path,
    bin: &str,
    lower: &str,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(Vec<String>, String)> {
    if lower.starts_with("srb") && workspace.join("sorbet").join("config").is_file() {
        return Some((vec!["tc".into()], format!("{bin} tc")));
    }
    if lower.starts_with("steep") && workspace.join("Steepfile").is_file() {
        return Some((vec!["check".into()], format!("{bin} check")));
    }
    *skipped_any = true;
    warnings.push(
        "Ruby workspace check requires Sorbet (`srb` + `sorbet/config`) or Steep (`steep` + `Steepfile`); use file-level `check` with `ruby-lsp`/`solargraph`."
            .into(),
    );
    None
}

fn lua_compiler_args(workspace: &Path, bin: &str, lower: &str) -> Option<(Vec<String>, String)> {
    if lower.starts_with("luacheck") {
        Some((
            vec!["--no-color".into(), ".".into()],
            format!("{bin} --no-color ."),
        ))
    } else {
        // Isolate LuaLS check logs/check.json under state_dir so `--check` never writes `./log/` into the repo.
        let ws_hash = &sha256_hex(workspace.to_string_lossy().as_bytes())[..16];
        let log_dir = resolve_state_dir().join("luals-check").join(ws_hash);
        let log_arg = format!("--logpath={}", log_dir.display());
        Some((
            vec![
                "--check".into(),
                ".".into(),
                "--checklevel=Warning".into(),
                log_arg,
            ],
            format!("{bin} --check . --checklevel=Warning"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    fn write_exec(dir: &Path, name: &str) -> PathBuf {
        let bin = dir.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        });
        fs::write(&bin, "#!/bin/sh\necho ok 1.0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    #[test]
    fn php_vendor_bin_is_disabled_by_default_and_psalm_or_steep_matches_config() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::create_dir(ws.join("vendor")).unwrap();
        let vendor_bin = ws.join("vendor").join("bin");
        fs::create_dir(&vendor_bin).unwrap();
        let phpactor = write_exec(&vendor_bin, "phpactor");
        let psalm = write_exec(&vendor_bin, "psalm");
        let _phpstan = write_exec(&vendor_bin, "phpstan");

        let cfg = LensConfig::default();
        let without = resolve_backend_with_opts(ws, ws, Language::Php, &cfg, false);
        assert!(
            without.as_ref().is_none_or(|b| !b.from_workspace_bin),
            "vendor/bin must never be used when allow_workspace_bins is false"
        );
        if let Some(b) = resolve_backend_with_opts(ws, ws, Language::Php, &cfg, true)
            && b.command == phpactor
        {
            assert!(b.from_workspace_bin);
        }

        fs::write(ws.join("psalm.xml"), "<psalm/>").unwrap();
        if let Some(c) = detect_compiler_binary_with_opts(ws, Language::Php, &cfg, true)
            && c.starts_with(&vendor_bin)
        {
            assert_eq!(c, psalm, "psalm.xml must prefer psalm over phpstan");
        }

        // Ruby Steepfile prefers steep over srb when both exist in extra dirs.
        let ruby_ws = tempfile::tempdir().unwrap();
        let fake_bin = ruby_ws.path().join("bin");
        fs::create_dir(&fake_bin).unwrap();
        let steep = write_exec(&fake_bin, "steep");
        let _srb = write_exec(&fake_bin, "srb");
        fs::write(ruby_ws.path().join("Steepfile"), "").unwrap();
        assert_eq!(
            detect_ruby_compiler(ruby_ws.path(), std::slice::from_ref(&fake_bin)).as_deref(),
            Some(steep.as_path())
        );
    }
}
