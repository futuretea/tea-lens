use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::commands::rename_apply::{
    ParsedFileEdits, PreparedFileWrite, apply_edits_in_memory, commit_writes_atomically,
    parse_workspace_edit,
};
use crate::commands::rename_policy::{
    compute_plan_hash, find_forbidden_paths, validate_new_identifier,
};
use crate::completeness::{check_completeness, format_completeness_warning_with_scope};
use crate::daemon::pool::{ManagedWorker, WorkerPool};
use crate::error::{AppError, sanitize_inline};
use crate::lsp::backends::install_hint_for;
use crate::lsp::client::LspClient;
use crate::protocol::{Confidence, LocationHit, RenameData, RenameFileSummary, ResponseEnvelope};
use crate::syntax::{ResolvedSymbolTarget, resolve_symbol_target};
use crate::workspace::{
    canonicalize_existing_path, line_text_1based, read_source_bounded, relative_display,
    resolve_language_root, resolve_workspace_root, uri_from_path,
};

pub struct RenameOptions {
    pub apply: bool,
    pub force: bool,
    pub timeout_ms: u64,
    pub forbid_globs: Vec<String>,
    pub expected_plan_hash: Option<String>,
    pub allow_workspace_bins: bool,
}

struct RenamePlan {
    covered_hits: Vec<LocationHit>,
    file_summaries: Vec<RenameFileSummary>,
    prepared_writes: Vec<PreparedFileWrite>,
    total_edits: usize,
}

pub async fn execute_rename(
    pool: &Arc<WorkerPool>,
    workspace_raw: &Path,
    target: &str,
    new_name: &str,
    opts: RenameOptions,
) -> Result<ResponseEnvelope<RenameData>, AppError> {
    let started = Instant::now();
    let workspace = resolve_workspace_root(workspace_raw)?;
    let resolved = resolve_symbol_target(&workspace, target)?;
    validate_new_identifier(resolved.language, new_name)?;
    if resolved.symbol == new_name {
        return Err(AppError::usage(
            format!("New symbol name `{new_name}` is identical to current name."),
            None,
        ));
    }

    let lang_root = resolve_language_root(&workspace, &resolved.abs_path, resolved.language);
    let timeout = Duration::from_millis(opts.timeout_ms.clamp(500, 60_000));
    let worker = require_rename_worker(
        pool,
        &workspace,
        &lang_root,
        &resolved,
        opts.allow_workspace_bins,
    )
    .await?;
    let (client, backend_name) = {
        let g = worker.lock().await;
        (Arc::clone(&g.client), g.backend_name.clone())
    };
    let (indexing, edits_by_file) = fetch_rename_edits(
        &client,
        &worker,
        &workspace,
        &resolved,
        &backend_name,
        new_name,
        timeout,
    )
    .await?;
    let cwd_canon = canonicalize_existing_path(workspace_raw);
    finalize_rename(
        pool,
        &workspace,
        cwd_canon.as_deref(),
        &lang_root,
        resolved,
        backend_name,
        new_name,
        indexing,
        &edits_by_file,
        opts,
        started,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finalize_rename(
    pool: &Arc<WorkerPool>,
    workspace: &Path,
    cwd_root: Option<&Path>,
    lang_root: &Path,
    resolved: ResolvedSymbolTarget,
    backend_name: String,
    new_name: &str,
    indexing: bool,
    edits_by_file: &BTreeMap<PathBuf, ParsedFileEdits>,
    opts: RenameOptions,
    started: Instant,
) -> Result<ResponseEnvelope<RenameData>, AppError> {
    let plan = build_rename_plan(workspace, edits_by_file)?;
    let plan_hash = compute_plan_hash(workspace, &resolved.symbol, new_name, &plan.prepared_writes);
    let blocked_paths = find_forbidden_paths(
        workspace,
        cwd_root,
        &plan.prepared_writes,
        &opts.forbid_globs,
    )?;
    let (confidence, completeness, mut warnings) = assess_rename_completeness(
        workspace,
        lang_root,
        &resolved,
        indexing,
        &plan.covered_hits,
    );
    if !blocked_paths.is_empty() {
        warnings.push(format!(
            "Rename touches {} protected/forbidden path(s): {}",
            blocked_paths.len(),
            blocked_paths.join(", ")
        ));
    }
    let mutated_files = if opts.apply {
        apply_rename_plan(
            pool,
            workspace,
            lang_root,
            resolved.language,
            confidence,
            &opts,
            &plan_hash,
            &blocked_paths,
            &warnings,
            &plan.prepared_writes,
        )
        .await?
    } else {
        Vec::new()
    };
    let mut env = ResponseEnvelope::new(
        "rename",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        RenameData {
            old_name: resolved.symbol,
            new_name: new_name.to_string(),
            applied: opts.apply,
            plan_hash,
            total_files: plan.file_summaries.len(),
            total_edits: plan.total_edits,
            files: plan.file_summaries,
            blocked_paths,
            mutated_files,
            completeness,
        },
    );
    env.language = Some(resolved.language.as_str().into());
    env.backend = Some(backend_name);
    env.warnings = warnings;
    Ok(env)
}

async fn require_rename_worker(
    pool: &Arc<WorkerPool>,
    workspace: &Path,
    lang_root: &Path,
    resolved: &ResolvedSymbolTarget,
    allow_workspace_bins: bool,
) -> Result<Arc<tokio::sync::Mutex<ManagedWorker>>, AppError> {
    let worker_opt = pool
        .sync_worker(
            workspace,
            lang_root,
            resolved.language,
            std::slice::from_ref(&resolved.abs_path),
            allow_workspace_bins,
        )
        .await?;
    let Some((worker, _)) = worker_opt else {
        return Err(AppError::backend(
            format!(
                "Semantic rename requires an installed L3 LSP backend for {} (refusing blind textual rename).",
                resolved.language.as_str()
            ),
            Some(install_hint_for(resolved.language).into()),
        ));
    };
    let (supports_rename, backend_name) = {
        let g = worker.lock().await;
        (
            g.client.capabilities.supports_rename,
            g.backend_name.clone(),
        )
    };
    if !supports_rename {
        return Err(AppError::backend(
            format!("LSP backend `{backend_name}` does not advertise renameProvider capability."),
            None,
        ));
    }
    Ok(worker)
}

async fn fetch_rename_edits(
    client: &LspClient,
    worker: &tokio::sync::Mutex<ManagedWorker>,
    workspace: &Path,
    resolved: &ResolvedSymbolTarget,
    backend_name: &str,
    new_name: &str,
    timeout: Duration,
) -> Result<(bool, BTreeMap<PathBuf, ParsedFileEdits>), AppError> {
    client
        .wait_for_indexing_grace(Duration::from_millis(800))
        .await;
    let indexing = client.is_indexing().await;
    let uri = uri_from_path(&resolved.abs_path)?;
    let pos = json!({ "line": resolved.line1 - 1, "character": resolved.col_utf16 });

    if client.capabilities.supports_prepare_rename {
        run_prepare_rename(client, resolved, &uri, &pos, timeout).await?;
    }

    let edit_val = client
        .request(
            "textDocument/rename",
            json!({ "textDocument": { "uri": uri }, "position": pos, "newName": new_name }),
            timeout,
        )
        .await?;
    if edit_val.is_null() {
        return Err(AppError::not_found(
            format!(
                "LSP `{backend_name}` returned no rename edits for `{}`.",
                resolved.symbol
            ),
            None,
        ));
    }

    let edits_by_file = parse_workspace_edit(workspace, &edit_val)?;
    if edits_by_file.is_empty() {
        return Err(AppError::not_found(
            format!(
                "LSP `{backend_name}` produced 0 text edits for `{}`.",
                resolved.symbol
            ),
            None,
        ));
    }
    verify_synced_versions(worker, workspace, &edits_by_file).await?;
    Ok((indexing, edits_by_file))
}

async fn run_prepare_rename(
    client: &LspClient,
    resolved: &ResolvedSymbolTarget,
    uri: &str,
    pos: &serde_json::Value,
    timeout: Duration,
) -> Result<(), AppError> {
    let prep = match client
        .request(
            "textDocument/prepareRename",
            json!({ "textDocument": { "uri": uri }, "position": pos }),
            timeout,
        )
        .await
    {
        Ok(v) => v,
        Err(e) if e.category == "lsp_timeout" || e.category == "lsp_dead" => return Err(e),
        Err(e) => {
            return Err(AppError::refused(
                format!("LSP prepareRename rejected `{}`: {e}", resolved.symbol),
                None,
            ));
        }
    };
    if prep.is_null() {
        return Err(AppError::refused(
            format!(
                "Symbol `{}` at {}:{} is not renameable.",
                resolved.symbol, resolved.rel_path, resolved.line1
            ),
            None,
        ));
    }
    Ok(())
}

async fn verify_synced_versions(
    worker: &tokio::sync::Mutex<ManagedWorker>,
    workspace: &Path,
    edits_by_file: &BTreeMap<PathBuf, ParsedFileEdits>,
) -> Result<(), AppError> {
    let guard = worker.lock().await;
    for (abs_path, file_edits) in edits_by_file {
        if let Some(expected_ver) = file_edits.expected_version
            && let Some(synced_ver) = guard.sync.current_version(abs_path)
            && expected_ver != synced_ver as i64
        {
            return Err(AppError::refused(
                format!(
                    "LSP rename edit version mismatch for `{}` (edit targets v{expected_ver}, synced v{synced_ver}).",
                    relative_display(workspace, abs_path)
                ),
                Some("Re-run `tea-lens rename` to compute fresh edits.".into()),
            ));
        }
    }
    Ok(())
}

fn build_rename_plan(
    workspace: &Path,
    edits_by_file: &BTreeMap<PathBuf, ParsedFileEdits>,
) -> Result<RenamePlan, AppError> {
    let mut covered_hits = Vec::new();
    let mut file_summaries = Vec::new();
    let mut prepared_writes = Vec::new();
    let mut total_edits = 0usize;

    for (abs_path, file_edits) in edits_by_file {
        let rel = relative_display(workspace, abs_path);
        let original_text = read_source_bounded(abs_path)?;
        let meta = fs::symlink_metadata(abs_path).map_err(|e| {
            AppError::not_found(format!("Cannot stat `{}`: {e}", abs_path.display()), None)
        })?;
        if meta.file_type().is_symlink() {
            return Err(AppError::refused(
                format!("Refusing to modify symbolic link `{rel}`."),
                None,
            ));
        }

        let updated_text = apply_edits_in_memory(&original_text, &file_edits.edits, &rel)?;
        let mut samples = Vec::new();
        for edit in &file_edits.edits {
            let line1 = edit.start_line0 + 1;
            covered_hits.push(LocationHit {
                file: rel.clone(),
                line: line1,
                col: edit.start_col16 + 1,
                container: None,
                preview: String::new(),
            });
            if samples.len() < 3 {
                let before = line_text_1based(&original_text, line1)
                    .map(sanitize_inline)
                    .unwrap_or_default();
                let after = line_text_1based(&updated_text, line1)
                    .map(sanitize_inline)
                    .unwrap_or_default();
                samples.push(format!("L{line1}: `{before}` -> `{after}`"));
            }
        }
        total_edits += file_edits.edits.len();
        file_summaries.push(RenameFileSummary {
            file: rel,
            edits: file_edits.edits.len(),
            samples,
        });
        prepared_writes.push(PreparedFileWrite {
            abs_path: abs_path.clone(),
            original_bytes: original_text.into_bytes(),
            updated_bytes: updated_text.into_bytes(),
            permissions: meta.permissions(),
        });
    }

    Ok(RenamePlan {
        covered_hits,
        file_summaries,
        prepared_writes,
        total_edits,
    })
}

fn assess_rename_completeness(
    workspace: &Path,
    lang_root: &Path,
    resolved: &ResolvedSymbolTarget,
    indexing: bool,
    covered_hits: &[LocationHit],
) -> (
    Confidence,
    Option<crate::protocol::CompletenessReport>,
    Vec<String>,
) {
    let comp_outcome =
        check_completeness(workspace, resolved.language, &resolved.symbol, covered_hits);
    let mut warnings = Vec::new();
    if comp_outcome.scan_truncated {
        warnings.push(
            "Completeness scan hit timeout or match cap before scanning the full workspace; confidence downgraded to `partial`."
                .into(),
        );
    }
    if let Some(ref report) = comp_outcome.report {
        warnings.push(format_completeness_warning_with_scope(
            workspace,
            lang_root,
            &resolved.symbol,
            report,
        ));
    }
    let confidence = if indexing {
        warnings.push(
            "LSP server is still indexing workspace; rename edit set may be incomplete.".into(),
        );
        Confidence::Warming
    } else if comp_outcome.report.is_some() || comp_outcome.scan_truncated {
        Confidence::Partial
    } else {
        Confidence::Exact
    };
    (confidence, comp_outcome.report, warnings)
}

#[allow(clippy::too_many_arguments)]
async fn apply_rename_plan(
    pool: &Arc<WorkerPool>,
    workspace: &Path,
    lang_root: &Path,
    language: crate::protocol::Language,
    confidence: Confidence,
    opts: &RenameOptions,
    plan_hash: &str,
    blocked_paths: &[String],
    warnings: &[String],
    prepared_writes: &[PreparedFileWrite],
) -> Result<Vec<String>, AppError> {
    if !blocked_paths.is_empty() {
        return Err(AppError::refused(
            format!(
                "Refusing `rename --apply`: touches protected/forbidden path(s): {}",
                blocked_paths.join(", ")
            ),
            Some("Protected paths cannot be overridden by `--force`.".into()),
        ));
    }
    if let Some(raw_expected) = opts.expected_plan_hash.as_deref() {
        let expected = raw_expected.trim();
        if expected.is_empty() || expected != plan_hash {
            return Err(AppError::refused(
                format!(
                    "Refusing `rename --apply`: plan_hash mismatch (expected `{}`, computed `{plan_hash}`).",
                    sanitize_inline(expected)
                ),
                Some("Workspace edits changed since preview (or --plan-hash was empty); re-run `tea-lens rename` to inspect the updated plan.".into()),
            ));
        }
    }
    if confidence != Confidence::Exact && !opts.force {
        return Err(AppError::refused(
            format!(
                "Refusing `rename --apply` because confidence is `{}` (not `exact`): {}",
                confidence.as_str(),
                warnings.join("; ")
            ),
            Some("Run without `--apply` to inspect uncovered occurrences, or pass `--force` to apply anyway.".into()),
        ));
    }
    commit_writes_atomically(workspace, prepared_writes)?;
    let edited_paths: Vec<PathBuf> = prepared_writes.iter().map(|w| w.abs_path.clone()).collect();
    let _ = pool
        .sync_worker(
            workspace,
            lang_root,
            language,
            &edited_paths,
            opts.allow_workspace_bins,
        )
        .await;
    let mut mutated: Vec<String> = prepared_writes
        .iter()
        .map(|w| relative_display(workspace, &w.abs_path))
        .collect();
    mutated.sort();
    Ok(mutated)
}

pub fn format_rename_human(env: &ResponseEnvelope<RenameData>) -> String {
    let d = &env.data;
    let mode = if d.applied { "APPLIED" } else { "DRY-RUN" };
    let mut out = String::new();
    out.push_str(&format!(
        "rename `{}` -> `{}` [{} | {} | {}] ({} edits across {} files, plan={})\n",
        sanitize_inline(&d.old_name),
        sanitize_inline(&d.new_name),
        mode,
        sanitize_inline(env.backend.as_deref().unwrap_or("unknown")),
        env.confidence.as_str(),
        d.total_edits,
        d.total_files,
        &d.plan_hash[..d.plan_hash.len().min(12)]
    ));
    for f in &d.files {
        out.push_str(&format!(
            "  {} ({} edit(s)):\n",
            sanitize_inline(&f.file),
            f.edits
        ));
        for sample in &f.samples {
            out.push_str(&format!("    {}\n", sanitize_inline(sample)));
        }
    }
    for w in &env.warnings {
        out.push_str(&format!("  warning: {}\n", sanitize_inline(w)));
    }
    if !d.applied {
        out.push_str("  hint: pass `--apply` to write changes to disk.\n");
    }
    out
}
