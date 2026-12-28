use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{AppError, sanitize_inline};
use crate::protocol::LocationHit;
use crate::syntax::{analyze_file, enclosing_symbol_at_line};
use crate::workspace::{line_text_1based, path_from_uri, read_confined_source, relative_display};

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

pub(crate) fn count_filtered_references(
    workspace: &Path,
    value: &Value,
    decl: &LocationHit,
) -> usize {
    let raw_list: Vec<&Value> = match value {
        Value::Array(arr) => arr.iter().collect(),
        Value::Object(_) => vec![value],
        _ => return 0,
    };
    let mut seen = HashSet::new();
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

    let mut file_cache: HashMap<PathBuf, String> = HashMap::new();
    let mut hits = Vec::new();
    let mut seen = HashSet::new();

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
            .or_insert_with(|| read_confined_source(workspace, &abs_path).unwrap_or_default());
        let preview = line_text_1based(content, line1)
            .map(sanitize_inline)
            .unwrap_or_default();
        let container = if content.is_empty() {
            None
        } else {
            crate::workspace::detect_file_language(&abs_path)
                .and_then(|l| analyze_file(l, &abs_path, content).ok())
                .and_then(|info| enclosing_symbol_at_line(&info, line1))
        };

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
