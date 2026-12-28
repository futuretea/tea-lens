use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use interprocess::local_socket::ListenerOptions;
use interprocess::local_socket::tokio::prelude::*;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, watch};

use crate::commands::check::{CheckOptions, execute_check};
use crate::commands::impact::execute_impact;
use crate::commands::inspect::execute_inspect;
use crate::commands::outline::{OutlineOptions, run_outline};
use crate::commands::rename::{RenameOptions, execute_rename};
use crate::daemon::ipc::{
    DaemonRequest, DaemonResponse, MAX_IPC_LINE_BYTES, cleanup_stale_socket, daemon_lock_path,
    daemon_log_path, daemon_pid_path, ensure_endpoint_parent_dir, secure_bound_socket,
    socket_endpoint, to_socket_name, write_pid_file,
};
use crate::daemon::ledger::{DiagnosticsLedger, normalize_session_id};
use crate::daemon::pool::WorkerPool;
use crate::error::AppError;
use crate::lsp::backends::{ensure_secure_state_dir, resolve_warm_targets};
use crate::protocol::{Confidence, DaemonStatusData, ResetBaselineData, ResponseEnvelope};
use crate::workspace::{lexical_in_workspace, resolve_in_workspace, resolve_workspace_root};

const DAEMON_IDLE_SHUTDOWN_SECS: u64 = 1800; // 30 minutes idle with 0 active workers
const REAP_INTERVAL_SECS: u64 = 60;

struct DaemonState {
    endpoint: String,
    log_path: PathBuf,
    pool: Arc<WorkerPool>,
    ledger: Arc<Mutex<DiagnosticsLedger>>,
    last_activity: Mutex<Instant>,
    shutdown_tx: watch::Sender<bool>,
}

impl DaemonState {
    fn log(&self, msg: &str) {
        if let Ok(meta) = fs::symlink_metadata(&self.log_path)
            && meta.file_type().is_symlink()
        {
            return;
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
        {
            let _ = writeln!(file, "[pid={}] {msg}", std::process::id());
        }
    }

    fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

pub async fn run_daemon_server(state_dir: PathBuf) -> Result<(), AppError> {
    #[cfg(unix)]
    crate::sys_unix::restrict_process_umask();

    ensure_secure_state_dir(&state_dir)?;
    let endpoint = socket_endpoint(&state_dir);
    ensure_endpoint_parent_dir(&endpoint)?;
    let log_path = daemon_log_path(&state_dir);
    let pid_path = daemon_pid_path(&state_dir);
    let lock_path = daemon_lock_path(&state_dir);

    let Some(daemon_lock) = acquire_daemon_lock_with_retry(&lock_path, &endpoint).await? else {
        return Ok(());
    };

    cleanup_stale_socket(&endpoint)?;
    write_pid_file(&pid_path)?;
    let listener = bind_secure_listener(&endpoint)?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = Arc::new(DaemonState {
        endpoint: endpoint.clone(),
        log_path,
        pool: Arc::new(WorkerPool::new(state_dir)),
        ledger: Arc::new(Mutex::new(DiagnosticsLedger::default())),
        last_activity: Mutex::new(Instant::now()),
        shutdown_tx,
    });
    state.log(&format!("tea-lens daemon listening on {endpoint}"));

    spawn_background_supervisors(&state, shutdown_rx.clone());
    run_accept_loop(&state, &listener, shutdown_rx).await;

    // Release listener, socket, PID, and `daemon_lock` BEFORE slow LSP worker teardown so an
    // immediate follow-up CLI invocation can start a fresh daemon without waiting.
    drop(listener);
    let _ = cleanup_stale_socket(&state.endpoint);
    let _ = fs::remove_file(&pid_path);
    drop(daemon_lock);

    state.log("shutting down worker pool");
    state.pool.stop_all().await;
    state.log("daemon stopped cleanly");
    Ok(())
}

async fn acquire_daemon_lock_with_retry(
    lock_path: &Path,
    endpoint: &str,
) -> Result<Option<File>, AppError> {
    if let Some(lock) = acquire_daemon_lock(lock_path)? {
        return Ok(Some(lock));
    }
    let retry_deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    while tokio::time::Instant::now() < retry_deadline && !Path::new(endpoint).exists() {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if let Some(lock) = acquire_daemon_lock(lock_path)? {
            return Ok(Some(lock));
        }
    }
    Ok(None)
}

fn bind_secure_listener(
    endpoint: &str,
) -> Result<interprocess::local_socket::tokio::Listener, AppError> {
    let sock_name = to_socket_name(endpoint).map_err(|e| {
        AppError::daemon(
            "ipc_bind",
            format!("Invalid socket endpoint `{endpoint}`: {e}"),
            false,
            None,
        )
    })?;
    let listener = ListenerOptions::new()
        .name(sock_name)
        .create_tokio()
        .map_err(|e| {
            AppError::daemon(
                "ipc_bind",
                format!("Failed binding daemon socket `{endpoint}`: {e}"),
                false,
                None,
            )
        })?;
    secure_bound_socket(endpoint)?;
    Ok(listener)
}

fn spawn_background_supervisors(
    state: &Arc<DaemonState>,
    mut reaper_shutdown: watch::Receiver<bool>,
) {
    let reaper_state = Arc::clone(state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(REAP_INTERVAL_SECS));
        loop {
            tokio::select! {
                _ = reaper_shutdown.changed() => {
                    if *reaper_shutdown.borrow() {
                        break;
                    }
                }
                _ = ticker.tick() => {
                    let reaped = reaper_state.pool.reap_idle().await;
                    if reaped > 0 {
                        reaper_state.log(&format!("reaped {reaped} idle worker(s)"));
                    }
                    let active = reaper_state.pool.list_summaries().await.len();
                    let idle = reaper_state.last_activity.lock().await.elapsed();
                    if active == 0 && idle >= Duration::from_secs(DAEMON_IDLE_SHUTDOWN_SECS) {
                        reaper_state.log("idle shutdown triggered");
                        reaper_state.request_shutdown();
                        break;
                    }
                }
            }
        }
    });

    let sig_state = Arc::clone(state);
    tokio::spawn(async move {
        crate::daemon::wait_termination_signal().await;
        sig_state.log("termination signal received");
        sig_state.request_shutdown();
    });
}

async fn run_accept_loop(
    state: &Arc<DaemonState>,
    listener: &interprocess::local_socket::tokio::Listener,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            incoming = listener.accept() => {
                match incoming {
                    Ok(stream) => {
                        let conn_state = Arc::clone(state);
                        tokio::spawn(async move {
                            handle_connection(conn_state, stream).await;
                        });
                    }
                    Err(e) => {
                        state.log(&format!("accept error: {e}"));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn handle_connection(
    state: Arc<DaemonState>,
    stream: interprocess::local_socket::tokio::Stream,
) {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half.take((MAX_IPC_LINE_BYTES + 1) as u64));
    let mut line = String::new();

    match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await {
        Ok(Ok(0)) | Err(_) => return,
        Ok(Err(_)) => return,
        Ok(Ok(_)) => {}
    }

    let response = if line.len() > MAX_IPC_LINE_BYTES {
        DaemonResponse::err(&AppError::refused(
            format!("IPC request exceeded {MAX_IPC_LINE_BYTES} byte cap."),
            None,
        ))
    } else {
        match serde_json::from_str::<DaemonRequest>(line.trim()) {
            Ok(req) => {
                *state.last_activity.lock().await = Instant::now();
                match dispatch_request(&state, req).await {
                    Ok(val) => DaemonResponse::ok(val),
                    Err(err) => DaemonResponse::err(&err),
                }
            }
            Err(e) => DaemonResponse::err(&AppError::usage(
                format!("Invalid daemon request JSON: {e}"),
                None,
            )),
        }
    };

    if let Ok(mut serialized) = serde_json::to_string(&response) {
        serialized.push('\n');
        let _ = write_half.write_all(serialized.as_bytes()).await;
        let _ = write_half.flush().await;
    }
}

async fn dispatch_request(state: &Arc<DaemonState>, req: DaemonRequest) -> Result<Value, AppError> {
    match req {
        DaemonRequest::Ping => Ok(json!({ "pong": true, "pid": std::process::id() })),
        DaemonRequest::Status => dispatch_status(state).await,
        DaemonRequest::Stop => {
            state.log("stop requested via IPC");
            state.request_shutdown();
            Ok(json!({ "stopping": true }))
        }
        DaemonRequest::Warm {
            workspace,
            language,
            allow_workspace_bins,
        } => dispatch_warm(state, &workspace, language, allow_workspace_bins).await,
        DaemonRequest::Reload {
            workspace,
            language,
        } => dispatch_reload(state, workspace.as_deref(), language).await,
        DaemonRequest::Outline {
            workspace,
            path,
            exported,
            max_items,
            max_files,
        } => {
            let env = tokio::task::spawn_blocking(move || {
                run_outline(
                    Path::new(&workspace),
                    OutlineOptions {
                        path,
                        exported_only: exported,
                        max_items_per_file: max_items,
                        max_files,
                    },
                )
            })
            .await
            .map_err(|e| AppError::backend(format!("Outline worker failed: {e}"), None))??;
            serialize_envelope(env)
        }
        DaemonRequest::ResetBaseline {
            session_id,
            workspace,
            files,
        } => {
            dispatch_reset_baseline(state, session_id.as_deref(), workspace.as_deref(), &files)
                .await
        }
        other => dispatch_semantic_request(state, other).await,
    }
}

async fn dispatch_semantic_request(
    state: &Arc<DaemonState>,
    req: DaemonRequest,
) -> Result<Value, AppError> {
    match req {
        DaemonRequest::Inspect {
            workspace,
            target,
            context_lines,
            timeout_ms,
            allow_workspace_bins,
        } => serialize_envelope(
            execute_inspect(
                &state.pool,
                Path::new(&workspace),
                &target,
                context_lines,
                timeout_ms,
                allow_workspace_bins,
            )
            .await?,
        ),
        DaemonRequest::Impact {
            workspace,
            target,
            limit,
            timeout_ms,
            allow_workspace_bins,
        } => serialize_envelope(
            execute_impact(
                &state.pool,
                Path::new(&workspace),
                &target,
                limit,
                timeout_ms,
                allow_workspace_bins,
            )
            .await?,
        ),
        other => dispatch_check_or_rename(state, other).await,
    }
}

async fn dispatch_check_or_rename(
    state: &Arc<DaemonState>,
    req: DaemonRequest,
) -> Result<Value, AppError> {
    match req {
        DaemonRequest::Check {
            workspace,
            files,
            delta,
            workspace_mode,
            dependents,
            wait_ms,
            max_items,
            session_id,
            quiet_when_clean,
            allow_workspace_bins,
        } => serialize_envelope(
            execute_check(
                &state.pool,
                &state.ledger,
                Path::new(&workspace),
                CheckOptions {
                    files,
                    delta,
                    workspace_mode,
                    dependents,
                    wait_ms,
                    max_items,
                    session_id,
                    quiet_when_clean,
                    allow_workspace_bins,
                },
            )
            .await?,
        ),
        DaemonRequest::Rename {
            workspace,
            target,
            new_name,
            apply,
            force,
            timeout_ms,
            forbid_globs,
            expected_plan_hash,
            allow_workspace_bins,
        } => serialize_envelope(
            execute_rename(
                &state.pool,
                Path::new(&workspace),
                &target,
                &new_name,
                RenameOptions {
                    apply,
                    force,
                    timeout_ms,
                    forbid_globs,
                    expected_plan_hash,
                    allow_workspace_bins,
                },
            )
            .await?,
        ),
        _ => unreachable!(),
    }
}

fn serialize_envelope<T: serde::Serialize>(val: T) -> Result<Value, AppError> {
    serde_json::to_value(val)
        .map_err(|e| AppError::backend(format!("Serialization error: {e}"), None))
}

async fn dispatch_reset_baseline(
    state: &DaemonState,
    session_id: Option<&str>,
    workspace: Option<&str>,
    files: &[String],
) -> Result<Value, AppError> {
    let started = Instant::now();
    let sid = normalize_session_id(session_id);
    let ws_root = match workspace {
        Some(w) => Some(resolve_workspace_root(Path::new(w))?),
        None => None,
    };
    let resolved_files = match (&ws_root, files.is_empty()) {
        (Some(root), false) => {
            let mut out = Vec::with_capacity(files.len());
            for raw in files {
                match resolve_in_workspace(root, Path::new(raw), false) {
                    Ok(p) => out.push(p),
                    Err(e) if e.category == "not_found" => {
                        let fallback =
                            lexical_in_workspace(root, Path::new(raw)).ok_or_else(|| {
                                AppError::refused(
                                    format!(
                                        "Path `{raw}` escapes workspace root `{}`.",
                                        root.display()
                                    ),
                                    None,
                                )
                            })?;
                        out.push(fallback);
                    }
                    Err(e) => return Err(e),
                }
            }
            Some(out)
        }
        _ => None,
    };
    let cleared_entries = state.ledger.lock().await.clear_session(
        &sid,
        ws_root.as_deref(),
        resolved_files.as_deref(),
    );
    let mut env = ResponseEnvelope::new(
        "check.reset_baseline",
        ws_root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        ResetBaselineData {
            session_id: sid,
            cleared_entries,
        },
    );
    env.backend = Some("daemon".into());
    serialize_envelope(env)
}

async fn dispatch_status(state: &DaemonState) -> Result<Value, AppError> {
    let workers = state.pool.list_summaries().await;
    serialize_envelope(DaemonStatusData {
        running: true,
        pid: Some(std::process::id()),
        endpoint: state.endpoint.clone(),
        log_path: state.log_path.display().to_string(),
        workers,
    })
}

async fn dispatch_warm(
    state: &DaemonState,
    workspace: &str,
    language: Option<crate::protocol::Language>,
    allow_workspace_bins: bool,
) -> Result<Value, AppError> {
    let root = resolve_workspace_root(Path::new(workspace))?;
    let root_for_scan = root.clone();
    let targets =
        tokio::task::spawn_blocking(move || resolve_warm_targets(&root_for_scan, language))
            .await
            .map_err(|e| AppError::backend(format!("Warm language probe failed: {e}"), None))?;
    let mut started = Vec::new();
    let mut skipped = Vec::new();
    for (lang, lang_root) in targets {
        match state
            .pool
            .warm_worker(&root, &lang_root, lang, allow_workspace_bins)
            .await?
        {
            Some(backend) => {
                started.push(json!({ "language": lang.as_str(), "backend": backend }));
            }
            None => skipped.push(lang.as_str().to_string()),
        }
    }
    Ok(json!({
        "workspace": root.display().to_string(),
        "started": started,
        "skipped_missing_lsp": skipped,
    }))
}

async fn dispatch_reload(
    state: &DaemonState,
    workspace: Option<&str>,
    language: Option<crate::protocol::Language>,
) -> Result<Value, AppError> {
    let ws_root = match workspace {
        Some(w) => Some(resolve_workspace_root(Path::new(w))?),
        None => None,
    };
    let count = state.pool.reload(ws_root.as_deref(), language).await?;
    if let Some(root) = &ws_root {
        state.ledger.lock().await.clear_workspace(root, language);
    } else {
        *state.ledger.lock().await = DiagnosticsLedger::default();
    }
    Ok(json!({ "reloaded_workers": count }))
}

fn acquire_daemon_lock(path: &Path) -> Result<Option<File>, AppError> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(AppError::refused(
            format!("Refusing symlinked daemon lock file `{}`.", path.display()),
            None,
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| {
            AppError::daemon(
                "daemon_lock",
                format!("Failed opening daemon lock `{}`: {e}", path.display()),
                false,
                None,
            )
        })?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(AppError::daemon(
            "daemon_lock",
            format!("Failed locking `{}`: {e}", path.display()),
            false,
            None,
        )),
    }
}
