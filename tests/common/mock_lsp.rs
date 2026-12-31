use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use url::Url;

#[derive(Debug, Default)]
struct MockConfig {
    pull_mode: bool,
    delay_ms: u64,
    slow_shutdown_ms: u64,
    retry_once: bool,
    omit_file: Option<String>,
    escape_rename: Option<String>,
    oob_rename: bool,
    resource_op_rename: bool,
}

pub fn run_mock_lsp(args: &[String]) {
    let mut cfg = MockConfig::default();
    for arg in args {
        if arg == "--mode=pull" {
            cfg.pull_mode = true;
        } else if arg == "--mode=push" {
            cfg.pull_mode = false;
        } else if let Some(val) = arg.strip_prefix("--delay-ms=") {
            cfg.delay_ms = val.parse().unwrap_or(0);
        } else if let Some(val) = arg.strip_prefix("--slow-shutdown-ms=") {
            cfg.slow_shutdown_ms = val.parse().unwrap_or(0);
        } else if arg == "--retry-once" {
            cfg.retry_once = true;
        } else if let Some(val) = arg.strip_prefix("--omit-file=") {
            cfg.omit_file = Some(val.to_string());
        } else if let Some(val) = arg.strip_prefix("--escape-rename=") {
            cfg.escape_rename = Some(val.to_string());
        } else if arg == "--oob-rename" {
            cfg.oob_rename = true;
        } else if arg == "--resource-op-rename" {
            cfg.resource_op_rename = true;
        }
    }

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = stdout.lock();

    let mut docs: HashMap<String, (i64, String)> = HashMap::new();
    let mut root_dir: Option<PathBuf> = None;
    let retried_once = AtomicBool::new(false);

    while let Some(msg) = read_frame(&mut reader) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();

        match method {
            Some("initialize") => {
                if let Some(root_uri) = msg.pointer("/params/rootUri").and_then(Value::as_str)
                    && let Ok(u) = Url::parse(root_uri)
                {
                    root_dir = u.to_file_path().ok();
                }
                let mut caps = json!({
                    "textDocumentSync": { "openClose": true, "change": 1, "save": true },
                    "hoverProvider": true,
                    "definitionProvider": true,
                    "implementationProvider": true,
                    "referencesProvider": true,
                    "renameProvider": { "prepareProvider": true }
                });
                if cfg.pull_mode {
                    caps["diagnosticProvider"] = json!({
                        "interFileDependencies": false,
                        "workspaceDiagnostics": false
                    });
                }
                if let Some(req_id) = id {
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": { "capabilities": caps } }),
                    );
                }
            }
            Some("initialized") => {
                // Exercise server-initiated workspace/configuration request handling in LspClient.
                write_frame(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 9001,
                        "method": "workspace/configuration",
                        "params": { "items": [{ "section": "mock" }] }
                    }),
                );
            }
            Some("shutdown") => {
                if cfg.slow_shutdown_ms > 0 {
                    std::thread::sleep(Duration::from_millis(cfg.slow_shutdown_ms));
                }
                if let Some(req_id) = id {
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": Value::Null }),
                    );
                }
            }
            Some("exit") => break,
            Some("textDocument/didOpen") => {
                if let (Some(uri), Some(text)) = (
                    msg.pointer("/params/textDocument/uri")
                        .and_then(Value::as_str),
                    msg.pointer("/params/textDocument/text")
                        .and_then(Value::as_str),
                ) {
                    let ver = msg
                        .pointer("/params/textDocument/version")
                        .and_then(Value::as_i64)
                        .unwrap_or(1);
                    docs.insert(uri.to_string(), (ver, text.to_string()));
                    if !cfg.pull_mode {
                        publish_push_diags(&mut writer, uri, ver, text, cfg.delay_ms);
                    }
                }
            }
            Some("textDocument/didChange") => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                    && let Some(text) = msg
                        .pointer("/params/contentChanges/0/text")
                        .and_then(Value::as_str)
                {
                    let ver = msg
                        .pointer("/params/textDocument/version")
                        .and_then(Value::as_i64)
                        .unwrap_or(1);
                    docs.insert(uri.to_string(), (ver, text.to_string()));
                    if !cfg.pull_mode {
                        publish_push_diags(&mut writer, uri, ver, text, cfg.delay_ms);
                    }
                }
            }
            Some("textDocument/didClose") => {
                if let Some(uri) = msg
                    .pointer("/params/textDocument/uri")
                    .and_then(Value::as_str)
                {
                    docs.remove(uri);
                }
            }
            Some("textDocument/diagnostic") => {
                if let Some(req_id) = id {
                    if cfg.delay_ms > 0 {
                        std::thread::sleep(Duration::from_millis(cfg.delay_ms));
                    }
                    let uri = msg
                        .pointer("/params/textDocument/uri")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let text = load_doc_text(uri, &docs);
                    let items = extract_marker_diagnostics(&text);
                    write_frame(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "kind": "full", "items": items }
                        }),
                    );
                }
            }
            Some("textDocument/hover") => {
                if let Some(req_id) = id {
                    let sym = symbol_at_request(&msg, &docs).unwrap_or_else(|| "unknown".into());
                    let md = format!(
                        "```rust\npub fn {sym}(x: u32) -> u32\n```\nMock hover doc for {sym}."
                    );
                    write_frame(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "contents": { "kind": "markdown", "value": md } }
                        }),
                    );
                }
            }
            Some("textDocument/definition") => {
                if let Some(req_id) = id {
                    let sym = symbol_at_request(&msg, &docs).unwrap_or_default();
                    let locs = find_workspace_occurrences(&root_dir, &docs, &sym, None);
                    let first = locs.into_iter().next().unwrap_or(Value::Null);
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": first }),
                    );
                }
            }
            Some("textDocument/implementation") => {
                if let Some(req_id) = id {
                    let sym = symbol_at_request(&msg, &docs).unwrap_or_default();
                    let locs: Vec<Value> = find_workspace_occurrences(
                        &root_dir,
                        &docs,
                        &sym,
                        cfg.omit_file.as_deref(),
                    )
                    .into_iter()
                    .filter(|loc| {
                        loc.get("uri")
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.contains("impl"))
                    })
                    .collect();
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": locs }),
                    );
                }
            }
            Some("textDocument/references") => {
                if let Some(req_id) = id {
                    if cfg.retry_once && !retried_once.swap(true, Ordering::SeqCst) {
                        write_frame(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": { "code": -32801, "message": "content modified, retry" }
                            }),
                        );
                        continue;
                    }
                    let sym = symbol_at_request(&msg, &docs).unwrap_or_default();
                    let locs = find_workspace_occurrences(
                        &root_dir,
                        &docs,
                        &sym,
                        cfg.omit_file.as_deref(),
                    );
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": locs }),
                    );
                }
            }
            Some("textDocument/prepareRename") => {
                if let Some(req_id) = id {
                    let pos = msg
                        .pointer("/params/position")
                        .cloned()
                        .unwrap_or(json!({"line": 0, "character": 0}));
                    write_frame(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "start": pos, "end": pos }
                        }),
                    );
                }
            }
            Some("textDocument/rename") => {
                if let Some(req_id) = id {
                    let sym = symbol_at_request(&msg, &docs).unwrap_or_default();
                    let new_name = msg
                        .pointer("/params/newName")
                        .and_then(Value::as_str)
                        .unwrap_or("renamed");
                    if cfg.resource_op_rename {
                        let req_uri = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("file:///tmp/x.rs");
                        write_frame(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "documentChanges": [
                                        { "kind": "delete", "uri": req_uri }
                                    ]
                                }
                            }),
                        );
                        continue;
                    }
                    if cfg.oob_rename {
                        let req_uri = msg
                            .pointer("/params/textDocument/uri")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        write_frame(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": {
                                    "changes": {
                                        req_uri: [{
                                            "range": {
                                                "start": { "line": 999, "character": 0 },
                                                "end": { "line": 999, "character": 5 }
                                            },
                                            "newText": new_name
                                        }]
                                    }
                                }
                            }),
                        );
                        continue;
                    }
                    let mut changes: serde_json::Map<String, Value> = serde_json::Map::new();
                    let locs = find_workspace_occurrences(
                        &root_dir,
                        &docs,
                        &sym,
                        cfg.omit_file.as_deref(),
                    );
                    for loc in locs {
                        if let (Some(u), Some(range)) = (
                            loc.get("uri").and_then(Value::as_str),
                            loc.get("range").cloned(),
                        ) {
                            let entry = changes
                                .entry(u.to_string())
                                .or_insert_with(|| Value::Array(Vec::new()));
                            if let Value::Array(arr) = entry {
                                arr.push(json!({ "range": range, "newText": new_name }));
                            }
                        }
                    }
                    if let Some(escape_path) = &cfg.escape_rename
                        && let Ok(u) = Url::from_file_path(escape_path)
                    {
                        changes.insert(
                            u.to_string(),
                            json!([{
                                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 1 } },
                                "newText": new_name
                            }]),
                        );
                    }
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": { "changes": changes } }),
                    );
                }
            }
            _ => {
                if let Some(req_id) = id
                    && method.is_some()
                {
                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": req_id, "result": Value::Null }),
                    );
                }
            }
        }
    }
}

fn publish_push_diags<W: Write>(writer: &mut W, uri: &str, ver: i64, text: &str, delay_ms: u64) {
    if delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(delay_ms));
    }
    let items = extract_marker_diagnostics(text);
    write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri, "version": ver, "diagnostics": items }
        }),
    );
}

fn extract_marker_diagnostics(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if let Some(pos) = line.find("// DIAG:") {
            let spec = &line[pos + 8..];
            let (code, message) = match spec.split_once(':') {
                Some((c, m)) => (c.trim(), m.trim()),
                None => ("E0001", spec.trim()),
            };
            let severity = if code.starts_with('W') { 2 } else { 1 };
            out.push(json!({
                "range": {
                    "start": { "line": idx, "character": 0 },
                    "end": { "line": idx, "character": line.encode_utf16().count() }
                },
                "severity": severity,
                "code": code,
                "source": "mock-lsp",
                "message": format!("{message} at line {}", idx + 1)
            }));
        }
    }
    out
}

fn load_doc_text(uri: &str, docs: &HashMap<String, (i64, String)>) -> String {
    if let Some((_, text)) = docs.get(uri) {
        return text.clone();
    }
    Url::parse(uri)
        .ok()
        .and_then(|u| u.to_file_path().ok())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
}

fn symbol_at_request(msg: &Value, docs: &HashMap<String, (i64, String)>) -> Option<String> {
    let uri = msg.pointer("/params/textDocument/uri")?.as_str()?;
    let line0 = msg.pointer("/params/position/line")?.as_u64()? as usize;
    let col16 = msg.pointer("/params/position/character")?.as_u64()? as u32;
    let text = load_doc_text(uri, docs);
    let line = text.lines().nth(line0)?;
    let byte_off = utf16_to_utf8(line, col16);
    let bytes = line.as_bytes();
    if byte_off >= bytes.len() {
        return None;
    }
    let mut start = byte_off;
    while start > 0 && is_ident(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = byte_off;
    while end < bytes.len() && is_ident(bytes[end]) {
        end += 1;
    }
    (end > start).then(|| line[start..end].to_string())
}

fn find_workspace_occurrences(
    root_dir: &Option<PathBuf>,
    docs: &HashMap<String, (i64, String)>,
    symbol: &str,
    omit_file: Option<&str>,
) -> Vec<Value> {
    if symbol.is_empty() {
        return Vec::new();
    }
    let mut files: HashMap<PathBuf, String> = HashMap::new();
    if let Some(root) = root_dir {
        collect_source_files(root, &mut files);
    }
    for (uri, (_, content)) in docs {
        if let Ok(u) = Url::parse(uri)
            && let Ok(p) = u.to_file_path()
        {
            files.insert(p, content.clone());
        }
    }

    let mut sorted_paths: Vec<PathBuf> = files.keys().cloned().collect();
    sorted_paths.sort();

    let mut locs = Vec::new();
    for path in sorted_paths {
        let path_str = path.to_string_lossy();
        if let Some(omit) = omit_file
            && path_str.contains(omit)
        {
            continue;
        }
        let Ok(uri) = Url::from_file_path(&path) else {
            continue;
        };
        let content = &files[&path];
        let sym_utf16_len = symbol.encode_utf16().count() as u32;
        for (line_idx, line) in content.lines().enumerate() {
            let mut search_from = 0usize;
            while let Some(rel) = line[search_from..].find(symbol) {
                let start = search_from + rel;
                let end = start + symbol.len();
                let left_ok = start == 0 || !is_ident(line.as_bytes()[start - 1]);
                let right_ok = end == line.len() || !is_ident(line.as_bytes()[end]);
                if left_ok && right_ok {
                    let start_col16 = line[..start].encode_utf16().count() as u32;
                    locs.push(json!({
                        "uri": uri.to_string(),
                        "range": {
                            "start": { "line": line_idx, "character": start_col16 },
                            "end": { "line": line_idx, "character": start_col16 + sym_utf16_len }
                        }
                    }));
                }
                search_from = end;
            }
        }
    }
    locs
}

fn collect_source_files(dir: &PathBuf, out: &mut HashMap<PathBuf, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_dir() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !matches!(
                name.as_str(),
                ".git"
                    | "target"
                    | "node_modules"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | ".gradle"
                    | ".mvn"
                    | ".metals"
                    | ".bloop"
                    | ".bsp"
                    | ".build"
                    | "cmake-build-debug"
                    | "cmake-build-release"
            ) {
                collect_source_files(&p, out);
            }
        } else if meta.file_type().is_file() || meta.file_type().is_symlink() {
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(
                ext,
                "rs" | "ts"
                    | "tsx"
                    | "js"
                    | "go"
                    | "py"
                    | "pyi"
                    | "java"
                    | "kt"
                    | "kts"
                    | "scala"
                    | "sc"
                    | "swift"
                    | "php"
                    | "phtml"
                    | "rb"
                    | "rake"
                    | "cs"
                    | "c"
                    | "h"
                    | "cc"
                    | "cpp"
                    | "cxx"
                    | "c++"
                    | "hpp"
                    | "hh"
                    | "hxx"
                    | "h++"
                    | "inl"
                    | "lua"
            ) && let Ok(content) = std::fs::read_to_string(&p)
            {
                out.insert(p, content);
            }
        }
    }
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn utf16_to_utf8(line: &str, col16: u32) -> usize {
    let mut units = 0u32;
    for (idx, ch) in line.char_indices() {
        if units >= col16 {
            return idx;
        }
        units += ch.len_utf16() as u32;
    }
    line.len()
}

fn read_frame<R: BufRead + Read>(reader: &mut R) -> Option<Value> {
    let mut content_len: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("Content-Length")
        {
            content_len = v.trim().parse::<usize>().ok();
        }
    }
    let len = content_len?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn write_frame<W: Write>(writer: &mut W, msg: &Value) {
    if let Ok(body) = serde_json::to_vec(msg) {
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        let _ = writer.write_all(header.as_bytes());
        let _ = writer.write_all(&body);
        let _ = writer.flush();
    }
}
