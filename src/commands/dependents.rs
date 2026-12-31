use std::collections::HashSet;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use crate::protocol::Language;
use crate::syntax::analyze_file;
use crate::workspace::{detect_file_language, is_ignored_crawl_dir, read_source_bounded};

/// Discover local workspace files that import any of `targets` using L1 tree-sitter imports.
pub(crate) fn discover_local_dependents(
    workspace: &Path,
    targets: &[PathBuf],
    limit: usize,
) -> Vec<PathBuf> {
    let target_set: HashSet<&Path> = targets.iter().map(PathBuf::as_path).collect();
    let target_langs: HashSet<Language> = targets
        .iter()
        .filter_map(|p| detect_file_language(p).map(Language::worker_group))
        .collect();
    let target_stems = collect_target_stems(targets);
    let go_dirs: HashSet<&Path> = targets
        .iter()
        .filter(|p| detect_file_language(p) == Some(Language::Go))
        .filter_map(|p| p.parent())
        .collect();

    let walker = WalkBuilder::new(workspace)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !is_ignored_crawl_dir(&name)
        })
        .build();

    let mut dependents = Vec::new();
    for entry in walker.flatten() {
        if dependents.len() >= limit {
            break;
        }
        let path = entry.path();
        if !path.is_file() || target_set.contains(path) {
            continue;
        }
        let Some(lang) = detect_file_language(path) else {
            continue;
        };
        if !target_langs.contains(&lang.worker_group()) {
            continue;
        }
        if (lang == Language::Go && path.parent().is_some_and(|dir| go_dirs.contains(dir)))
            || file_imports_any_stem(lang, path, &target_stems)
        {
            dependents.push(path.to_path_buf());
        }
    }
    dependents
}

fn collect_target_stems(targets: &[PathBuf]) -> HashSet<String> {
    targets
        .iter()
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?;
            if matches!(stem, "mod" | "index" | "__init__" | "init") {
                p.parent()?.file_name()?.to_str().map(str::to_string)
            } else {
                Some(stem.to_string())
            }
        })
        .collect()
}

fn file_imports_any_stem(lang: Language, path: &Path, target_stems: &HashSet<String>) -> bool {
    let Ok(content) = read_source_bounded(path) else {
        return false;
    };
    let Ok(info) = analyze_file(lang, path, &content) else {
        return false;
    };
    info.local_imports.iter().any(|imp| {
        let cleaned = imp
            .trim()
            .trim_end_matches(';')
            .trim_end_matches(".ts")
            .trim_end_matches(".tsx")
            .trim_end_matches(".js")
            .trim_end_matches(".jsx")
            .trim_end_matches(".mjs")
            .trim_end_matches(".cjs")
            .trim_end_matches(".pyi")
            .trim_end_matches(".py")
            .trim_end_matches(".java")
            .trim_end_matches(".kts")
            .trim_end_matches(".kt")
            .trim_end_matches(".scala")
            .trim_end_matches(".sc")
            .trim_end_matches(".swift")
            .trim_end_matches(".phtml")
            .trim_end_matches(".php")
            .trim_end_matches(".rake")
            .trim_end_matches(".rb")
            .trim_end_matches(".cs")
            .trim_end_matches(".lua")
            .trim_end_matches(".hpp")
            .trim_end_matches(".hxx")
            .trim_end_matches(".hh")
            .trim_end_matches(".h");
        cleaned
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
            .filter(|seg| {
                !seg.is_empty()
                    && !matches!(
                        *seg,
                        "use"
                            | "pub"
                            | "crate"
                            | "super"
                            | "self"
                            | "mod"
                            | "as"
                            | "from"
                            | "import"
                            | "using"
                            | "require"
                            | "require_relative"
                            | "include"
                            | "namespace"
                            | "package"
                    )
            })
            .any(|seg| target_stems.contains(seg))
    })
}
