use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::daemon::ipc::{
    DaemonRequest, daemon_log_path, request_with_autostart, send_ipc_request, socket_endpoint,
};
use crate::error::{AppError, sanitize_inline, sanitize_line_preserve_indent};
use crate::lsp::backends::resolve_state_dir;
use crate::protocol::{
    Confidence, DaemonEndpointData, DaemonStatusData, Language, ResponseEnvelope,
};

const LANG_ALIASES: &[(&str, Language)] = &[
    ("go", Language::Go),
    ("golang", Language::Go),
    ("ts", Language::TypeScript),
    ("typescript", Language::TypeScript),
    ("js", Language::TypeScript),
    ("javascript", Language::TypeScript),
    ("rs", Language::Rust),
    ("rust", Language::Rust),
    ("py", Language::Python),
    ("python", Language::Python),
    ("java", Language::Java),
    ("kt", Language::Kotlin),
    ("kotlin", Language::Kotlin),
    ("scala", Language::Scala),
    ("swift", Language::Swift),
    ("php", Language::Php),
    ("rb", Language::Ruby),
    ("ruby", Language::Ruby),
    ("cs", Language::CSharp),
    ("c#", Language::CSharp),
    ("csharp", Language::CSharp),
    ("c", Language::Cpp),
    ("cpp", Language::Cpp),
    ("c++", Language::Cpp),
    ("cxx", Language::Cpp),
    ("lua", Language::Lua),
];

pub fn parse_language_arg(raw: &str) -> Result<Language, AppError> {
    let lower = raw.trim().to_ascii_lowercase();
    LANG_ALIASES
        .iter()
        .find_map(|&(alias, lang)| (alias == lower).then_some(lang))
        .ok_or_else(|| {
            AppError::usage(
                format!(
                    "Unsupported language `{lower}`. Expected one of: go, ts, rust, python, java, kotlin, scala, swift, php, ruby, csharp, c, cpp, lua."
                ),
                None,
            )
        })
}

/// Resolve `state_dir` and IPC `endpoint` read-only without starting or contacting the daemon.
pub fn run_daemon_endpoint(cwd: &Path) -> ResponseEnvelope<DaemonEndpointData> {
    let started = Instant::now();
    let state_dir = resolve_state_dir();
    let endpoint = socket_endpoint(&state_dir);
    let mut env = ResponseEnvelope::new(
        "daemon.endpoint",
        cwd.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        DaemonEndpointData {
            state_dir: state_dir.display().to_string(),
            endpoint,
        },
    );
    env.backend = Some("daemon".into());
    env
}

pub fn format_daemon_endpoint_human(env: &ResponseEnvelope<DaemonEndpointData>) -> String {
    format!(
        "endpoint: {}\nstate_dir: {}\n",
        sanitize_inline(&env.data.endpoint),
        sanitize_inline(&env.data.state_dir)
    )
}

pub fn format_daemon_logs_text(env: &ResponseEnvelope<Value>) -> String {
    let mut text = String::new();
    if let Some(arr) = env.data.get("lines").and_then(Value::as_array) {
        for line in arr {
            if let Some(s) = line.as_str() {
                text.push_str(&sanitize_line_preserve_indent(s));
                text.push('\n');
            }
        }
    }
    if text.is_empty() {
        text.push_str("(no daemon logs yet)\n");
    }
    text
}

pub async fn run_daemon_status(cwd: &Path) -> Result<ResponseEnvelope<DaemonStatusData>, AppError> {
    let started = Instant::now();
    let state_dir = resolve_state_dir();
    let endpoint = socket_endpoint(&state_dir);
    let log_path = daemon_log_path(&state_dir).display().to_string();

    let data =
        match send_ipc_request(&endpoint, &DaemonRequest::Status, Duration::from_secs(2)).await {
            Ok(val) => serde_json::from_value::<DaemonStatusData>(val).map_err(|e| {
                AppError::daemon(
                    "ipc_decode",
                    format!("Invalid status payload: {e}"),
                    false,
                    None,
                )
            })?,
            Err(_) => DaemonStatusData {
                running: false,
                pid: None,
                endpoint,
                log_path,
                workers: Vec::new(),
            },
        };

    let mut env = ResponseEnvelope::new(
        "daemon.status",
        cwd.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        data,
    );
    env.backend = Some("daemon".into());
    Ok(env)
}

pub async fn run_daemon_warm(
    cwd: &Path,
    language: Option<Language>,
    allow_workspace_bins: bool,
) -> Result<ResponseEnvelope<Value>, AppError> {
    let started = Instant::now();
    let state_dir = resolve_state_dir();
    let val = request_with_autostart(
        &state_dir,
        &DaemonRequest::Warm {
            workspace: cwd.display().to_string(),
            language,
            allow_workspace_bins,
        },
        Duration::from_secs(30),
    )
    .await?;

    let mut env = ResponseEnvelope::new(
        "daemon.warm",
        cwd.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        val,
    );
    env.backend = Some("daemon".into());
    Ok(env)
}

pub async fn run_daemon_reload(
    cwd: &Path,
    all: bool,
    language: Option<Language>,
) -> Result<ResponseEnvelope<Value>, AppError> {
    let started = Instant::now();
    let state_dir = resolve_state_dir();
    let endpoint = socket_endpoint(&state_dir);

    let val = match send_ipc_request(
        &endpoint,
        &DaemonRequest::Reload {
            workspace: if all {
                None
            } else {
                Some(cwd.display().to_string())
            },
            language,
        },
        Duration::from_secs(10),
    )
    .await
    {
        Ok(v) => v,
        Err(err) if err.category == "ipc_connect" || err.category == "ipc_connect_timeout" => {
            json!({ "reloaded_workers": 0, "daemon_running": false })
        }
        Err(err) => return Err(err),
    };

    let mut env = ResponseEnvelope::new(
        "daemon.reload",
        cwd.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        val,
    );
    env.backend = Some("daemon".into());
    Ok(env)
}

pub async fn run_daemon_stop(cwd: &Path) -> Result<ResponseEnvelope<Value>, AppError> {
    let started = Instant::now();
    let state_dir = resolve_state_dir();
    let endpoint = socket_endpoint(&state_dir);

    let stopped = match send_ipc_request(&endpoint, &DaemonRequest::Stop, Duration::from_secs(5))
        .await
    {
        Ok(_) => true,
        Err(err) if err.category == "ipc_connect" || err.category == "ipc_connect_timeout" => false,
        Err(err) => return Err(err),
    };

    let mut env = ResponseEnvelope::new(
        "daemon.stop",
        cwd.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        json!({ "stopped": stopped }),
    );
    env.backend = Some("daemon".into());
    Ok(env)
}

const MAX_DAEMON_LOG_TAIL_BYTES: u64 = 512 * 1024;

fn read_log_tail_bounded(path: &Path, max_bytes: u64) -> String {
    let Ok(meta) = std::fs::metadata(path) else {
        return String::new();
    };
    if !meta.is_file() {
        return String::new();
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(fd_meta) = file.metadata() else {
        return String::new();
    };
    if !fd_meta.is_file() {
        return String::new();
    }
    let seek_pos = fd_meta.len().saturating_sub(max_bytes);
    if seek_pos > 0 && file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if file.take(max_bytes).read_to_end(&mut buf).is_err() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    if seek_pos > 0 {
        // Drop the leading partial line cut mid-line by seeking past offset 0.
        match text.find('\n') {
            Some(idx) => text[idx + 1..].to_string(),
            None => text.into_owned(),
        }
    } else {
        text.into_owned()
    }
}

pub fn run_daemon_logs(cwd: &Path, lines: usize) -> Result<ResponseEnvelope<Value>, AppError> {
    let started = Instant::now();
    let state_dir = resolve_state_dir();
    let log_path = daemon_log_path(&state_dir);
    let content = read_log_tail_bounded(&log_path, MAX_DAEMON_LOG_TAIL_BYTES);
    let all_lines: Vec<&str> = content.lines().collect();
    let start = all_lines.len().saturating_sub(lines.clamp(1, 500));
    let tail: Vec<String> = all_lines[start..]
        .iter()
        .map(|s| sanitize_line_preserve_indent(s))
        .collect();

    let mut env = ResponseEnvelope::new(
        "daemon.logs",
        cwd.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        json!({
            "log_path": log_path.display().to_string(),
            "lines": tail,
        }),
    );
    env.backend = Some("daemon".into());
    Ok(env)
}

pub fn format_daemon_status_human(env: &ResponseEnvelope<DaemonStatusData>) -> String {
    let d = &env.data;
    let mut out = String::new();
    out.push_str(&format!(
        "tea-lens daemon: {}{}\n",
        if d.running { "running" } else { "stopped" },
        d.pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
    ));
    out.push_str(&format!("  endpoint: {}\n", d.endpoint));
    out.push_str(&format!("  log:      {}\n", d.log_path));
    if d.workers.is_empty() {
        out.push_str("  workers:  (none)\n");
    } else {
        out.push_str(&format!("  workers ({}):\n", d.workers.len()));
        for w in &d.workers {
            out.push_str(&format!(
                "    [{}] {} ({}) root={} docs={} idle={}s\n",
                w.state, w.language, w.backend, w.workspace, w.opened_docs, w.idle_secs
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_log_tail_bounded_handles_oversized_logs_and_drops_partial_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("daemon.log");
        let mut body = String::new();
        for i in 0..200 {
            body.push_str(&format!("line-{i:04}: payload\n"));
        }
        std::fs::write(&log_path, &body).unwrap();

        let tail = read_log_tail_bounded(&log_path, 128);
        let lines: Vec<&str> = tail.lines().collect();
        assert!(!lines.is_empty());
        assert_eq!(lines.last().copied(), Some("line-0199: payload"));
        assert!(
            lines.iter().all(|l| l.starts_with("line-")),
            "partial leading line after seek must be stripped: {lines:?}"
        );
    }
}
