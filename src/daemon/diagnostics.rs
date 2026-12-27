use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::process::Command as TokioCommand;
use tokio::sync::watch;

use crate::error::AppError;
use crate::lsp::client::{LspClient, PublishedDiagnostics};
use crate::protocol::Language;
use crate::workspace::{
    canonicalize_existing_path, detect_file_language, resolve_in_workspace, uri_from_path,
};

const PUSH_DEBOUNCE_MS: u64 = 150;

fn is_fresh_publish(
    pub_diag: &PublishedDiagnostics,
    expected_version: Option<i32>,
    synced_diag_seq: u64,
) -> bool {
    match (expected_version, pub_diag.version) {
        (Some(exp), Some(actual)) => actual >= exp as i64,
        _ => pub_diag.seq > synced_diag_seq,
    }
}

/// Collect diagnostics for a synchronized file using Pull (`textDocument/diagnostic`) if
/// advertised by the server, or Push (`publishDiagnostics`) with quiet-window convergence.
pub async fn collect_file_diagnostics(
    client: &LspClient,
    abs_path: &Path,
    expected_version: Option<i32>,
    file_synced_seq: u64,
    file_changed: bool,
    wait_budget: Duration,
) -> Result<(Vec<Value>, bool), AppError> {
    let uri = uri_from_path(abs_path)?;
    if client.capabilities.supports_pull_diagnostics
        && let Some(res) = collect_pull_diagnostics(client, &uri, wait_budget).await
    {
        return Ok(res);
    }
    Ok(collect_push_diagnostics(
        client,
        &uri,
        expected_version,
        file_synced_seq,
        file_changed,
        wait_budget,
    )
    .await)
}

async fn collect_pull_diagnostics(
    client: &LspClient,
    uri: &str,
    wait_budget: Duration,
) -> Option<(Vec<Value>, bool)> {
    match client
        .request(
            "textDocument/diagnostic",
            json!({ "textDocument": { "uri": uri } }),
            wait_budget,
        )
        .await
    {
        Ok(resp) => {
            if let Some(items) = resp.get("items").and_then(Value::as_array) {
                return Some((items.clone(), false));
            }
            if resp.get("kind").and_then(Value::as_str) == Some("unchanged")
                && let Some(cached) = client.published_diagnostics(uri).await
            {
                return Some((cached.items, false));
            }
            Some((Vec::new(), false))
        }
        Err(err) if err.category == "lsp_timeout" => {
            let fallback = client
                .published_diagnostics(uri)
                .await
                .map(|p| p.items)
                .unwrap_or_default();
            Some((fallback, true))
        }
        Err(_) => None,
    }
}

async fn collect_push_diagnostics(
    client: &LspClient,
    uri: &str,
    expected_version: Option<i32>,
    file_synced_seq: u64,
    file_changed: bool,
    wait_budget: Duration,
) -> (Vec<Value>, bool) {
    let deadline = tokio::time::Instant::now() + wait_budget;
    let mut diag_rx = client.subscribe_diag_seq();

    if !file_changed
        && let Some(existing) = client.published_diagnostics(uri).await
        && is_fresh_publish(&existing, expected_version, file_synced_seq)
    {
        return (existing.items, false);
    }

    loop {
        let _ = *diag_rx.borrow_and_update();
        if let Some(pub_diag) = client.published_diagnostics(uri).await
            && is_fresh_publish(&pub_diag, expected_version, file_synced_seq)
        {
            await_push_debounce(client, uri, pub_diag.seq, deadline, &mut diag_rx).await;
            let final_items = client
                .published_diagnostics(uri)
                .await
                .map(|p| p.items)
                .unwrap_or_default();
            return (final_items, false);
        }

        let now = tokio::time::Instant::now();
        if now >= deadline || !client.is_alive() {
            break;
        }
        if tokio::time::timeout(deadline - now, diag_rx.changed())
            .await
            .is_err()
        {
            break;
        }
    }

    let fallback = client
        .published_diagnostics(uri)
        .await
        .map(|p| p.items)
        .unwrap_or_default();
    (fallback, true)
}

async fn await_push_debounce(
    client: &LspClient,
    uri: &str,
    last_seq: u64,
    deadline: tokio::time::Instant,
    diag_rx: &mut watch::Receiver<u64>,
) {
    let debounce_end =
        (tokio::time::Instant::now() + Duration::from_millis(PUSH_DEBOUNCE_MS)).min(deadline);
    loop {
        let now = tokio::time::Instant::now();
        if now >= debounce_end {
            break;
        }
        if tokio::time::timeout(debounce_end - now, diag_rx.changed())
            .await
            .is_err()
        {
            break;
        }
        if let Some(newer) = client.published_diagnostics(uri).await
            && newer.seq > last_seq
        {
            break;
        }
    }
}

/// Async `.git`-aware dirty file discovery supporting monorepo sub-roots and NUL-delimited
/// (`-z`) non-ASCII / space-containing filenames without stalling the Tokio executor.
pub async fn list_dirty_git_files(
    root: &Path,
    filter_lang: Option<Language>,
) -> Option<Vec<PathBuf>> {
    let top_out = TokioCommand::new("git")
        .args(["--no-optional-locks", "rev-parse", "--show-toplevel"])
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !top_out.status.success() {
        return None;
    }
    let git_top_str = String::from_utf8_lossy(&top_out.stdout).trim().to_string();
    let git_top = canonicalize_existing_path(&PathBuf::from(git_top_str))?;
    let canon_root = canonicalize_existing_path(root)?;

    let status_out = TokioCommand::new("git")
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
        ])
        .current_dir(&git_top)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !status_out.status.success() {
        return None;
    }

    Some(parse_porcelain_z_paths(
        &status_out.stdout,
        &git_top,
        &canon_root,
        filter_lang,
    ))
}

fn parse_porcelain_z_paths(
    stdout: &[u8],
    git_top: &Path,
    canon_root: &Path,
    filter_lang: Option<Language>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut records = stdout.split(|&b| b == 0);
    while let Some(rec) = records.next() {
        if rec.len() < 4 {
            continue;
        }
        if matches!(rec[0], b'R' | b'C') || matches!(rec[1], b'R' | b'C') {
            let _ = records.next();
        }
        let rel_path = String::from_utf8_lossy(&rec[3..]);
        let candidate = git_top.join(rel_path.as_ref());
        let Ok(canon) = resolve_in_workspace(canon_root, &candidate, false) else {
            continue;
        };
        if !canon.is_file() {
            continue;
        }
        let Some(file_lang) = detect_file_language(&canon) else {
            continue;
        };
        if filter_lang.is_some_and(|w| file_lang.worker_group() != w.worker_group()) {
            continue;
        }
        if !out.contains(&canon) {
            out.push(canon);
        }
    }
    out
}
