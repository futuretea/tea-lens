use std::path::Path;
use std::time::Instant;

use ignore::WalkBuilder;

use crate::error::AppError;
use crate::protocol::{Confidence, FileOutline, OutlineData, ResponseEnvelope};
use crate::syntax::analyze_file;
use crate::workspace::{
    detect_file_language, read_source_bounded, relative_display, resolve_in_workspace,
    resolve_workspace_root,
};

pub struct OutlineOptions {
    pub path: String,
    pub exported_only: bool,
    pub max_items_per_file: usize,
    pub max_files: usize,
}

pub fn run_outline(
    cwd: &Path,
    opts: OutlineOptions,
) -> Result<ResponseEnvelope<OutlineData>, AppError> {
    let started = Instant::now();
    let workspace = resolve_workspace_root(cwd)?;
    let raw_target = if Path::new(&opts.path).is_absolute() {
        Path::new(&opts.path).to_path_buf()
    } else {
        cwd.join(&opts.path)
    };
    let target = resolve_in_workspace(&workspace, &raw_target, false)?;
    let files_to_scan = collect_outline_files(&target, &opts.path)?;

    let total_files = files_to_scan.len();
    let truncated_files = total_files > opts.max_files;
    let mut outlines = Vec::new();
    let mut warnings = Vec::new();

    for path in files_to_scan.into_iter().take(opts.max_files) {
        if let Some(outline) = outline_single_file(&workspace, &path, &opts, &mut warnings) {
            outlines.push(outline);
        }
    }

    let mut env = ResponseEnvelope::new(
        "outline",
        workspace.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        OutlineData {
            files: outlines,
            total_files,
            truncated_files,
        },
    );
    env.backend = Some("tree-sitter".into());
    env.warnings = warnings;
    Ok(env)
}

fn collect_outline_files(
    target: &Path,
    raw_display: &str,
) -> Result<Vec<std::path::PathBuf>, AppError> {
    if target.is_file() {
        return Ok(vec![target.to_path_buf()]);
    }
    if !target.is_dir() {
        return Err(AppError::not_found(
            format!("Path not found: `{raw_display}`"),
            None,
        ));
    }
    let mut files = Vec::new();
    let walker = WalkBuilder::new(target)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                "node_modules" | "target" | "vendor" | "dist" | ".git"
            )
        })
        .build();
    for entry in walker.flatten() {
        let p = entry.path();
        if p.is_file() && detect_file_language(p).is_some() {
            files.push(p.to_path_buf());
        }
    }
    files.sort();
    Ok(files)
}

fn outline_single_file(
    workspace: &Path,
    path: &Path,
    opts: &OutlineOptions,
    warnings: &mut Vec<String>,
) -> Option<FileOutline> {
    let lang = detect_file_language(path)?;
    let rel = relative_display(workspace, path);
    let content = match read_source_bounded(path) {
        Ok(c) => c,
        Err(err) => {
            warnings.push(format!("Skipped `{rel}`: {err}"));
            return None;
        }
    };
    let parsed = match analyze_file(lang, path, &content) {
        Ok(p) => p,
        Err(err) => {
            warnings.push(format!("Parse warning for `{rel}`: {err}"));
            return None;
        }
    };

    let mut items: Vec<_> = parsed
        .symbols
        .into_iter()
        .map(|s| s.item)
        .filter(|i| !opts.exported_only || i.exported)
        .collect();
    let total_items = items.len();
    let truncated = total_items > opts.max_items_per_file;
    items.truncate(opts.max_items_per_file);

    Some(FileOutline {
        file: rel,
        language: lang.as_str().into(),
        total_lines: parsed.total_lines,
        total_items,
        truncated,
        items,
    })
}

pub fn format_outline_human(env: &ResponseEnvelope<OutlineData>) -> String {
    let mut out = String::new();
    if env.data.files.is_empty() {
        out.push_str("No supported source files found.\n");
        return out;
    }
    for file in &env.data.files {
        out.push_str(&format!(
            "{} ({}, {} lines, {} symbols{})\n",
            file.file,
            file.language,
            file.total_lines,
            file.total_items,
            if file.truncated { ", truncated" } else { "" }
        ));
        for item in &file.items {
            let vis = if item.exported { "pub" } else { "priv" };
            let name = match &item.container {
                Some(c) => format!("{c}.{}", item.name),
                None => item.name.clone(),
            };
            out.push_str(&format!(
                "  L{}-{} [{} {}] {}: {}\n",
                item.start_line, item.end_line, vis, item.kind, name, item.signature
            ));
        }
    }
    if env.data.truncated_files {
        out.push_str(&format!(
            "... showing {} of {} files (raise --max-files to see more)\n",
            env.data.files.len(),
            env.data.total_files
        ));
    }
    out
}
