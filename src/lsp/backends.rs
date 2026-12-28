use std::collections::HashSet;
use std::fs::{self, DirBuilder};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use crate::error::AppError;
use crate::protocol::{Language, is_ignored_crawl_dir};
#[cfg(unix)]
use crate::sys_unix::current_euid;

pub use crate::lsp::registry::{
    DEFAULT_IDLE_TTL_SECS, DEFAULT_MAX_WORKERS, LensConfig, ResolvedBackend, ServerOverride,
    detect_compiler_binary, detect_compiler_binary_with_opts, env_allows_workspace_bins,
    find_executable_in_paths, load_config, resolve_backend, resolve_backend_with_opts,
    resolve_state_dir, workspace_bins_allowed,
};

pub fn install_hint_for(language: Language) -> &'static str {
    match language.worker_group() {
        Language::Go => "go install golang.org/x/tools/gopls@latest",
        Language::TypeScript | Language::JavaScript => {
            "npm i -g @typescript/native-preview (tsgo) or npm i -g typescript-language-server typescript"
        }
        Language::Rust => "rustup component add rust-analyzer",
        Language::Python => {
            "uv tool install basedpyright (or pipx install basedpyright / npm i -g pyright)"
        }
        Language::Java => "brew install jdtls (or install Eclipse jdtls on PATH)",
        Language::C | Language::Cpp => {
            "brew install llvm (macOS) or apt install clangd / winget install LLVM.LLVM"
        }
    }
}

fn has_any_file(root: &Path, names: &[&str]) -> bool {
    names.iter().any(|name| root.join(name).is_file())
}

const MAX_SUBPROJECT_SCAN_DIRS: usize = 256;

fn is_non_project_subdir(name: &str) -> bool {
    is_ignored_crawl_dir(name)
        || matches!(
            name,
            "third_party" | "testdata" | "fixtures" | "examples" | "docs"
        )
}

fn detect_dir_languages(dir: &Path) -> Vec<Language> {
    let mut langs = Vec::new();
    if has_any_file(dir, &["go.work", "go.mod"]) {
        langs.push(Language::Go);
    }
    if has_any_file(dir, &["tsconfig.json", "jsconfig.json", "package.json"]) {
        langs.push(Language::TypeScript);
    }
    if dir.join("Cargo.toml").is_file() {
        langs.push(Language::Rust);
    }
    if has_any_file(
        dir,
        &[
            "pyproject.toml",
            "pyrightconfig.json",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
            "Pipfile",
        ],
    ) {
        langs.push(Language::Python);
    }
    if has_any_file(
        dir,
        &[
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ],
    ) {
        langs.push(Language::Java);
    }
    if has_any_file(
        dir,
        &[
            "compile_commands.json",
            "CMakeLists.txt",
            "meson.build",
            ".clangd",
            "compile_flags.txt",
        ],
    ) || dir.join("build").join("compile_commands.json").is_file()
    {
        langs.push(Language::Cpp);
    }
    langs
}

/// Detect which supported languages appear at the root of `workspace_root`.
pub fn detect_workspace_languages(workspace_root: &Path) -> Vec<Language> {
    detect_dir_languages(workspace_root)
}

/// Detect supported languages and their shallowest project root within `workspace_root`,
/// including nested sub-projects up to depth 2 (e.g. `ui/user/tsconfig.json`, `native/lib/CMakeLists.txt`).
pub fn detect_workspace_language_roots(workspace_root: &Path) -> Vec<(Language, PathBuf)> {
    let mut seen: HashSet<Language> = HashSet::new();
    let mut out: Vec<(Language, PathBuf)> = Vec::new();
    for lang in detect_dir_languages(workspace_root) {
        if seen.insert(lang) {
            out.push((lang, workspace_root.to_path_buf()));
        }
    }

    let walker = WalkBuilder::new(workspace_root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .max_depth(Some(2))
        .filter_entry(|entry| {
            entry.depth() == 0
                || (entry.file_type().is_some_and(|ft| ft.is_dir())
                    && !is_non_project_subdir(&entry.file_name().to_string_lossy()))
        })
        .build();

    let mut subdirs: Vec<(usize, PathBuf)> = Vec::new();
    for entry in walker.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            subdirs.push((entry.depth(), entry.into_path()));
            if subdirs.len() >= MAX_SUBPROJECT_SCAN_DIRS {
                break;
            }
        }
    }
    subdirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    for (_, dir) in subdirs {
        for lang in detect_dir_languages(&dir) {
            if seen.insert(lang) {
                out.push((lang, dir.clone()));
            }
        }
    }
    out
}

/// Resolve `(language, lang_root)` targets for `daemon warm`.
/// - When an explicit language is requested, locates its shallowest nested sub-project root if
///   absent at `workspace_root` (e.g. `ui/web` for `--language typescript`).
/// - When no language is specified, warms only root-level languages to avoid over-spawning workers.
pub fn resolve_warm_targets(
    workspace_root: &Path,
    language: Option<Language>,
) -> Vec<(Language, PathBuf)> {
    match language {
        Some(l) => {
            let group = l.worker_group();
            let sub = detect_workspace_language_roots(workspace_root)
                .into_iter()
                .find_map(|(dl, dr)| (dl == group).then_some(dr))
                .unwrap_or_else(|| workspace_root.to_path_buf());
            vec![(group, sub)]
        }
        None => detect_workspace_languages(workspace_root)
            .into_iter()
            .map(|l| (l, workspace_root.to_path_buf()))
            .collect(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::registry::{resolve_compile_commands_dir, resolve_java_auto_backend};

    #[test]
    fn jdtls_data_dir_and_clangd_compile_commands_respect_lang_root() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let svc_a = ws.join("services/a");
        let svc_b = ws.join("services/b");
        fs::create_dir_all(&svc_a).unwrap();
        fs::create_dir_all(&svc_b).unwrap();

        let fake_bin = dir.path().join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let jdtls_path = fake_bin.join(if cfg!(windows) { "jdtls.exe" } else { "jdtls" });
        fs::write(&jdtls_path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&jdtls_path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let extra = vec![fake_bin];
        let a_backend = resolve_java_auto_backend(&svc_a, &extra).unwrap();
        let b_backend = resolve_java_auto_backend(&svc_b, &extra).unwrap();
        assert_ne!(
            a_backend.args, b_backend.args,
            "monorepo Java subprojects must get distinct jdtls -data dirs"
        );

        let cpp_sub = ws.join("libs/core");
        let cpp_sub_build = cpp_sub.join("build");
        fs::create_dir_all(&cpp_sub_build).unwrap();
        fs::write(cpp_sub_build.join("compile_commands.json"), "[]").unwrap();
        assert_eq!(
            resolve_compile_commands_dir(ws, &cpp_sub).as_deref(),
            Some(cpp_sub_build.as_path())
        );
    }

    #[test]
    fn detects_nested_subproject_language_roots_and_skips_ignored_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        fs::write(ws.join("go.mod"), "module example.com/app\n").unwrap();

        let ui_user = ws.join("ui/user");
        let native_cpp = ws.join("native/privacy-filter");
        let docs_site = ws.join("docs");
        let third_party = ws.join("third_party/rustlib");
        for d in [&ui_user, &native_cpp, &docs_site, &third_party] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(ui_user.join("tsconfig.json"), "{}").unwrap();
        fs::write(native_cpp.join("CMakeLists.txt"), "project(pf)\n").unwrap();
        fs::write(docs_site.join("package.json"), "{}").unwrap();
        fs::write(third_party.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let roots: std::collections::HashMap<Language, PathBuf> =
            detect_workspace_language_roots(ws).into_iter().collect();
        assert_eq!(roots.get(&Language::Go).map(PathBuf::as_path), Some(ws));
        assert_eq!(
            roots.get(&Language::TypeScript).map(PathBuf::as_path),
            Some(ui_user.as_path())
        );
        assert_eq!(
            roots.get(&Language::Cpp).map(PathBuf::as_path),
            Some(native_cpp.as_path())
        );
        assert!(
            !roots.contains_key(&Language::Rust),
            "third_party Cargo.toml must not mark workspace as Rust"
        );
    }
}
