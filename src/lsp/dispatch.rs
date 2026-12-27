use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

#[derive(Debug, Clone, Default)]
pub struct PublishedDiagnostics {
    pub version: Option<i64>,
    pub seq: u64,
    pub items: Vec<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct ServerCapabilitiesSummary {
    pub supports_pull_diagnostics: bool,
    pub supports_tsserver_reload: bool,
    pub supports_rename: bool,
    pub supports_prepare_rename: bool,
    pub supports_implementation: bool,
}

#[derive(Debug, Clone)]
pub struct LspRpcError {
    pub code: i64,
    pub message: String,
    pub timed_out: bool,
}

pub(crate) struct SharedState {
    pub(crate) pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, LspRpcError>>>>,
    pub(crate) diagnostics: Mutex<HashMap<String, PublishedDiagnostics>>,
    pub(crate) diag_seq: AtomicU64,
    pub(crate) diag_tx: watch::Sender<u64>,
    pub(crate) active_progress: Mutex<HashSet<String>>,
    pub(crate) progress_tx: watch::Sender<usize>,
    pub(crate) alive: AtomicBool,
    pub(crate) stderr_tail: Mutex<Vec<String>>,
}

impl SharedState {
    pub(crate) fn new() -> Self {
        let (diag_tx, _diag_rx) = watch::channel(0u64);
        let (progress_tx, _progress_rx) = watch::channel(0usize);
        Self {
            pending: Mutex::new(HashMap::new()),
            diagnostics: Mutex::new(HashMap::new()),
            diag_seq: AtomicU64::new(0),
            diag_tx,
            active_progress: Mutex::new(HashSet::new()),
            progress_tx,
            alive: AtomicBool::new(true),
            stderr_tail: Mutex::new(Vec::new()),
        }
    }
}

pub(crate) async fn handle_incoming_message(
    shared: &SharedState,
    reply_tx: &mpsc::UnboundedSender<Value>,
    msg: Value,
) {
    let method = msg.get("method").and_then(Value::as_str);
    let id = msg.get("id");

    match (method, id) {
        (None, Some(id_val)) => handle_response(shared, id_val, &msg).await,
        (Some(m), Some(id_val)) => handle_server_request(reply_tx, m, id_val, &msg),
        (Some(m), None) => handle_notification(shared, m, &msg).await,
        (None, None) => {}
    }
}

async fn handle_response(shared: &SharedState, id_val: &Value, msg: &Value) {
    let Some(id) = id_val.as_i64() else { return };
    let Some(tx) = shared.pending.lock().await.remove(&id) else {
        return;
    };
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32603);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown LSP error")
            .to_string();
        let _ = tx.send(Err(LspRpcError {
            code,
            message,
            timed_out: false,
        }));
    } else {
        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
    }
}

fn handle_server_request(
    reply_tx: &mpsc::UnboundedSender<Value>,
    method: &str,
    id_val: &Value,
    msg: &Value,
) {
    let reply = match method {
        "workspace/configuration" => {
            let count = msg
                .pointer("/params/items")
                .and_then(Value::as_array)
                .map_or(1, Vec::len);
            json!({ "jsonrpc": "2.0", "id": id_val, "result": vec![json!({}); count] })
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create" => {
            json!({ "jsonrpc": "2.0", "id": id_val, "result": Value::Null })
        }
        "workspace/applyEdit" => json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": { "applied": false, "failureReason": "tea-lens applies edits explicitly" }
        }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32601, "message": format!("Unsupported client method `{method}`") }
        }),
    };
    let _ = reply_tx.send(reply);
}

async fn handle_notification(shared: &SharedState, method: &str, msg: &Value) {
    match method {
        "textDocument/publishDiagnostics" => {
            let Some(uri) = msg.pointer("/params/uri").and_then(Value::as_str) else {
                return;
            };
            let version = msg.pointer("/params/version").and_then(Value::as_i64);
            let items = msg
                .pointer("/params/diagnostics")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let seq = shared.diag_seq.fetch_add(1, Ordering::SeqCst) + 1;
            shared.diagnostics.lock().await.insert(
                uri.to_string(),
                PublishedDiagnostics {
                    version,
                    seq,
                    items,
                },
            );
            let _ = shared.diag_tx.send(seq);
        }
        "$/progress" => {
            let token = msg.pointer("/params/token").map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            });
            let kind = msg.pointer("/params/value/kind").and_then(Value::as_str);
            let (Some(tok), Some(k)) = (token, kind) else {
                return;
            };
            let mut active = shared.active_progress.lock().await;
            match k {
                "begin" => {
                    active.insert(tok);
                    let _ = shared.progress_tx.send(active.len());
                }
                "end" => {
                    active.remove(&tok);
                    let _ = shared.progress_tx.send(active.len());
                }
                _ => {}
            }
        }
        _ => {}
    }
}

pub(crate) fn parse_capabilities(
    init_resp: &Value,
    default_tsserver_reload: bool,
) -> ServerCapabilitiesSummary {
    let caps = init_resp.get("capabilities").unwrap_or(&Value::Null);
    let supports_pull_diagnostics = caps
        .get("diagnosticProvider")
        .is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
    let supports_tsserver_reload = default_tsserver_reload
        || caps
            .pointer("/executeCommandProvider/commands")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|c| c.as_str() == Some("typescript.tsserverRequest"))
            });
    let rename_cap = caps.get("renameProvider");
    let supports_rename = rename_cap.is_some_and(|v| !v.is_null() && *v != Value::Bool(false));
    let supports_prepare_rename = rename_cap
        .and_then(|v| v.get("prepareProvider"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_implementation = caps
        .get("implementationProvider")
        .is_some_and(|v| !v.is_null() && *v != Value::Bool(false));

    ServerCapabilitiesSummary {
        supports_pull_diagnostics,
        supports_tsserver_reload,
        supports_rename,
        supports_prepare_rename,
        supports_implementation,
    }
}
