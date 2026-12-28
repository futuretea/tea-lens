use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tree_sitter::Tree;

use crate::commands::lsp_locations::{
    extract_locations, filter_self_locations, is_benign_implementation_error,
};
use crate::completeness::{
    check_completeness, format_completeness_warning_with_scope, scan_textual_occurrences,
};
use crate::daemon::pool::WorkerPool;
use crate::error::{AppError, sanitize_inline};
use crate::protocol::{
    Confidence, ImpactData, ImpactGroup, Language, LocationHit, ResponseEnvelope,
};
use crate::syntax::{
    ReferenceKind, classify_reference_in_tree, fallback_kind, parse_for_classification,
    resolve_symbol_target,
};
use crate::workspace::{
    detect_file_language, read_source_bounded, resolve_in_workspace, resolve_language_root,
    resolve_workspace_root, uri_from_path,
};

pub async fn execute_impact(
    pool: &Arc<WorkerPool>,
    workspace_raw: &Path,
    target: &str,
    limit: usize,
    timeout_ms: u64,
    allow_workspace_bins: bool,
) -> Result<ResponseEnvelope<ImpactData>, AppError> {
    let started = Instant::now();
    let workspace = resolve_workspace_root(workspace_raw)?;
    let resolved = resolve_symbol_target(&workspace, target)?;
    let lang_root = resolve_language_root(&workspace, &resolved.abs_path, resolved.language);
    let timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000));
    let cap = limit.clamp(1, 200);
    let resolved_hit = LocationHit {
        file: resolved.rel_path.clone(),
        line: resolved.line1,
        col: resolved.col_utf16 + 1,
        container: resolved.container.clone(),
        preview: resolved.preview.clone(),
    };

    let worker_opt = pool
        .sync_worker(
            &workspace,
            &lang_root,
            resolved.language,
            std::slice::from_ref(&resolved.abs_path),
            allow_workspace_bins,
        )
        .await?;
    let Some((worker, _)) = worker_opt else {
        return Ok(build_textual_impact(
            &workspace,
            resolved.language,
            &resolved.symbol,
            resolved_hit,
            cap,
            Confidence::Textual,
            None,
            vec![format!(
                "No LSP backend installed for {}; showing whole-word textual hits (unverified by type checker).",
                resolved.language.as_str()
            )],
            started,
        ));
    };

    run_lsp_impact(
        &workspace,
        &lang_root,
        worker,
        resolved,
        resolved_hit,
        timeout,
        cap,
        started,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_lsp_impact(
    workspace: &Path,
    lang_root: &Path,
    worker: Arc<tokio::sync::Mutex<crate::daemon::pool::ManagedWorker>>,
    resolved: crate::syntax::ResolvedSymbolTarget,
    resolved_hit: LocationHit,
    timeout: Duration,
    cap: usize,
    started: Instant,
) -> Result<ResponseEnvelope<ImpactData>, AppError> {
    let (client, backend_name) = {
        let g = worker.lock().await;
        (Arc::clone(&g.client), g.backend_name.clone())
    };
    client
        .wait_for_indexing_grace(Duration::from_millis(800))
        .await;
    let indexing = client.is_indexing().await;

    let (refs_res, impl_res) = query_lsp_impact(&client, &resolved, timeout).await?;
    let indexing = indexing || client.is_indexing().await;
    let mut warnings = Vec::new();
    let ref_hits = match refs_res {
        Ok(val) => extract_locations(workspace, &val),
        Err(e) => {
            warnings.push(format!(
                "LSP references failed ({e}); falling back to textual scan."
            ));
            let conf = if indexing {
                Confidence::Warming
            } else {
                Confidence::Textual
            };
            return Ok(build_textual_impact(
                workspace,
                resolved.language,
                &resolved.symbol,
                resolved_hit,
                cap,
                conf,
                Some(backend_name),
                warnings,
                started,
            ));
        }
    };

    let (impl_hits, impl_failed) = match impl_res {
        Ok(val) => (
            filter_self_locations(extract_locations(workspace, &val), &resolved_hit, None),
            false,
        ),
        Err(e) if is_benign_implementation_error(&e) => (Vec::new(), false),
        Err(e) => {
            warnings.push(format!("LSP implementation lookup failed: {e}"));
            (Vec::new(), true)
        }
    };

    Ok(assemble_lsp_impact(
        workspace,
        lang_root,
        resolved,
        resolved_hit,
        backend_name,
        indexing,
        impl_failed,
        ref_hits,
        impl_hits,
        warnings,
        cap,
        started,
    ))
}

async fn query_lsp_impact(
    client: &crate::lsp::client::LspClient,
    resolved: &crate::syntax::ResolvedSymbolTarget,
    timeout: Duration,
) -> Result<(Result<Value, AppError>, Result<Value, AppError>), AppError> {
    let uri = uri_from_path(&resolved.abs_path)?;
    let pos_params = json!({
        "textDocument": { "uri": uri },
        "position": { "line": resolved.line1 - 1, "character": resolved.col_utf16 }
    });
    let ref_params = json!({
        "textDocument": { "uri": uri },
        "position": { "line": resolved.line1 - 1, "character": resolved.col_utf16 },
        "context": { "includeDeclaration": true }
    });
    let refs_fut = client.request("textDocument/references", ref_params, timeout);
    let impl_fut = async {
        if client.capabilities.supports_implementation {
            client
                .request("textDocument/implementation", pos_params, timeout)
                .await
        } else {
            Ok(Value::Null)
        }
    };
    Ok(tokio::join!(refs_fut, impl_fut))
}

#[allow(clippy::too_many_arguments)]
fn assemble_lsp_impact(
    workspace: &Path,
    lang_root: &Path,
    resolved: crate::syntax::ResolvedSymbolTarget,
    resolved_hit: LocationHit,
    backend_name: String,
    indexing: bool,
    impl_failed: bool,
    ref_hits: Vec<LocationHit>,
    impl_hits: Vec<LocationHit>,
    mut warnings: Vec<String>,
    cap: usize,
    started: Instant,
) -> ResponseEnvelope<ImpactData> {
    let all_covered = dedup_covered_hits(&resolved_hit, &ref_hits, &impl_hits);
    let comp_outcome =
        check_completeness(workspace, resolved.language, &resolved.symbol, &all_covered);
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

    let grouped = partition_references(workspace, &resolved_hit, &impl_hits, ref_hits);
    let total_hits = impl_hits.len()
        + grouped.callers.len()
        + grouped.tests.len()
        + grouped.imports.len()
        + grouped.references.len();
    let confidence = if indexing {
        warnings.push("LSP server is still indexing; impact list may be incomplete.".into());
        Confidence::Warming
    } else if impl_failed || comp_outcome.report.is_some() || comp_outcome.scan_truncated {
        Confidence::Partial
    } else {
        Confidence::Exact
    };

    let mut env = ResponseEnvelope::new(
        "impact",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        ImpactData {
            symbol: resolved.symbol,
            resolved_at: resolved_hit,
            total_hits,
            implementations: build_group(impl_hits, cap),
            callers: build_group(grouped.callers, cap),
            tests: build_group(grouped.tests, cap),
            imports: build_group(grouped.imports, cap),
            references: build_group(grouped.references, cap),
            completeness: comp_outcome.report,
        },
    );
    env.language = Some(resolved.language.as_str().into());
    env.backend = Some(backend_name);
    env.warnings = warnings;
    env
}

fn dedup_covered_hits(
    resolved_hit: &LocationHit,
    ref_hits: &[LocationHit],
    impl_hits: &[LocationHit],
) -> Vec<LocationHit> {
    let mut out = Vec::with_capacity(ref_hits.len() + impl_hits.len() + 1);
    let mut keys: HashSet<(String, u32, u32)> = HashSet::new();
    for hit in std::iter::once(resolved_hit)
        .chain(ref_hits.iter())
        .chain(impl_hits.iter())
    {
        if keys.insert((hit.file.clone(), hit.line, hit.col)) {
            out.push(hit.clone());
        }
    }
    out
}

#[derive(Default)]
struct PartitionedReferences {
    callers: Vec<LocationHit>,
    tests: Vec<LocationHit>,
    imports: Vec<LocationHit>,
    references: Vec<LocationHit>,
}

struct CachedAst {
    lang: Language,
    content: String,
    tree: Tree,
}

fn classify_hit_cached(
    workspace: &Path,
    cache: &mut HashMap<String, Option<CachedAst>>,
    hit: &LocationHit,
) -> ReferenceKind {
    let entry = cache.entry(hit.file.clone()).or_insert_with(|| {
        let abs = resolve_in_workspace(workspace, Path::new(&hit.file), false).ok()?;
        let lang = detect_file_language(&abs)?;
        let content = read_source_bounded(&abs).ok()?;
        let tree = parse_for_classification(lang, &abs, &content)?;
        Some(CachedAst {
            lang,
            content,
            tree,
        })
    });
    match entry {
        Some(ast) => classify_reference_in_tree(
            ast.lang,
            &hit.file,
            &ast.content,
            &ast.tree,
            hit.line,
            hit.col,
        ),
        None => fallback_kind(&hit.file),
    }
}

fn partition_references(
    workspace: &Path,
    resolved_hit: &LocationHit,
    impl_hits: &[LocationHit],
    ref_hits: Vec<LocationHit>,
) -> PartitionedReferences {
    let impl_set: HashSet<(String, u32)> =
        impl_hits.iter().map(|h| (h.file.clone(), h.line)).collect();
    let mut cache: HashMap<String, Option<CachedAst>> = HashMap::new();
    let mut out = PartitionedReferences::default();
    for hit in ref_hits {
        if (hit.file == resolved_hit.file && hit.line == resolved_hit.line)
            || impl_set.contains(&(hit.file.clone(), hit.line))
        {
            continue;
        }
        match classify_hit_cached(workspace, &mut cache, &hit) {
            ReferenceKind::Import => out.imports.push(hit),
            ReferenceKind::Test => out.tests.push(hit),
            ReferenceKind::Caller => out.callers.push(hit),
            ReferenceKind::Reference => out.references.push(hit),
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_textual_impact(
    workspace: &Path,
    lang: crate::protocol::Language,
    symbol: &str,
    resolved_hit: LocationHit,
    cap: usize,
    confidence: Confidence,
    backend: Option<String>,
    warnings: Vec<String>,
    started: Instant,
) -> ResponseEnvelope<ImpactData> {
    let (hits, _) = scan_textual_occurrences(workspace, lang, symbol);
    let locs: Vec<LocationHit> = hits
        .into_iter()
        .map(|h| LocationHit {
            file: h.rel_path,
            line: h.line1,
            col: h.col1,
            container: None,
            preview: h.preview,
        })
        .collect();
    let grouped = partition_references(workspace, &resolved_hit, &[], locs);
    let total_hits = grouped.callers.len()
        + grouped.tests.len()
        + grouped.imports.len()
        + grouped.references.len();
    let mut env = ResponseEnvelope::new(
        "impact",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        ImpactData {
            symbol: symbol.to_string(),
            resolved_at: resolved_hit,
            total_hits,
            implementations: build_group(Vec::new(), cap),
            callers: build_group(grouped.callers, cap),
            tests: build_group(grouped.tests, cap),
            imports: build_group(grouped.imports, cap),
            references: build_group(grouped.references, cap),
            completeness: None,
        },
    );
    env.language = Some(lang.as_str().into());
    env.backend = backend.or_else(|| Some("textual".into()));
    env.warnings = warnings;
    env
}

fn build_group(mut items: Vec<LocationHit>, cap: usize) -> ImpactGroup {
    items.sort_by(|a, b| a.file.cmp(&b.file).then_with(|| a.line.cmp(&b.line)));
    let total = items.len();
    let truncated = total > cap;
    items.truncate(cap);
    ImpactGroup {
        total,
        truncated,
        items,
    }
}

pub fn format_impact_human(env: &ResponseEnvelope<ImpactData>) -> String {
    let d = &env.data;
    let mut out = String::new();
    out.push_str(&format!(
        "impact `{}` ({} total hits) [{} | {}]\n",
        d.symbol,
        d.total_hits,
        env.backend.as_deref().unwrap_or("unknown"),
        env.confidence.as_str()
    ));
    append_group(&mut out, "implementations", &d.implementations);
    append_group(&mut out, "callers", &d.callers);
    append_group(&mut out, "tests", &d.tests);
    append_group(&mut out, "imports", &d.imports);
    append_group(&mut out, "references", &d.references);
    for w in &env.warnings {
        out.push_str(&format!("  warning: {}\n", sanitize_inline(w)));
    }
    out
}

fn append_group(out: &mut String, label: &str, group: &ImpactGroup) {
    if group.total == 0 {
        return;
    }
    out.push_str(&format!(
        "  {label} ({}{}):\n",
        group.total,
        if group.truncated { ", truncated" } else { "" }
    ));
    for hit in &group.items {
        let ctx = hit
            .container
            .as_deref()
            .map(|c| format!(" ({c})"))
            .unwrap_or_default();
        out.push_str(&format!(
            "    {}:{}{} — {}\n",
            hit.file, hit.line, ctx, hit.preview
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_benign_implementation_errors_and_filters_self_locations() {
        let gopls_fn = AppError::daemon(
            "lsp_error",
            "LSP `gopls` failed `textDocument/implementation` (code 0): InsertMemoryTx is a function, not a method",
            false,
            None,
        );
        assert!(is_benign_implementation_error(&gopls_fn));

        let rpc_not_found = AppError::daemon(
            "lsp_error",
            "LSP `custom` failed `textDocument/implementation` (code -32601): unknown",
            false,
            None,
        );
        assert!(is_benign_implementation_error(&rpc_not_found));

        let broken_toolchain =
            AppError::daemon("lsp_error", "unsupported Go version 1.15", false, None);
        assert!(!is_benign_implementation_error(&broken_toolchain));

        let timeout = AppError::daemon("lsp_timeout", "timed out", true, None);
        assert!(!is_benign_implementation_error(&timeout));

        let self_hit = LocationHit {
            file: "src/format.ts".into(),
            line: 203,
            col: 17,
            container: None,
            preview: String::new(),
        };
        let other_hit = LocationHit {
            file: "src/impl.ts".into(),
            line: 10,
            col: 5,
            container: None,
            preview: String::new(),
        };
        let filtered =
            filter_self_locations(vec![self_hit.clone(), other_hit.clone()], &self_hit, None);
        assert_eq!(filtered, vec![other_hit]);
    }

    #[test]
    fn classify_hit_cached_confines_paths_inside_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("ext.rs");
        std::fs::write(&outside_file, "fn main() { foo(); }\n").unwrap();

        let mut cache = HashMap::new();
        let external_hit = LocationHit {
            file: outside_file.display().to_string(),
            line: 1,
            col: 13,
            container: None,
            preview: "fn main() { foo(); }".into(),
        };
        assert_eq!(
            classify_hit_cached(ws.path(), &mut cache, &external_hit),
            ReferenceKind::Reference,
            "out-of-workspace files must never be read/parsed; must degrade via fallback_kind"
        );
    }
}
