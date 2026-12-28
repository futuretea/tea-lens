use std::fs::{self, DirBuilder};
use std::path::Path;

use crate::error::AppError;
use crate::protocol::Language;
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

/// Detect which supported languages appear to be present in `workspace_root`.
pub fn detect_workspace_languages(workspace_root: &Path) -> Vec<Language> {
    let mut langs = Vec::new();
    if has_any_file(workspace_root, &["go.work", "go.mod"]) {
        langs.push(Language::Go);
    }
    if has_any_file(
        workspace_root,
        &["tsconfig.json", "jsconfig.json", "package.json"],
    ) {
        langs.push(Language::TypeScript);
    }
    if workspace_root.join("Cargo.toml").is_file() {
        langs.push(Language::Rust);
    }
    if has_any_file(
        workspace_root,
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
        workspace_root,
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
        workspace_root,
        &[
            "compile_commands.json",
            "CMakeLists.txt",
            "meson.build",
            ".clangd",
            "compile_flags.txt",
        ],
    ) || workspace_root
        .join("build")
        .join("compile_commands.json")
        .is_file()
    {
        langs.push(Language::Cpp);
    }
    langs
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
}
