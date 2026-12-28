use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::process::Command as TokioCommand;
use tokio::task::JoinSet;

use ignore::WalkBuilder;

use crate::error::{AppError, sanitize_inline};
use crate::lsp::backends::{
    detect_compiler_binary_with_opts, detect_workspace_languages, load_config, resolve_state_dir,
};
use crate::protocol::{
    CheckData, CompilerCheckSection, Confidence, DiagnosticItem, Language, ResponseEnvelope,
};
use crate::syntax::analyze_file;
use crate::workspace::{detect_file_language, read_source_bounded};

const MAX_COMPILER_OUTPUT_LINES: usize = 60;
const MAX_COMPILER_OUTPUT_BYTES: usize = 8 * 1024;

/// Run native compilers concurrently for all detected languages in `workspace`.
pub async fn execute_workspace_check(
    workspace: &Path,
    wait_ms: u64,
    allow_workspace_bins: bool,
) -> Result<ResponseEnvelope<CheckData>, AppError> {
    let started = Instant::now();
    let timeout = Duration::from_millis(wait_ms.clamp(5_000, 300_000));
    let config = load_config(&resolve_state_dir());
    let detected = detect_workspace_languages(workspace);

    if detected.is_empty() {
        return Ok(empty_workspace_check_response(workspace, started));
    }

    let mut tasks: JoinSet<(CompilerCheckSection, usize, usize)> = JoinSet::new();
    let mut warnings = Vec::new();
    let mut skipped_any = false;

    for lang in detected {
        let Some((compiler, args, display_cmd)) = resolve_compiler_plan(
            workspace,
            lang,
            &config,
            allow_workspace_bins,
            &mut warnings,
            &mut skipped_any,
        ) else {
            continue;
        };
        let ws = workspace.to_path_buf();
        let lang_str = lang.as_str().to_string();
        tasks.spawn(async move {
            run_compiler_command(&ws, lang_str, compiler, args, display_cmd, timeout).await
        });
    }

    let mut sections = Vec::new();
    let mut error_count = 0usize;
    let mut warning_count = 0usize;
    while let Some(joined) = tasks.join_next().await {
        if let Ok((sec, errs, warns)) = joined {
            error_count += errs;
            warning_count += warns;
            sections.push(sec);
        }
    }
    sections.sort_by(|a, b| a.language.cmp(&b.language));
    Ok(build_workspace_check_envelope(
        workspace,
        sections,
        error_count,
        warning_count,
        skipped_any,
        warnings,
        started,
    ))
}

fn build_workspace_check_envelope(
    workspace: &Path,
    sections: Vec<CompilerCheckSection>,
    error_count: usize,
    warning_count: usize,
    skipped_any: bool,
    warnings: Vec<String>,
    started: Instant,
) -> ResponseEnvelope<CheckData> {
    let confidence = if sections.is_empty() {
        Confidence::Textual
    } else if skipped_any {
        Confidence::Partial
    } else {
        Confidence::Exact
    };
    let mut env = ResponseEnvelope::new(
        "check",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        CheckData {
            mode: "workspace".into(),
            session_id: None,
            checked_files: Vec::new(),
            deferred: false,
            clean: !sections.is_empty()
                && !skipped_any
                && error_count == 0
                && sections.iter().all(|s| s.ok),
            error_count,
            warning_count,
            introduced: Vec::new(),
            resolved: Vec::new(),
            remaining: Vec::new(),
            remaining_total: 0,
            compiler_sections: sections,
        },
    );
    env.backend = Some("native-compiler".into());
    env.warnings = warnings;
    env
}

fn empty_workspace_check_response(
    workspace: &Path,
    started: Instant,
) -> ResponseEnvelope<CheckData> {
    let mut env = ResponseEnvelope::new(
        "check",
        workspace.display().to_string(),
        Confidence::Textual,
        started.elapsed().as_millis() as u64,
        CheckData {
            mode: "workspace".into(),
            session_id: None,
            checked_files: Vec::new(),
            deferred: false,
            clean: false,
            error_count: 0,
            warning_count: 0,
            introduced: Vec::new(),
            resolved: Vec::new(),
            remaining: Vec::new(),
            remaining_total: 0,
            compiler_sections: Vec::new(),
        },
    );
    env.warnings.push(
        "No Go (`go.mod`/`go.work`), TypeScript (`tsconfig.json`), or Rust (`Cargo.toml`) project markers found in workspace root."
            .into(),
    );
    env
}

fn resolve_compiler_plan(
    workspace: &Path,
    lang: Language,
    config: &crate::lsp::backends::LensConfig,
    allow_workspace_bins: bool,
    warnings: &mut Vec<String>,
    skipped_any: &mut bool,
) -> Option<(PathBuf, Vec<String>, String)> {
    let Some(compiler) =
        detect_compiler_binary_with_opts(workspace, lang, config, allow_workspace_bins)
    else {
        *skipped_any = true;
        warnings.push(format!(
            "Native compiler for {} not found on PATH.",
            lang.as_str()
        ));
        return None;
    };
    let (args, display_cmd) = match lang {
        Language::Go => (
            vec!["build".into(), "./...".into()],
            "go build ./...".into(),
        ),
        Language::TypeScript | Language::JavaScript => {
            if !workspace.join("tsconfig.json").is_file() {
                warnings.push(
                    "TypeScript/JS detected via package.json, but no `tsconfig.json` found; skipping `tsc --noEmit`."
                        .into(),
                );
                return None;
            }
            let bin_name = compiler
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("tsc");
            (
                vec!["--noEmit".into(), "--pretty".into(), "false".into()],
                format!("{bin_name} --noEmit --pretty false"),
            )
        }
        Language::Rust => (
            vec!["check".into(), "--message-format=short".into()],
            "cargo check --message-format=short".into(),
        ),
    };
    Some((compiler, args, display_cmd))
}

async fn run_compiler_command(
    workspace: &Path,
    language: String,
    compiler: PathBuf,
    args: Vec<String>,
    display_cmd: String,
    timeout: Duration,
) -> (CompilerCheckSection, usize, usize) {
    let mut cmd = TokioCommand::new(&compiler);
    cmd.args(&args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return compiler_error_section(
                language,
                display_cmd,
                -1,
                format!("Failed to spawn compiler: {e}"),
            );
        }
    };

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => build_compiler_section(language, display_cmd, out),
        Ok(Err(e)) => compiler_error_section(
            language,
            display_cmd,
            -1,
            format!("Compiler process error: {e}"),
        ),
        Err(_) => compiler_error_section(
            language,
            display_cmd,
            124,
            format!("Compiler timed out after {}s.", timeout.as_secs()),
        ),
    }
}

fn compiler_error_section(
    language: String,
    command: String,
    exit_code: i32,
    output: String,
) -> (CompilerCheckSection, usize, usize) {
    (
        CompilerCheckSection {
            language,
            command,
            exit_code,
            ok: false,
            output,
        },
        1,
        0,
    )
}

fn build_compiler_section(
    language: String,
    command: String,
    out: std::process::Output,
) -> (CompilerCheckSection, usize, usize) {
    let exit_code = out.status.code().unwrap_or(-1);
    let ok = out.status.success();
    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let (parsed_errs, warns) = count_compiler_diagnostics(&combined);
    let errs = if ok { 0 } else { parsed_errs.max(1) };
    (
        CompilerCheckSection {
            language,
            command,
            exit_code,
            ok,
            output: truncate_compiler_output(&combined),
        },
        errs,
        warns,
    )
}

fn count_compiler_diagnostics(output: &str) -> (usize, usize) {
    let mut errors = 0usize;
    let mut warnings = 0usize;
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("error[")
            || lower.contains(": error:")
            || lower.contains("error ts")
            || (lower.contains(".go:") && !lower.starts_with('#') && !lower.contains("warning"))
        {
            errors += 1;
        } else if lower.contains(": warning:") || lower.starts_with("warning:") {
            warnings += 1;
        }
    }
    (errors, warnings)
}

fn truncate_compiler_output(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    for line in raw.lines() {
        let clean = sanitize_inline(line);
        if clean.is_empty() {
            continue;
        }
        if lines.len() >= MAX_COMPILER_OUTPUT_LINES
            || total_bytes + clean.len() + 1 > MAX_COMPILER_OUTPUT_BYTES
        {
            truncated = true;
            break;
        }
        total_bytes += clean.len() + 1;
        lines.push(clean);
    }
    if truncated {
        lines.push("... (output truncated)".into());
    }
    lines.join("\n")
}

/// Discover local workspace files that import any of `targets` using L1 tree-sitter imports.
pub(crate) fn discover_local_dependents(
    workspace: &Path,
    targets: &[PathBuf],
    limit: usize,
) -> Vec<PathBuf> {
    let target_set: std::collections::HashSet<&Path> =
        targets.iter().map(PathBuf::as_path).collect();
    let target_langs: std::collections::HashSet<Language> = targets
        .iter()
        .filter_map(|p| detect_file_language(p).map(Language::worker_group))
        .collect();
    let target_stems = collect_target_stems(targets);
    let go_dirs: std::collections::HashSet<&Path> = targets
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
            !matches!(
                name.as_ref(),
                "node_modules" | "target" | "vendor" | "dist" | ".git"
            )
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

fn collect_target_stems(targets: &[PathBuf]) -> std::collections::HashSet<String> {
    targets
        .iter()
        .filter_map(|p| {
            let stem = p.file_stem()?.to_str()?;
            if stem == "mod" || stem == "index" {
                p.parent()?.file_name()?.to_str().map(str::to_string)
            } else {
                Some(stem.to_string())
            }
        })
        .collect()
}

fn file_imports_any_stem(
    lang: Language,
    path: &Path,
    target_stems: &std::collections::HashSet<String>,
) -> bool {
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
            .trim_end_matches(".cjs");
        cleaned
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$')
            .filter(|seg| {
                !seg.is_empty()
                    && !matches!(
                        *seg,
                        "use" | "pub" | "crate" | "super" | "self" | "mod" | "as"
                    )
            })
            .any(|seg| target_stems.contains(seg))
    })
}

pub fn format_check_human(env: &ResponseEnvelope<CheckData>) -> String {
    let d = &env.data;
    let mut out = format!(
        "check [{} | {} | {}] errors={} warnings={}{}\n",
        d.mode,
        env.backend.as_deref().unwrap_or("none"),
        env.confidence.as_str(),
        d.error_count,
        d.warning_count,
        if d.deferred { " (deferred)" } else { "" }
    );
    if !d.compiler_sections.is_empty() {
        append_compiler_sections(&mut out, &d.compiler_sections);
    } else {
        append_diagnostic_sections(&mut out, d);
    }
    for w in &env.warnings {
        out.push_str(&format!("  warning: {w}\n"));
    }
    out
}

fn append_compiler_sections(out: &mut String, sections: &[CompilerCheckSection]) {
    for sec in sections {
        let status = if sec.ok { "PASS" } else { "FAIL" };
        out.push_str(&format!(
            "  [{}] {} — `{}` (exit {})\n",
            status, sec.language, sec.command, sec.exit_code
        ));
        for line in sec.output.lines() {
            out.push_str(&format!("    {line}\n"));
        }
    }
}

fn append_diagnostic_sections(out: &mut String, d: &CheckData) {
    if !d.introduced.is_empty() {
        out.push_str(&format!("  introduced ({}):\n", d.introduced.len()));
        for item in &d.introduced {
            out.push_str(&format_diag_line("+", item));
        }
    }
    if !d.resolved.is_empty() {
        out.push_str(&format!("  resolved ({}):\n", d.resolved.len()));
        for item in &d.resolved {
            out.push_str(&format_diag_line("-", item));
        }
    }
    if !d.remaining.is_empty() {
        let label = if d.mode == "delta" {
            "pre-existing"
        } else {
            "diagnostics"
        };
        out.push_str(&format!(
            "  {} ({} shown / {} total):\n",
            label,
            d.remaining.len(),
            d.remaining_total
        ));
        for item in &d.remaining {
            out.push_str(&format_diag_line(" ", item));
        }
    } else if d.introduced.is_empty() && !d.deferred {
        out.push_str("  clean (0 diagnostics)\n");
    }
}

fn format_diag_line(prefix: &str, item: &DiagnosticItem) -> String {
    let code = item
        .code
        .as_deref()
        .map(|c| format!(" [{c}]"))
        .unwrap_or_default();
    let sym = item
        .symbol
        .as_deref()
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    format!(
        "   {prefix} {}:{}:{} {}{}{} — {}\n",
        item.file,
        item.line,
        item.col,
        item.severity.as_str(),
        code,
        sym,
        item.message
    )
}
