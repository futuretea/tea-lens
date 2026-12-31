use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::Mutex;

use crate::commands::check_workspace::discover_local_dependents;
pub use crate::commands::check_workspace::{execute_workspace_check, format_check_human};
use crate::daemon::ledger::{DiagnosticsLedger, normalize_session_id, parse_lsp_diagnostics};
use crate::daemon::pool::WorkerPool;
use crate::daemon::sync::{collect_file_diagnostics, list_dirty_git_files};
use crate::error::AppError;
use crate::lsp::client::LspClient;
use crate::protocol::{
    CheckData, Confidence, DiagnosticItem, DiagnosticSeverity, Language, ResponseEnvelope,
};
use crate::workspace::{
    detect_file_language, read_source_bounded, relative_display, resolve_in_workspace,
    resolve_language_root, resolve_workspace_root, uri_from_path,
};

const MAX_DEPENDENT_FILES: usize = 20;
const DEFERRED_PULL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct CheckAccumulator {
    checked_files: Vec<String>,
    introduced: Vec<DiagnosticItem>,
    resolved: Vec<DiagnosticItem>,
    remaining: Vec<DiagnosticItem>,
    error_count: usize,
    warning_count: usize,
    any_deferred: bool,
    any_warming: bool,
    any_missing_backend: bool,
    backends_used: Vec<String>,
    langs_used: Vec<String>,
    warnings: Vec<String>,
}

pub struct CheckOptions {
    pub files: Vec<String>,
    pub delta: bool,
    pub workspace_mode: bool,
    pub dependents: bool,
    pub wait_ms: u64,
    pub max_items: usize,
    pub session_id: Option<String>,
    pub quiet_when_clean: bool,
    pub allow_workspace_bins: bool,
}

pub async fn execute_check(
    pool: &Arc<WorkerPool>,
    ledger: &Arc<Mutex<DiagnosticsLedger>>,
    workspace_raw: &Path,
    opts: CheckOptions,
) -> Result<ResponseEnvelope<CheckData>, AppError> {
    let workspace = resolve_workspace_root(workspace_raw)?;
    if opts.workspace_mode {
        return execute_workspace_check(&workspace, opts.wait_ms, opts.allow_workspace_bins).await;
    }

    let started = Instant::now();
    let session_id = normalize_session_id(opts.session_id.as_deref());
    let max_items = opts.max_items.clamp(1, 200);
    let wait_budget = Duration::from_millis(opts.wait_ms.clamp(100, 30_000));

    let mut target_files = resolve_target_files(&workspace, &opts.files).await?;
    if target_files.is_empty() {
        return Ok(empty_check_response(
            &workspace,
            opts.delta,
            &session_id,
            started,
        ));
    }
    if opts.dependents {
        for f in discover_local_dependents(&workspace, &target_files, MAX_DEPENDENT_FILES) {
            if !target_files.contains(&f) {
                target_files.push(f);
            }
        }
    }

    let groups = group_files_by_worker(&workspace, &target_files);
    let mut acc = CheckAccumulator::default();
    for ((lang_root, group_lang), file_entries) in groups {
        check_language_group(
            pool,
            ledger,
            &workspace,
            &lang_root,
            group_lang,
            file_entries,
            opts.delta,
            &session_id,
            wait_budget,
            opts.allow_workspace_bins,
            &mut acc,
        )
        .await?;
    }

    Ok(finalize_check_response(
        &workspace,
        opts.delta,
        opts.quiet_when_clean,
        &session_id,
        max_items,
        started,
        acc,
    ))
}

fn empty_check_response(
    workspace: &Path,
    delta: bool,
    session_id: &str,
    started: Instant,
) -> ResponseEnvelope<CheckData> {
    let mut env = ResponseEnvelope::new(
        "check",
        workspace.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        CheckData {
            mode: if delta { "delta".into() } else { "file".into() },
            session_id: Some(session_id.to_string()),
            checked_files: Vec::new(),
            deferred: false,
            clean: true,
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
        "No files specified and no modified source files found in git status; pass explicit file paths or `--workspace`."
            .into(),
    );
    env
}

fn group_files_by_worker(
    workspace: &Path,
    target_files: &[PathBuf],
) -> BTreeMap<(PathBuf, Language), Vec<(PathBuf, Language)>> {
    let mut groups: BTreeMap<(PathBuf, Language), Vec<(PathBuf, Language)>> = BTreeMap::new();
    for path in target_files {
        if let Some(lang) = detect_file_language(path) {
            let root = resolve_language_root(workspace, path, lang);
            groups
                .entry((root, lang.worker_group()))
                .or_default()
                .push((path.clone(), lang));
        }
    }
    groups
}

#[allow(clippy::too_many_arguments)]
async fn check_language_group(
    pool: &Arc<WorkerPool>,
    ledger: &Arc<Mutex<DiagnosticsLedger>>,
    workspace: &Path,
    lang_root: &Path,
    group_lang: Language,
    file_entries: Vec<(PathBuf, Language)>,
    delta: bool,
    session_id: &str,
    wait_budget: Duration,
    allow_workspace_bins: bool,
    acc: &mut CheckAccumulator,
) -> Result<(), AppError> {
    acc.langs_used.push(group_lang.as_str().to_string());
    let group_paths: Vec<PathBuf> = file_entries.iter().map(|(p, _)| p.clone()).collect();
    let Some((worker, changed_paths)) = pool
        .sync_worker(
            workspace,
            lang_root,
            group_lang,
            &group_paths,
            allow_workspace_bins,
        )
        .await?
    else {
        acc.any_missing_backend = true;
        acc.warnings.push(format!(
            "No LSP backend installed for {}; cannot run semantic check for {} file(s).",
            group_lang.as_str(),
            group_paths.len()
        ));
        return Ok(());
    };

    let (client, backend_name, sync_meta): (_, String, HashMap<PathBuf, (Option<i32>, u64)>) = {
        let guard = worker.lock().await;
        let meta = group_paths
            .iter()
            .map(|p| {
                (
                    p.clone(),
                    (guard.sync.current_version(p), guard.sync.synced_diag_seq(p)),
                )
            })
            .collect();
        (Arc::clone(&guard.client), guard.backend_name.clone(), meta)
    };
    if !acc.backends_used.contains(&backend_name) {
        acc.backends_used.push(backend_name);
    }

    let grace = (wait_budget / 3).min(Duration::from_millis(500));
    client.wait_for_indexing_grace(grace).await;
    if client.is_indexing().await {
        acc.any_warming = true;
    }

    let per_file_wait =
        (wait_budget / file_entries.len().max(1) as u32).max(Duration::from_millis(150));
    for (abs_path, file_lang) in file_entries {
        let (expected_ver, file_synced_seq) =
            sync_meta.get(&abs_path).copied().unwrap_or((None, 0));
        check_single_file(
            &client,
            ledger,
            workspace,
            &abs_path,
            file_lang,
            expected_ver,
            file_synced_seq,
            changed_paths.contains(&abs_path),
            delta,
            session_id,
            per_file_wait,
            acc,
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn check_single_file(
    client: &Arc<LspClient>,
    ledger: &Arc<Mutex<DiagnosticsLedger>>,
    workspace: &Path,
    abs_path: &Path,
    file_lang: Language,
    expected_ver: Option<i32>,
    file_synced_seq: u64,
    file_changed: bool,
    delta: bool,
    session_id: &str,
    per_file_wait: Duration,
    acc: &mut CheckAccumulator,
) -> Result<(), AppError> {
    let rel = relative_display(workspace, abs_path);
    acc.checked_files.push(rel.clone());

    let content = match read_source_bounded(abs_path) {
        Ok(c) => c,
        Err(e) => {
            acc.warnings.push(format!("Skipped `{rel}`: {e}"));
            return Ok(());
        }
    };
    let (raw_items, deferred) = collect_file_diagnostics(
        client,
        abs_path,
        expected_ver,
        file_synced_seq,
        file_changed,
        per_file_wait,
    )
    .await?;

    let parsed = parse_lsp_diagnostics(workspace, abs_path, file_lang, &content, &raw_items);
    count_severities(&parsed, &mut acc.error_count, &mut acc.warning_count);

    if deferred {
        acc.any_deferred = true;
        acc.remaining.extend(parsed);
        spawn_deferred_pull_refresh(client, abs_path);
        return Ok(());
    }

    let (intro, res) = {
        let mut led = ledger.lock().await;
        led.update_and_diff(session_id, workspace, abs_path, parsed.clone())
    };
    if delta {
        acc.remaining.extend(subtract_introduced(&parsed, &intro));
    } else {
        acc.remaining.extend(parsed);
    }
    acc.introduced.extend(intro);
    acc.resolved.extend(res);
    Ok(())
}

fn spawn_deferred_pull_refresh(client: &Arc<LspClient>, abs_path: &Path) {
    if !client.capabilities.supports_pull_diagnostics {
        return;
    }
    let Ok(uri) = uri_from_path(abs_path) else {
        return;
    };
    let bg_client = Arc::clone(client);
    tokio::spawn(async move {
        if let Ok(resp) = bg_client
            .request(
                "textDocument/diagnostic",
                json!({ "textDocument": { "uri": uri } }),
                DEFERRED_PULL_TIMEOUT,
            )
            .await
            && let Some(items) = resp.get("items").and_then(|v| v.as_array())
        {
            bg_client
                .cache_published_diagnostics(&uri, items.clone())
                .await;
        }
    });
}

fn resolve_check_confidence(acc: &CheckAccumulator) -> Confidence {
    if acc.any_missing_backend && acc.backends_used.is_empty() {
        Confidence::Textual
    } else if acc.any_deferred || acc.any_warming {
        Confidence::Warming
    } else if acc.any_missing_backend {
        Confidence::Partial
    } else {
        Confidence::Exact
    }
}

fn finalize_check_response(
    workspace: &Path,
    delta: bool,
    quiet_when_clean: bool,
    session_id: &str,
    max_items: usize,
    started: Instant,
    mut acc: CheckAccumulator,
) -> ResponseEnvelope<CheckData> {
    sort_diagnostics(&mut acc.introduced);
    sort_diagnostics(&mut acc.resolved);
    sort_diagnostics(&mut acc.remaining);
    let remaining_total = acc.remaining.len();
    let clean = !acc.any_deferred
        && !acc.any_warming
        && !acc.any_missing_backend
        && if delta {
            acc.introduced.is_empty()
        } else {
            acc.error_count == 0
        };
    if delta && quiet_when_clean && clean {
        acc.remaining.clear();
    } else {
        acc.remaining.truncate(max_items);
    }
    acc.introduced.truncate(max_items);
    acc.resolved.truncate(max_items);

    if acc.any_deferred {
        acc.warnings.push(
            "Diagnostic convergence exceeded --wait-ms; background sync continues — re-run `tea-lens check --delta` shortly."
                .into(),
        );
    }

    let confidence = resolve_check_confidence(&acc);
    let mut env = ResponseEnvelope::new(
        "check",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        CheckData {
            mode: if delta { "delta".into() } else { "file".into() },
            session_id: Some(session_id.to_string()),
            checked_files: acc.checked_files,
            deferred: acc.any_deferred,
            clean,
            error_count: acc.error_count,
            warning_count: acc.warning_count,
            introduced: acc.introduced,
            resolved: acc.resolved,
            remaining: acc.remaining,
            remaining_total,
            compiler_sections: Vec::new(),
        },
    );
    if acc.langs_used.len() == 1 {
        env.language = Some(acc.langs_used.remove(0));
    }
    if !acc.backends_used.is_empty() {
        env.backend = Some(acc.backends_used.join(","));
    }
    env.warnings = acc.warnings;
    env
}

async fn resolve_target_files(
    workspace: &Path,
    raw_files: &[String],
) -> Result<Vec<PathBuf>, AppError> {
    if !raw_files.is_empty() {
        let mut out = Vec::new();
        for raw in raw_files {
            let abs = resolve_in_workspace(workspace, Path::new(raw), false)?;
            if abs.is_file() && detect_file_language(&abs).is_some() && !out.contains(&abs) {
                out.push(abs);
            }
        }
        if out.is_empty() {
            return Err(AppError::usage(
                "None of the specified paths are supported source files (.go, .ts/.tsx/.js/.jsx, .rs, .py/.pyi, .java, .kt/.kts, .scala/.sc, .swift, .php/.phtml, .rb/.rake, .cs, .c/.h/.cpp/.hpp, .lua).",
                None,
            ));
        }
        return Ok(out);
    }
    Ok(list_dirty_git_files(workspace, None)
        .await
        .unwrap_or_default())
}

fn subtract_introduced(
    current: &[DiagnosticItem],
    introduced: &[DiagnosticItem],
) -> Vec<DiagnosticItem> {
    let mut intro_counts: HashMap<&str, usize> = HashMap::new();
    for item in introduced {
        *intro_counts.entry(item.fingerprint.as_str()).or_insert(0) += 1;
    }
    let mut persisting = Vec::new();
    for item in current {
        if let Some(c) = intro_counts.get_mut(item.fingerprint.as_str())
            && *c > 0
        {
            *c -= 1;
            continue;
        }
        persisting.push(item.clone());
    }
    persisting
}

fn count_severities(items: &[DiagnosticItem], errors: &mut usize, warnings: &mut usize) {
    for item in items {
        match item.severity {
            DiagnosticSeverity::Error => *errors += 1,
            DiagnosticSeverity::Warning => *warnings += 1,
            _ => {}
        }
    }
}

fn sort_diagnostics(items: &mut [DiagnosticItem]) {
    items.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.col.cmp(&b.col))
    });
}
