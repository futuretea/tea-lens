use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use interprocess::local_socket::tokio::Stream;
use interprocess::local_socket::tokio::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::error::{AppError, JsonErrorBody};
use crate::lsp::backends::ensure_secure_state_dir;
use crate::protocol::Language;
use crate::workspace::sha256_hex;

pub const MAX_IPC_LINE_BYTES: usize = 32 * 1024 * 1024;

const fn default_outline_max_items() -> usize {
    60
}

const fn default_outline_max_files() -> usize {
    40
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Status,
    Stop,
    Warm {
        workspace: String,
        language: Option<Language>,
        #[serde(default)]
        allow_workspace_bins: bool,
    },
    Reload {
        workspace: Option<String>,
        language: Option<Language>,
    },
    Outline {
        workspace: String,
        path: String,
        #[serde(default)]
        exported: bool,
        #[serde(default = "default_outline_max_items")]
        max_items: usize,
        #[serde(default = "default_outline_max_files")]
        max_files: usize,
    },
    ResetBaseline {
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        workspace: Option<String>,
        #[serde(default)]
        files: Vec<String>,
    },
    Inspect {
        workspace: String,
        target: String,
        context_lines: usize,
        timeout_ms: u64,
        #[serde(default)]
        allow_workspace_bins: bool,
    },
    Impact {
        workspace: String,
        target: String,
        limit: usize,
        timeout_ms: u64,
        #[serde(default)]
        allow_workspace_bins: bool,
    },
    Check {
        workspace: String,
        files: Vec<String>,
        delta: bool,
        workspace_mode: bool,
        dependents: bool,
        wait_ms: u64,
        max_items: usize,
        #[serde(default)]
        session_id: Option<String>,
        #[serde(default)]
        quiet_when_clean: bool,
        #[serde(default)]
        allow_workspace_bins: bool,
    },
    Rename {
        workspace: String,
        target: String,
        new_name: String,
        apply: bool,
        force: bool,
        timeout_ms: u64,
        #[serde(default)]
        forbid_globs: Vec<String>,
        #[serde(default)]
        expected_plan_hash: Option<String>,
        #[serde(default)]
        allow_workspace_bins: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonErrorBody>,
}

impl DaemonResponse {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn err(err: &AppError) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(err.to_json_envelope().error),
        }
    }
}

pub fn socket_endpoint(state_dir: &Path) -> String {
    #[cfg(windows)]
    {
        let hash = sha256_hex(state_dir.to_string_lossy().as_bytes());
        format!(r"\\.\pipe\tea-lens-{}", &hash[..16])
    }
    #[cfg(not(windows))]
    {
        let path = state_dir.join("daemon.sock");
        // macOS sun_path limit is 104 bytes; fall back to a UID-scoped 0700 subdir if state_dir is very long.
        let s = path.to_string_lossy().into_owned();
        if s.len() < 96 {
            s
        } else {
            let hash = sha256_hex(state_dir.to_string_lossy().as_bytes());
            let uid = crate::sys_unix::current_euid();
            let dir = std::env::temp_dir().join(format!("tea-lens-{uid}-{}", &hash[..12]));
            dir.join("d.sock").to_string_lossy().into_owned()
        }
    }
}

/// Ensure the parent directory of `endpoint` exists with 0700 permissions and matching UID.
pub fn ensure_endpoint_parent_dir(endpoint: &str) -> Result<(), AppError> {
    #[cfg(not(windows))]
    {
        if let Some(parent) = Path::new(endpoint).parent() {
            ensure_secure_state_dir(parent)?;
        }
    }
    #[cfg(windows)]
    {
        let _ = endpoint;
    }
    Ok(())
}

/// Verify parent directory and (if present) socket file ownership, mode (`0600`), and non-symlink status
/// before connecting on Unix, preventing local multi-user IPC hijacking.
pub fn verify_socket_endpoint_security(endpoint: &str) -> Result<(), AppError> {
    ensure_endpoint_parent_dir(endpoint)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
        let p = Path::new(endpoint);
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return Err(AppError::refused(
                    format!("Refusing to connect to symlinked socket `{endpoint}`."),
                    None,
                ));
            }
            if !meta.file_type().is_socket() {
                return Err(AppError::refused(
                    format!("IPC endpoint `{endpoint}` is not a Unix domain socket."),
                    None,
                ));
            }
            let euid = crate::sys_unix::current_euid();
            if meta.uid() != euid {
                return Err(AppError::refused(
                    format!(
                        "Refusing IPC socket `{endpoint}` owned by uid {} (expected {euid}).",
                        meta.uid()
                    ),
                    None,
                ));
            }
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(AppError::refused(
                    format!("Refusing IPC socket `{endpoint}` with permissive mode {mode:o}."),
                    None,
                ));
            }
        }
    }
    Ok(())
}

/// Tighten a newly bound Unix domain socket to owner-only `0600` after verifying non-symlink socket type.
pub fn secure_bound_socket(endpoint: &str) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let p = Path::new(endpoint);
        let meta = fs::symlink_metadata(p).map_err(|e| {
            AppError::daemon(
                "ipc_bind",
                format!("Cannot stat bound socket `{endpoint}`: {e}"),
                false,
                None,
            )
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(AppError::refused(
                format!("Bound IPC endpoint `{endpoint}` is not a safe Unix socket."),
                None,
            ));
        }
        fs::set_permissions(p, fs::Permissions::from_mode(0o600)).map_err(|e| {
            let _ = fs::remove_file(p);
            AppError::daemon(
                "ipc_bind",
                format!("Failed setting 0600 permissions on `{endpoint}`: {e}"),
                false,
                None,
            )
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = endpoint;
    }
    Ok(())
}

/// Remove a stale owner-verified Unix socket file (refusing symlinks, foreign owners, and non-sockets).
pub fn cleanup_stale_socket(endpoint: &str) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let p = Path::new(endpoint);
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.file_type().is_symlink() {
                return Err(AppError::refused(
                    format!("Refusing symlinked socket path `{endpoint}`."),
                    None,
                ));
            }
            let euid = crate::sys_unix::current_euid();
            if meta.uid() != euid {
                return Err(AppError::refused(
                    format!("Refusing socket `{endpoint}` owned by uid {}.", meta.uid()),
                    None,
                ));
            }
            if meta.file_type().is_socket() {
                let _ = fs::remove_file(p);
            } else {
                return Err(AppError::refused(
                    format!("Refusing to unlink non-socket file at `{endpoint}`."),
                    None,
                ));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = endpoint;
    }
    Ok(())
}

pub fn daemon_log_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.log")
}

pub fn daemon_pid_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.pid")
}

pub fn daemon_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("daemon.lock")
}

pub fn write_pid_file(path: &Path) -> Result<(), AppError> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(AppError::refused(
            format!("Refusing symlinked PID file `{}`.", path.display()),
            None,
        ));
    }
    fs::write(path, format!("{}\n", std::process::id())).map_err(|e| {
        AppError::backend(
            format!("Failed writing PID file `{}`: {e}", path.display()),
            None,
        )
    })
}

pub fn to_socket_name(endpoint: &str) -> io::Result<interprocess::local_socket::Name<'static>> {
    #[cfg(windows)]
    {
        use interprocess::local_socket::{GenericNamespaced, ToNsName};
        let clean = endpoint.strip_prefix(r"\\.\pipe\").unwrap_or(endpoint);
        clean.to_string().to_ns_name::<GenericNamespaced>()
    }
    #[cfg(not(windows))]
    {
        use interprocess::local_socket::{GenericFilePath, ToFsName};
        endpoint.to_string().to_fs_name::<GenericFilePath>()
    }
}

pub async fn send_ipc_request(
    endpoint: &str,
    req: &DaemonRequest,
    timeout: Duration,
) -> Result<Value, AppError> {
    verify_socket_endpoint_security(endpoint)?;
    let stream = connect_ipc_stream(endpoint).await?;
    let mut line = serde_json::to_string(req)
        .map_err(|e| AppError::backend(format!("Failed to serialize daemon request: {e}"), None))?;
    line.push('\n');

    let (read_half, mut write_half) = tokio::io::split(stream);
    write_half.write_all(line.as_bytes()).await.map_err(|e| {
        AppError::daemon(
            "ipc_write",
            format!("Failed writing to daemon IPC: {e}"),
            true,
            None,
        )
    })?;
    write_half.flush().await.ok();

    read_ipc_response(read_half, timeout).await
}

async fn connect_ipc_stream(endpoint: &str) -> Result<Stream, AppError> {
    let name = to_socket_name(endpoint).map_err(|e| {
        AppError::daemon(
            "ipc_name",
            format!("Invalid IPC endpoint `{endpoint}`: {e}"),
            false,
            None,
        )
    })?;
    tokio::time::timeout(Duration::from_secs(2), Stream::connect(name))
        .await
        .map_err(|_| {
            AppError::daemon(
                "ipc_connect_timeout",
                "Timed out connecting to tea-lens daemon.",
                true,
                None,
            )
        })?
        .map_err(|e| {
            AppError::daemon(
                "ipc_connect",
                format!("Cannot connect to tea-lens daemon: {e}"),
                true,
                None,
            )
        })
}

async fn read_ipc_response<R: tokio::io::AsyncRead + Unpin>(
    read_half: R,
    timeout: Duration,
) -> Result<Value, AppError> {
    let mut reader = BufReader::new(read_half.take((MAX_IPC_LINE_BYTES + 1) as u64));
    let mut resp_line = String::new();
    let n = tokio::time::timeout(timeout, reader.read_line(&mut resp_line))
        .await
        .map_err(|_| {
            AppError::daemon(
                "ipc_timeout",
                "Timed out waiting for tea-lens daemon response.",
                true,
                None,
            )
        })?
        .map_err(|e| {
            AppError::daemon(
                "ipc_read",
                format!("Failed reading daemon response: {e}"),
                true,
                None,
            )
        })?;
    if n == 0 {
        return Err(AppError::daemon(
            "ipc_eof",
            "tea-lens daemon closed connection before responding.",
            true,
            None,
        ));
    }
    if resp_line.len() > MAX_IPC_LINE_BYTES {
        return Err(AppError::daemon(
            "ipc_too_large",
            format!("Daemon response exceeded {MAX_IPC_LINE_BYTES} byte cap."),
            false,
            None,
        ));
    }

    let resp: DaemonResponse = serde_json::from_str(resp_line.trim()).map_err(|e| {
        AppError::daemon(
            "ipc_decode",
            format!("Malformed JSON from daemon: {e}"),
            false,
            None,
        )
    })?;
    if resp.ok {
        Ok(resp.data.unwrap_or(Value::Null))
    } else if let Some(body) = resp.error {
        Err(AppError::from_json_body(body))
    } else {
        Err(AppError::daemon(
            "ipc_error",
            "Unknown daemon error.",
            false,
            None,
        ))
    }
}

/// Check if the daemon is currently reachable without starting it.
pub async fn is_daemon_running(state_dir: &Path) -> bool {
    let endpoint = socket_endpoint(state_dir);
    send_ipc_request(&endpoint, &DaemonRequest::Ping, Duration::from_millis(600))
        .await
        .is_ok()
}

/// Send a request to the daemon, lazily starting a detached daemon if it is not running yet.
pub async fn request_with_autostart(
    state_dir: &Path,
    req: &DaemonRequest,
    timeout: Duration,
) -> Result<Value, AppError> {
    ensure_secure_state_dir(state_dir)?;
    let endpoint = socket_endpoint(state_dir);
    verify_socket_endpoint_security(&endpoint)?;

    match send_ipc_request(&endpoint, req, timeout).await {
        Ok(val) => return Ok(val),
        Err(err)
            if matches!(
                err.category.as_str(),
                "ipc_connect" | "ipc_connect_timeout" | "ipc_eof"
            ) => {}
        Err(err) => return Err(err),
    }

    let _lock_guard = spawn_detached_daemon(state_dir)?;

    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut delay = Duration::from_millis(25);
    loop {
        if send_ipc_request(&endpoint, &DaemonRequest::Ping, Duration::from_millis(400))
            .await
            .is_ok()
        {
            break;
        }
        if tokio::time::Instant::now() >= ready_deadline {
            return Err(AppError::daemon(
                "daemon_start_timeout",
                format!(
                    "tea-lens daemon failed to start within 5s. Check `{}`.",
                    daemon_log_path(state_dir).display()
                ),
                true,
                None,
            ));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(200));
    }

    drop(_lock_guard);
    send_ipc_request(&endpoint, req, timeout).await
}

struct StartLockGuard {
    path: PathBuf,
}

impl Drop for StartLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn spawn_detached_daemon(state_dir: &Path) -> Result<Option<StartLockGuard>, AppError> {
    // Use an atomic startup lockfile so concurrent CLI invocations don't double-spawn.
    let lock_path = state_dir.join("daemon.start.lock");
    if let Ok(meta) = fs::symlink_metadata(&lock_path)
        && meta.file_type().is_symlink()
    {
        return Err(AppError::refused(
            format!(
                "Refusing symlinked daemon lockfile `{}`",
                lock_path.display()
            ),
            None,
        ));
    }

    let acquired = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(_) => true,
        Err(_) => {
            if let Ok(meta) = fs::symlink_metadata(&lock_path)
                && !meta.file_type().is_symlink()
                && meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|e| e > Duration::from_secs(10))
            {
                let _ = fs::remove_file(&lock_path);
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                    .is_ok()
            } else {
                false
            }
        }
    };
    if !acquired {
        return Ok(None);
    }
    let guard = StartLockGuard { path: lock_path };

    let exe = std::env::current_exe().map_err(|e| {
        AppError::backend(format!("Cannot locate current tea-lens binary: {e}"), None)
    })?;

    let mut cmd = Command::new(exe);
    cmd.args(["daemon", "__serve"])
        .env("TEA_LENS_HOME", state_dir)
        .env_remove("TEA_LENS_ALLOW_WORKSPACE_BINS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    crate::sys_unix::configure_detached_session(&mut cmd);

    #[cfg(windows)]
    crate::sys_unix::configure_detached_windows(&mut cmd);

    cmd.spawn().map_err(|e| {
        AppError::daemon(
            "daemon_spawn",
            format!("Failed to spawn tea-lens daemon: {e}"),
            false,
            None,
        )
    })?;
    Ok(Some(guard))
}
