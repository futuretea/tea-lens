use std::collections::HashSet;
use std::fs::{self, DirBuilder};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use crate::error::AppError;
use crate::protocol::{Language, is_ignored_crawl_dir};
#[cfg(unix)]
use crate::sys_unix::current_euid;
use crate::workspace::dir_has_entry_with_ext;

pub use crate::lsp::registry::{
    DEFAULT_IDLE_TTL_SECS, DEFAULT_MAX_WORKERS, LensConfig, ResolvedBackend, ServerOverride,
    env_allows_workspace_bins, find_executable_in_paths, load_config, resolve_state_dir,
    workspace_bins_allowed,
};
pub use crate::lsp::toolchains::{
    detect_compiler_binary, detect_compiler_binary_with_opts, install_hint_for, resolve_backend,
    resolve_backend_with_opts,
};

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

fn dir_has_shallow_source_ext(dir: &Path, ext: &str) -> bool {
    let walker = WalkBuilder::new(dir)
        .hidden(true)
        .git_ignore(true)
        .max_depth(Some(6))
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry.file_type().is_some_and(|ft| ft.is_dir())
                || !is_non_project_subdir(&entry.file_name().to_string_lossy())
        })
        .build();
    for entry in walker.flatten().take(256) {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let p = entry.path();
        if p.extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        {
            return true;
        }
    }
    false
}

fn has_jvm_sources(dir: &Path, standard_dirs: &[&str], ext: &str) -> bool {
    standard_dirs.iter().any(|d| dir.join(d).is_dir()) || dir_has_shallow_source_ext(dir, ext)
}

fn detect_jvm_languages(dir: &Path, langs: &mut Vec<Language>) {
    if has_any_file(dir, &["build.sbt", "build.sc"]) {
        langs.push(Language::Scala);
    }
    let has_gradle_or_maven = has_any_file(
        dir,
        &[
            "pom.xml",
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ],
    );
    if !has_gradle_or_maven {
        return;
    }
    let has_kotlin = has_jvm_sources(
        dir,
        &[
            "src/main/kotlin",
            "src/test/kotlin",
            "src/commonMain/kotlin",
        ],
        "kt",
    );
    let has_scala = langs.contains(&Language::Scala)
        || has_jvm_sources(dir, &["src/main/scala", "src/test/scala"], "scala");
    let has_java = has_jvm_sources(dir, &["src/main/java", "src/test/java"], "java");
    if has_java || (!has_kotlin && !has_scala) {
        langs.push(Language::Java);
    }
    if has_kotlin {
        langs.push(Language::Kotlin);
    }
    if has_scala && !langs.contains(&Language::Scala) {
        langs.push(Language::Scala);
    }
}

struct DirMarkerRule {
    lang: Language,
    files: &'static [&'static str],
    exts: &'static [&'static str],
    allow_dir_exts: bool,
}

const DIR_MARKER_RULES: &[DirMarkerRule] = &[
    DirMarkerRule {
        lang: Language::Go,
        files: &["go.work", "go.mod"],
        exts: &[],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::TypeScript,
        files: &["tsconfig.json", "jsconfig.json", "package.json"],
        exts: &[],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::Rust,
        files: &["Cargo.toml"],
        exts: &[],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::Python,
        files: &[
            "pyproject.toml",
            "pyrightconfig.json",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
            "Pipfile",
        ],
        exts: &[],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::Swift,
        files: &["Package.swift"],
        exts: &["xcodeproj", "xcworkspace"],
        allow_dir_exts: true,
    },
    DirMarkerRule {
        lang: Language::Php,
        files: &[
            "composer.json",
            "phpstan.neon",
            "phpstan.neon.dist",
            "psalm.xml",
        ],
        exts: &[],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::Ruby,
        files: &["Gemfile", "Rakefile", ".ruby-version"],
        exts: &["gemspec"],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::CSharp,
        files: &["Directory.Build.props", "global.json"],
        exts: &["csproj", "sln", "slnx"],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::Cpp,
        files: &[
            "compile_commands.json",
            "CMakeLists.txt",
            "meson.build",
            ".clangd",
            "compile_flags.txt",
        ],
        exts: &[],
        allow_dir_exts: false,
    },
    DirMarkerRule {
        lang: Language::Lua,
        files: &[
            ".luarc.json",
            ".luarc.jsonc",
            ".luacheckrc",
            "stylua.toml",
            ".busted",
        ],
        exts: &["rockspec"],
        allow_dir_exts: false,
    },
];

fn detect_dir_languages(dir: &Path) -> Vec<Language> {
    let mut langs = Vec::new();
    for rule in DIR_MARKER_RULES {
        let matched = has_any_file(dir, rule.files)
            || (!rule.exts.is_empty()
                && dir_has_entry_with_ext(dir, rule.exts, rule.allow_dir_exts))
            || (rule.lang == Language::Cpp
                && dir.join("build").join("compile_commands.json").is_file());
        if matched {
            langs.push(rule.lang);
        }
    }
    detect_jvm_languages(dir, &mut langs);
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

    #[test]
    fn disambiguates_jvm_gradle_dsl_and_detects_extended_languages() {
        // 1. Java-only project using Gradle Kotlin DSL (`build.gradle.kts`) must NOT detect Kotlin.
        let java_only = tempfile::tempdir().unwrap();
        fs::write(
            java_only.path().join("build.gradle.kts"),
            "plugins { java }\n",
        )
        .unwrap();
        fs::create_dir_all(java_only.path().join("src/main/java")).unwrap();
        fs::write(
            java_only.path().join("src/main/java/App.java"),
            "class App {}\n",
        )
        .unwrap();
        let java_langs = detect_workspace_languages(java_only.path());
        assert_eq!(java_langs, vec![Language::Java]);

        // 2. Kotlin-only Gradle project must detect Kotlin without false-positive Java.
        let kt_only = tempfile::tempdir().unwrap();
        fs::write(kt_only.path().join("build.gradle.kts"), "").unwrap();
        fs::create_dir_all(kt_only.path().join("src/main/kotlin")).unwrap();
        fs::write(kt_only.path().join("src/main/kotlin/App.kt"), "class App\n").unwrap();
        assert_eq!(
            detect_workspace_languages(kt_only.path()),
            vec![Language::Kotlin]
        );

        // 2b. Multi-module Kotlin Gradle repo (`app/src/main/kotlin/com/App.kt`, depth 5) detects Kotlin.
        let kt_multi = tempfile::tempdir().unwrap();
        fs::write(kt_multi.path().join("settings.gradle.kts"), "").unwrap();
        fs::create_dir_all(kt_multi.path().join("app/src/main/kotlin/com")).unwrap();
        fs::write(
            kt_multi.path().join("app/src/main/kotlin/com/App.kt"),
            "class App\n",
        )
        .unwrap();
        assert_eq!(
            detect_workspace_languages(kt_multi.path()),
            vec![Language::Kotlin]
        );

        // 3. Multi-language repo detects Scala, Swift, PHP, Ruby, C#, and Lua.
        let multi = tempfile::tempdir().unwrap();
        let ws = multi.path();
        fs::write(ws.join("build.sbt"), "").unwrap();
        fs::write(ws.join("Package.swift"), "").unwrap();
        fs::write(ws.join("composer.json"), "{}").unwrap();
        fs::write(ws.join("Gemfile"), "").unwrap();
        fs::write(ws.join("Demo.csproj"), "<Project />").unwrap();
        fs::write(ws.join(".luarc.json"), "{}").unwrap();
        let detected: HashSet<Language> = detect_workspace_languages(ws).into_iter().collect();
        for expected in [
            Language::Scala,
            Language::Swift,
            Language::Php,
            Language::Ruby,
            Language::CSharp,
            Language::Lua,
        ] {
            assert!(
                detected.contains(&expected),
                "expected {:?} in {:?}",
                expected,
                detected
            );
        }
    }

    #[test]
    fn resolves_extension_based_language_roots_for_csharp_swift_ruby_lua() {
        use crate::workspace::resolve_language_root;

        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();

        fs::write(ws.join("App.sln"), "").unwrap();
        let cs_sub = ws.join("src/Core");
        fs::create_dir_all(&cs_sub).unwrap();
        fs::write(cs_sub.join("Core.csproj"), "<Project />").unwrap();
        let cs_file = cs_sub.join("Auth.cs");
        fs::write(&cs_file, "class Auth {}").unwrap();
        assert_eq!(resolve_language_root(ws, &cs_file, Language::CSharp), ws);

        let rb_sub = ws.join("gems/auth/lib");
        fs::create_dir_all(&rb_sub).unwrap();
        fs::write(ws.join("gems/auth/auth.gemspec"), "").unwrap();
        let rb_file = rb_sub.join("auth.rb");
        fs::write(&rb_file, "module Auth; end").unwrap();
        assert_eq!(
            resolve_language_root(ws, &rb_file, Language::Ruby),
            ws.join("gems/auth")
        );

        let sw_sub = ws.join("ios/App/Sources");
        fs::create_dir_all(&sw_sub).unwrap();
        fs::create_dir_all(ws.join("ios/App/App.xcodeproj")).unwrap();
        let sw_file = sw_sub.join("Auth.swift");
        fs::write(&sw_file, "struct Auth {}").unwrap();
        assert_eq!(
            resolve_language_root(ws, &sw_file, Language::Swift),
            ws.join("ios/App")
        );

        let lua_sub = ws.join("plugins/auth/lua");
        fs::create_dir_all(&lua_sub).unwrap();
        fs::write(ws.join("plugins/auth/auth-1.0.rockspec"), "").unwrap();
        let lua_file = lua_sub.join("init.lua");
        fs::write(&lua_file, "return {}").unwrap();
        assert_eq!(
            resolve_language_root(ws, &lua_file, Language::Lua),
            ws.join("plugins/auth")
        );
    }
}
