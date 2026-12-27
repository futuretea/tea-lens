use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use crate::error::{AppError, sanitize_inline};
use crate::lsp::backends::ResolvedBackend;
pub use crate::lsp::dispatch::{LspRpcError, PublishedDiagnostics, ServerCapabilitiesSummary};
use crate::lsp::dispatch::{SharedState, handle_incoming_message, parse_capabilities};
use crate::lsp::transport::{read_lsp_message, write_lsp_message};
use crate::workspace::uri_from_path;

const CONTENT_MODIFIED_CODE: i64 = -32801;
const REQUEST_TIMEOUT_CODE: i64 = -32800;
const CONTENT_MODIFIED_BACKOFF_MS: &[u64] = &[50, 100, 200, 400];

pub struct LspClient {
    pub backend_name: String,
    pub capabilities: ServerCapabilitiesSummary,
    next_id: AtomicI64,
    writer_tx: mpsc::UnboundedSender<Value>,
    shared: Arc<SharedState>,
    child: Mutex<Child>,
    pid: Option<u32>,
}

impl LspClient {
    pub async fn spawn_and_initialize(
        backend: &ResolvedBackend,
        root: &Path,
        init_timeout: Duration,
    ) -> Result<Arc<Self>, AppError> {
        let (mut child, pid) = spawn_lsp_child(backend, root)?;
        let stdin = child.stdin.take().ok_or_else(|| {
            AppError::daemon("lsp_spawn", "Missing stdin pipe for LSP child", false, None)
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            AppError::daemon(
                "lsp_spawn",
                "Missing stdout pipe for LSP child",
                false,
                None,
            )
        })?;
        let stderr = child.stderr.take();

        let shared = Arc::new(SharedState::new());
        let writer_tx = spawn_io_tasks(Arc::clone(&shared), stdin, stdout, stderr);

        let mut client = Self {
            backend_name: backend.name.clone(),
            capabilities: ServerCapabilitiesSummary::default(),
            next_id: AtomicI64::new(1),
            writer_tx,
            shared,
            child: Mutex::new(child),
            pid,
        };

        let init_params = build_initialize_params(root)?;
        let init_resp = match client
            .send_raw_request("initialize", init_params, init_timeout)
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                let tail = client.stderr_excerpt().await;
                let suffix = if tail.is_empty() {
                    String::new()
                } else {
                    format!(" (stderr: {tail})")
                };
                return Err(AppError::daemon(
                    if e.timed_out {
                        "lsp_timeout"
                    } else {
                        "lsp_init"
                    },
                    format!(
                        "LSP `{}` initialize failed: {}{suffix}",
                        backend.name, e.message
                    ),
                    true,
                    None,
                ));
            }
        };

        client.capabilities = parse_capabilities(&init_resp, backend.supports_tsserver_reload);
        client.send_notification("initialized", json!({})).await?;
        Ok(Arc::new(client))
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_alive(&self) -> bool {
        self.shared.alive.load(Ordering::SeqCst)
    }

    pub async fn is_indexing(&self) -> bool {
        !self.shared.active_progress.lock().await.is_empty()
    }

    pub fn current_diag_seq(&self) -> u64 {
        self.shared.diag_seq.load(Ordering::SeqCst)
    }

    pub fn subscribe_diag_seq(&self) -> watch::Receiver<u64> {
        self.shared.diag_tx.subscribe()
    }

    pub async fn published_diagnostics(&self, uri: &str) -> Option<PublishedDiagnostics> {
        self.shared.diagnostics.lock().await.get(uri).cloned()
    }

    pub async fn cache_published_diagnostics(&self, uri: &str, items: Vec<Value>) {
        let seq = self.shared.diag_seq.fetch_add(1, Ordering::SeqCst) + 1;
        self.shared.diagnostics.lock().await.insert(
            uri.to_string(),
            PublishedDiagnostics {
                version: None,
                seq,
                items,
            },
        );
        let _ = self.shared.diag_tx.send(seq);
    }

    pub async fn stderr_excerpt(&self) -> String {
        let tail = self.shared.stderr_tail.lock().await;
        let start = tail.len().saturating_sub(3);
        tail[start..].join(" | ")
    }

    pub async fn wait_for_indexing_grace(&self, grace: Duration) {
        let deadline = tokio::time::Instant::now() + grace;
        let mut rx = self.shared.progress_tx.subscribe();
        loop {
            if *rx.borrow_and_update() == 0 || !self.is_alive() {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            if tokio::time::timeout(deadline - now, rx.changed())
                .await
                .is_err()
            {
                break;
            }
        }
    }

    pub async fn send_notification(&self, method: &str, params: Value) -> Result<(), AppError> {
        if !self.is_alive() {
            return Err(AppError::daemon(
                "lsp_dead",
                format!("LSP `{}` is no longer running.", self.backend_name),
                true,
                None,
            ));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.writer_tx.send(msg).map_err(|_| {
            AppError::daemon(
                "lsp_dead",
                format!("LSP `{}` writer channel closed.", self.backend_name),
                true,
                None,
            )
        })
    }

    /// Send an LSP request with bounded retry on `ContentModified (-32801)` (never retrying `workspace/executeCommand`).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, AppError> {
        let deadline = tokio::time::Instant::now() + timeout;
        let allow_retry = method != "workspace/executeCommand";
        let mut attempt = 0usize;

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(AppError::daemon(
                    "lsp_timeout",
                    format!("LSP `{}` timed out on `{method}`.", self.backend_name),
                    true,
                    None,
                ));
            }
            let remaining = deadline - now;
            match self
                .send_raw_request(method, params.clone(), remaining)
                .await
            {
                Ok(val) => return Ok(val),
                Err(rpc_err)
                    if allow_retry
                        && rpc_err.code == CONTENT_MODIFIED_CODE
                        && attempt < CONTENT_MODIFIED_BACKOFF_MS.len() =>
                {
                    let pause = Duration::from_millis(CONTENT_MODIFIED_BACKOFF_MS[attempt]);
                    attempt += 1;
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    tokio::time::sleep(pause.min(left)).await;
                }
                Err(rpc_err) if rpc_err.timed_out || rpc_err.code == REQUEST_TIMEOUT_CODE => {
                    return Err(AppError::daemon(
                        "lsp_timeout",
                        format!("LSP `{}` timed out on `{method}`.", self.backend_name),
                        true,
                        None,
                    ));
                }
                Err(rpc_err) => {
                    return Err(AppError::daemon(
                        "lsp_error",
                        format!(
                            "LSP `{}` failed `{method}` (code {}): {}",
                            self.backend_name, rpc_err.code, rpc_err.message
                        ),
                        rpc_err.code == CONTENT_MODIFIED_CODE,
                        None,
                    ));
                }
            }
        }
    }

    async fn send_raw_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LspRpcError> {
        if !self.is_alive() {
            return Err(LspRpcError {
                code: -32000,
                message: format!("LSP `{}` is no longer running.", self.backend_name),
                timed_out: false,
            });
        }

        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().await.insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if self.writer_tx.send(payload).is_err() {
            self.shared.pending.lock().await.remove(&id);
            return Err(LspRpcError {
                code: -32001,
                message: format!("LSP `{}` writer channel closed.", self.backend_name),
                timed_out: false,
            });
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LspRpcError {
                code: -32000,
                message: "LSP response channel closed.".into(),
                timed_out: false,
            }),
            Err(_) => {
                self.shared.pending.lock().await.remove(&id);
                let _ = self
                    .send_notification("$/cancelRequest", json!({ "id": id }))
                    .await;
                Err(LspRpcError {
                    code: REQUEST_TIMEOUT_CODE,
                    message: format!("Timed out waiting for `{method}`."),
                    timed_out: true,
                })
            }
        }
    }

    pub async fn shutdown_graceful(&self) {
        if self.is_alive() {
            let _ = self
                .send_raw_request("shutdown", Value::Null, Duration::from_millis(1200))
                .await;
            let _ = self.send_notification("exit", Value::Null).await;
        }
        let mut child = self.child.lock().await;
        let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
        let _ = child.kill().await;
        self.shared.alive.store(false, Ordering::SeqCst);
    }
}

fn spawn_lsp_child(
    backend: &ResolvedBackend,
    root: &Path,
) -> Result<(Child, Option<u32>), AppError> {
    let mut cmd = Command::new(&backend.command);
    cmd.args(&backend.args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &backend.env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(|e| {
        AppError::daemon(
            "lsp_spawn",
            format!(
                "Failed to spawn LSP server `{}` (`{}`): {e}",
                backend.name,
                backend.command.display()
            ),
            false,
            None,
        )
    })?;
    let pid = child.id();
    Ok((child, pid))
}

fn spawn_io_tasks(
    shared: Arc<SharedState>,
    mut stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
) -> mpsc::UnboundedSender<Value> {
    let (writer_tx, mut writer_rx) = mpsc::unbounded_channel::<Value>();
    let shared_w = Arc::clone(&shared);
    tokio::spawn(async move {
        while let Some(msg) = writer_rx.recv().await {
            if write_lsp_message(&mut stdin, &msg).await.is_err() {
                shared_w.alive.store(false, Ordering::SeqCst);
                break;
            }
        }
    });

    if let Some(stderr_pipe) = stderr {
        tokio::spawn(drain_stderr_lossy(Arc::clone(&shared), stderr_pipe));
    }

    let reply_tx = writer_tx.clone();
    tokio::spawn(async move {
        let mut reader = BufReader::new(stdout);
        while let Ok(Some(msg)) = read_lsp_message(&mut reader).await {
            handle_incoming_message(&shared, &reply_tx, msg).await;
        }
        shared.alive.store(false, Ordering::SeqCst);
        let mut pending = shared.pending.lock().await;
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(LspRpcError {
                code: -32000,
                message: "LSP server process exited unexpectedly.".into(),
                timed_out: false,
            }));
        }
        let seq = shared.diag_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = shared.diag_tx.send(seq);
        let _ = shared.progress_tx.send(0);
    });

    writer_tx
}

async fn drain_stderr_lossy(shared: Arc<SharedState>, mut stderr_pipe: ChildStderr) {
    let mut buf = [0u8; 4096];
    let mut partial = String::new();
    while let Ok(n) = stderr_pipe.read(&mut buf).await {
        if n == 0 {
            break;
        }
        partial.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(idx) = partial.find('\n') {
            let line = sanitize_inline(&partial[..idx]);
            partial.drain(..=idx);
            push_stderr_line(&shared, line).await;
        }
        if partial.len() > 2048 {
            let line = sanitize_inline(&partial);
            partial.clear();
            push_stderr_line(&shared, line).await;
        }
    }
}

async fn push_stderr_line(shared: &SharedState, line: String) {
    if line.is_empty() {
        return;
    }
    let mut tail = shared.stderr_tail.lock().await;
    if tail.len() >= 40 {
        tail.remove(0);
    }
    tail.push(line);
}

fn build_initialize_params(root: &Path) -> Result<Value, AppError> {
    let root_uri = uri_from_path(root)?;
    let root_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("workspace")
        .to_string();

    Ok(json!({
        "processId": std::process::id(),
        "clientInfo": { "name": "tea-lens", "version": env!("CARGO_PKG_VERSION") },
        "rootUri": root_uri,
        "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
        "capabilities": {
            "general": { "positionEncodings": ["utf-16"] },
            "window": { "workDoneProgress": true },
            "workspace": {
                "workspaceFolders": true,
                "configuration": true,
                "didChangeWatchedFiles": { "dynamicRegistration": false },
                "workspaceEdit": { "documentChanges": true }
            },
            "textDocument": {
                "synchronization": {
                    "dynamicRegistration": false,
                    "willSave": false,
                    "didSave": true
                },
                "hover": { "contentFormat": ["markdown", "plaintext"] },
                "definition": { "linkSupport": true },
                "implementation": { "linkSupport": true },
                "references": {},
                "rename": { "prepareSupport": true },
                "publishDiagnostics": { "versionSupport": true },
                "diagnostic": { "dynamicRegistration": false }
            }
        }
    }))
}
