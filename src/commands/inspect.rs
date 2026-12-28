use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::daemon::pool::WorkerPool;
use crate::error::{AppError, sanitize_inline, sanitize_line_preserve_indent};
use crate::protocol::{Confidence, InspectData, LocationHit, ResponseEnvelope};
use crate::syntax::{analyze_file, enclosing_symbol_at_line, resolve_symbol_target};
use crate::workspace::{
    line_text_1based, path_from_uri, read_source_bounded, relative_display, resolve_language_root,
    resolve_workspace_root, uri_from_path,
};

const MAX_SNIPPET_LINES: usize = 30;
const MAX_IMPLEMENTATIONS_SHOWN: usize = 10;

pub async fn execute_inspect(
    pool: &Arc<WorkerPool>,
    workspace_raw: &Path,
    target: &str,
    context_lines: usize,
    timeout_ms: u64,
    allow_workspace_bins: bool,
) -> Result<ResponseEnvelope<InspectData>, AppError> {
    let started = Instant::now();
    let workspace = resolve_workspace_root(workspace_raw)?;
    let resolved = resolve_symbol_target(&workspace, target)?;
    let lang_root = resolve_language_root(&workspace, &resolved.abs_path, resolved.language);
    let timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000));

    let resolved_hit = LocationHit {
        file: resolved.rel_path.clone(),
        line: resolved.line1,
        col: resolved.col_utf16 + 1,
        container: resolved.container.clone(),
        preview: resolved.preview.clone(),
    };

    // Attempt L3 semantic lookup via daemon worker; cleanly degrade to L1 when no LSP binary is installed.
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
        return Ok(build_l1_fallback_inspect(
            &workspace,
            &resolved.abs_path,
            resolved.language,
            &resolved.symbol,
            resolved_hit,
            context_lines,
            Confidence::Textual,
            None,
            vec![format!(
                "No LSP backend installed for {}; showing L1 tree-sitter declaration only.",
                resolved.language.as_str()
            )],
            started,
        ));
    };

    run_lsp_inspect(
        &workspace,
        worker,
        resolved,
        resolved_hit,
        context_lines,
        timeout,
        started,
    )
    .await
}

async fn run_lsp_inspect(
    workspace: &Path,
    worker: Arc<tokio::sync::Mutex<crate::daemon::pool::ManagedWorker>>,
    resolved: crate::syntax::ResolvedSymbolTarget,
    resolved_hit: LocationHit,
    context_lines: usize,
    timeout: Duration,
    started: Instant,
) -> Result<ResponseEnvelope<InspectData>, AppError> {
    let (client, backend_name) = {
        let g = worker.lock().await;
        (Arc::clone(&g.client), g.backend_name.clone())
    };
    client
        .wait_for_indexing_grace(Duration::from_millis(800))
        .await;
    let indexing = client.is_indexing().await;

    let bundle = query_lsp_inspect(&client, workspace, &resolved, &resolved_hit, timeout).await?;
    let (snip_path, snip_line) = resolve_snippet_target(workspace, &resolved, &bundle.definition);
    let snippet = extract_bounded_snippet(&snip_path, snip_line, context_lines);

    let mut warnings = bundle.warnings;
    let confidence = if indexing {
        warnings.push("LSP server is still indexing workspace; results may be partial.".into());
        Confidence::Warming
    } else if bundle.any_failed || (bundle.definition.is_none() && bundle.signature.is_none()) {
        Confidence::Partial
    } else {
        Confidence::Exact
    };

    let mut env = ResponseEnvelope::new(
        "inspect",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        InspectData {
            symbol: resolved.symbol,
            resolved_at: resolved_hit,
            definition: bundle.definition,
            signature: bundle.signature,
            doc: bundle.doc,
            snippet,
            implementations: bundle.implementations,
            total_implementations: bundle.total_implementations,
            reference_count: bundle.reference_count,
        },
    );
    env.language = Some(resolved.language.as_str().into());
    env.backend = Some(backend_name);
    env.warnings = warnings;
    Ok(env)
}

fn resolve_snippet_target(
    workspace: &Path,
    resolved: &crate::syntax::ResolvedSymbolTarget,
    definition: &Option<LocationHit>,
) -> (PathBuf, u32) {
    let Some(def) = definition else {
        return (resolved.abs_path.clone(), resolved.line1);
    };
    let p = Path::new(&def.file);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        workspace.join(p)
    };
    (abs, def.line)
}

struct LspInspectBundle {
    definition: Option<LocationHit>,
    signature: Option<String>,
    doc: Option<String>,
    implementations: Vec<LocationHit>,
    total_implementations: usize,
    reference_count: Option<usize>,
    any_failed: bool,
    warnings: Vec<String>,
}

pub(crate) fn is_benign_implementation_error(err: &AppError) -> bool {
    if err.category != "lsp_error" {
        return false;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("not a method")
        || lower.contains("not an interface")
        || lower.contains("not a type")
        || lower.contains("does not implement")
        || lower.contains("cannot implement")
        || lower.contains("no implementations")
        || lower.contains("method not found")
        || lower.contains("(code -32601)")
        || lower.contains("not supported")
        || lower.contains("unsupported method")
        || lower.contains("unsupported request")
}

pub(crate) fn filter_self_locations(
    hits: Vec<LocationHit>,
    self_a: &LocationHit,
    self_b: Option<&LocationHit>,
) -> Vec<LocationHit> {
    hits.into_iter()
        .filter(|h| {
            let matches_a = h.file == self_a.file && h.line == self_a.line;
            let matches_b = self_b.is_some_and(|b| h.file == b.file && h.line == b.line);
            !matches_a && !matches_b
        })
        .collect()
}

async fn query_lsp_inspect(
    client: &crate::lsp::client::LspClient,
    workspace: &Path,
    resolved: &crate::syntax::ResolvedSymbolTarget,
    resolved_hit: &LocationHit,
    timeout: Duration,
) -> Result<LspInspectBundle, AppError> {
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

    let def_fut = client.request("textDocument/definition", pos_params.clone(), timeout);
    let hover_fut = client.request("textDocument/hover", pos_params.clone(), timeout);
    let impl_fut = async {
        if client.capabilities.supports_implementation {
            client
                .request("textDocument/implementation", pos_params.clone(), timeout)
                .await
        } else {
            Ok(Value::Null)
        }
    };
    let refs_fut = client.request("textDocument/references", ref_params, timeout);
    let (def_res, hover_res, impl_res, refs_res) =
        tokio::join!(def_fut, hover_fut, impl_fut, refs_fut);

    Ok(unpack_lsp_inspect(
        workspace,
        resolved_hit,
        def_res,
        hover_res,
        impl_res,
        refs_res,
    ))
}

fn unpack_lsp_inspect(
    workspace: &Path,
    resolved_hit: &LocationHit,
    def_res: Result<Value, AppError>,
    hover_res: Result<Value, AppError>,
    impl_res: Result<Value, AppError>,
    refs_res: Result<Value, AppError>,
) -> LspInspectBundle {
    let mut warnings = Vec::new();
    let mut any_failed = false;
    let definition = match def_res {
        Ok(val) => extract_locations(workspace, &val).into_iter().next(),
        Err(e) => {
            any_failed = true;
            warnings.push(format!("definition lookup failed: {e}"));
            None
        }
    };
    let (signature, doc) = match hover_res {
        Ok(val) => parse_hover_value(&val),
        Err(e) => {
            any_failed = true;
            warnings.push(format!("hover lookup failed: {e}"));
            (None, None)
        }
    };
    let all_impls = match impl_res {
        Ok(val) => filter_self_locations(
            extract_locations(workspace, &val),
            resolved_hit,
            definition.as_ref(),
        ),
        Err(e) if is_benign_implementation_error(&e) => Vec::new(),
        Err(e) => {
            any_failed = true;
            warnings.push(format!("implementation lookup failed: {e}"));
            Vec::new()
        }
    };
    let total_implementations = all_impls.len();
    let implementations = all_impls
        .into_iter()
        .take(MAX_IMPLEMENTATIONS_SHOWN)
        .collect();
    let reference_count = match refs_res {
        Ok(val) => {
            let decl = definition.as_ref().unwrap_or(resolved_hit);
            Some(count_filtered_references(workspace, &val, decl))
        }
        Err(e) => {
            any_failed = true;
            warnings.push(format!("references lookup failed: {e}"));
            None
        }
    };
    LspInspectBundle {
        definition,
        signature,
        doc,
        implementations,
        total_implementations,
        reference_count,
        any_failed,
        warnings,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_l1_fallback_inspect(
    workspace: &Path,
    abs_path: &Path,
    lang: crate::protocol::Language,
    symbol: &str,
    resolved_at: LocationHit,
    context_lines: usize,
    confidence: Confidence,
    backend: Option<String>,
    warnings: Vec<String>,
    started: Instant,
) -> ResponseEnvelope<InspectData> {
    let content = read_source_bounded(abs_path).ok();
    let (signature, doc) = content
        .as_deref()
        .and_then(|c| analyze_file(lang, abs_path, c).ok())
        .and_then(|info| {
            info.symbols
                .into_iter()
                .find(|s| s.item.name == symbol && s.line1 == resolved_at.line)
                .map(|s| (Some(s.item.signature), s.item.doc))
        })
        .unwrap_or((None, None));
    let snippet = extract_bounded_snippet(abs_path, resolved_at.line, context_lines);

    let mut env = ResponseEnvelope::new(
        "inspect",
        workspace.display().to_string(),
        confidence,
        started.elapsed().as_millis() as u64,
        InspectData {
            symbol: symbol.to_string(),
            resolved_at: resolved_at.clone(),
            definition: Some(resolved_at),
            signature,
            doc,
            snippet,
            implementations: Vec::new(),
            total_implementations: 0,
            reference_count: None,
        },
    );
    env.language = Some(lang.as_str().into());
    env.backend = backend.or_else(|| Some("tree-sitter".into()));
    env.warnings = warnings;
    env
}

fn parse_raw_location(workspace: &Path, item: &Value) -> Option<(PathBuf, String, u32, u32)> {
    let uri = item
        .get("targetUri")
        .or_else(|| item.get("uri"))
        .and_then(Value::as_str)?;
    let range = item
        .get("targetSelectionRange")
        .or_else(|| item.get("targetRange"))
        .or_else(|| item.get("range"))?;
    let abs_path = path_from_uri(uri)?;
    let line1 = range.pointer("/start/line").and_then(Value::as_u64)? as u32 + 1;
    let col1 = range.pointer("/start/character").and_then(Value::as_u64)? as u32 + 1;
    let display_file = relative_display(workspace, &abs_path);
    Some((abs_path, display_file, line1, col1))
}

fn count_filtered_references(workspace: &Path, value: &Value, decl: &LocationHit) -> usize {
    let raw_list: Vec<&Value> = match value {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![value],
        _ => return 0,
    };
    let mut seen = std::collections::HashSet::new();
    let mut count = 0usize;
    for item in raw_list {
        let Some((_, file, line, col)) = parse_raw_location(workspace, item) else {
            continue;
        };
        if !seen.insert((file.clone(), line, col)) {
            continue;
        }
        if !(file == decl.file && line == decl.line) {
            count += 1;
        }
    }
    count
}

pub fn extract_locations(workspace: &Path, value: &Value) -> Vec<LocationHit> {
    let raw_list: Vec<&Value> = match value {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![value],
        _ => Vec::new(),
    };

    let mut file_cache: std::collections::HashMap<PathBuf, String> =
        std::collections::HashMap::new();
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for item in raw_list {
        let Some((abs_path, display_file, line1, col1)) = parse_raw_location(workspace, item)
        else {
            continue;
        };
        if !seen.insert((display_file.clone(), line1, col1)) {
            continue;
        }

        let content = file_cache
            .entry(abs_path.clone())
            .or_insert_with(|| read_source_bounded(&abs_path).unwrap_or_default());
        let preview = line_text_1based(content, line1)
            .map(sanitize_inline)
            .unwrap_or_default();
        let container = crate::workspace::detect_file_language(&abs_path)
            .and_then(|l| analyze_file(l, &abs_path, content).ok())
            .and_then(|info| enclosing_symbol_at_line(&info, line1));

        hits.push(LocationHit {
            file: display_file,
            line: line1,
            col: col1,
            container,
            preview,
        });
    }
    hits
}

fn parse_hover_value(value: &Value) -> (Option<String>, Option<String>) {
    let Some(contents) = value.get("contents") else {
        return (None, None);
    };
    let text = hover_contents_to_string(contents);
    if text.is_empty() {
        return (None, None);
    }

    // Collect leading fenced code blocks (before prose/`---`) and remaining doc prose.
    // Servers like rust-analyzer emit `[module_path_block, signature_block]` before docs.
    let mut in_fence = false;
    let mut saw_doc_content = false;
    let mut current_block: Vec<&str> = Vec::new();
    let mut leading_blocks: Vec<String> = Vec::new();
    let mut doc_lines: Vec<String> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if in_fence {
                in_fence = false;
                if !saw_doc_content && !current_block.is_empty() {
                    leading_blocks.push(sanitize_inline(&current_block.join(" ")));
                }
                current_block.clear();
            } else {
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            if !saw_doc_content {
                current_block.push(line);
            }
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "---" {
            if !leading_blocks.is_empty() {
                saw_doc_content = true;
            }
            continue;
        }
        saw_doc_content = true;
        doc_lines.push(sanitize_inline(trimmed));
    }

    let signature = pick_hover_signature(&leading_blocks).or_else(|| {
        if !doc_lines.is_empty() {
            Some(doc_lines.remove(0))
        } else {
            None
        }
    });
    let doc = (!doc_lines.is_empty())
        .then(|| doc_lines.into_iter().take(4).collect::<Vec<_>>().join(" "));
    (signature, doc)
}

fn hover_contents_to_string(contents: &Value) -> String {
    match contents {
        Value::String(s) => s.clone(),
        Value::Object(map) => map
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.get("value").and_then(Value::as_str).map(str::to_string))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_bare_module_qualifier(block: &str) -> bool {
    !block.is_empty() && !block.contains([' ', '(', '{', '='])
}

fn pick_hover_signature(leading_blocks: &[String]) -> Option<String> {
    if leading_blocks.len() >= 2 && is_bare_module_qualifier(&leading_blocks[0]) {
        return Some(leading_blocks[1].clone());
    }
    leading_blocks.first().cloned()
}

fn extract_bounded_snippet(path: &Path, start_line: u32, context_lines: usize) -> Option<String> {
    let content = read_source_bounded(path).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() || start_line == 0 {
        return None;
    }
    let start_idx = (start_line as usize).saturating_sub(1).min(lines.len() - 1);
    let count = context_lines.clamp(1, MAX_SNIPPET_LINES);
    let end_idx = (start_idx + count).min(lines.len());
    let formatted = lines[start_idx..end_idx]
        .iter()
        .enumerate()
        .map(|(i, l)| {
            format!(
                "{:>4} | {}",
                start_idx + i + 1,
                sanitize_line_preserve_indent(l)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some(formatted)
}

pub fn format_inspect_human(env: &ResponseEnvelope<InspectData>) -> String {
    let d = &env.data;
    let mut out = String::new();
    out.push_str(&format!(
        "inspect `{}` [{} | {}]\n",
        d.symbol,
        env.backend.as_deref().unwrap_or("unknown"),
        env.confidence.as_str()
    ));
    if let Some(def) = &d.definition {
        out.push_str(&format!(
            "  definition: {}:{}:{}\n",
            def.file, def.line, def.col
        ));
    }
    if let Some(sig) = &d.signature {
        out.push_str(&format!("  signature:  {sig}\n"));
    }
    if let Some(doc) = &d.doc {
        out.push_str(&format!("  doc:        {doc}\n"));
    }
    if let Some(refs) = d.reference_count {
        out.push_str(&format!(
            "  references: {} | implementations: {}\n",
            refs, d.total_implementations
        ));
    }
    for imp in &d.implementations {
        out.push_str(&format!(
            "    impl {}:{} — {}\n",
            imp.file, imp.line, imp.preview
        ));
    }
    if let Some(snip) = &d.snippet {
        out.push_str("  snippet:\n");
        for line in snip.lines() {
            out.push_str(&format!("    {line}\n"));
        }
    }
    for w in &env.warnings {
        out.push_str(&format!("  warning: {w}\n"));
    }
    out
}
