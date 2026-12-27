use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use serde::de::DeserializeOwned;
use serde_json::Value;

use tea_lens::cli::{Cli, Command, DaemonAction};
use tea_lens::commands::check::{execute_workspace_check, format_check_human};
use tea_lens::commands::daemon::{
    format_daemon_status_human, parse_language_arg, run_daemon_logs, run_daemon_reload,
    run_daemon_status, run_daemon_stop, run_daemon_warm,
};
use tea_lens::commands::doctor::{format_doctor_human, run_doctor};
use tea_lens::commands::impact::format_impact_human;
use tea_lens::commands::inspect::format_inspect_human;
use tea_lens::commands::outline::{OutlineOptions, format_outline_human, run_outline};
use tea_lens::commands::rename::format_rename_human;
use tea_lens::daemon::ipc::{DaemonRequest, is_daemon_running, request_with_autostart};
use tea_lens::daemon::server::run_daemon_server;
use tea_lens::error::{AppError, ExitStatus, sanitize_line_preserve_indent};
use tea_lens::lsp::backends::resolve_state_dir;
use tea_lens::protocol::{
    CheckData, Confidence, ImpactData, InspectData, RenameData, ResponseEnvelope,
};
use tea_lens::workspace::resolve_workspace_root;

fn decode_envelope<T: DeserializeOwned>(val: Value) -> Result<ResponseEnvelope<T>, AppError> {
    serde_json::from_value(val).map_err(|e| {
        AppError::daemon(
            "ipc_decode",
            format!("Failed decoding daemon response: {e}"),
            false,
            None,
        )
    })
}

async fn run(cli: Cli) -> Result<ExitStatus, AppError> {
    if let Command::Daemon {
        action: DaemonAction::Serve,
    } = cli.command
    {
        run_daemon_server(resolve_state_dir()).await?;
        return Ok(ExitStatus::Success);
    }

    let cwd = match &cli.root {
        Some(w) => PathBuf::from(w),
        None => env::current_dir().map_err(|e| {
            AppError::backend(format!("Failed to determine current directory: {e}"), None)
        })?,
    };
    let state_dir = resolve_state_dir();
    let json = cli.json;

    match cli.command {
        Command::Outline {
            path,
            exported,
            max_items,
            max_files,
        } => run_outline_cli(&cwd, json, path, exported, max_items, max_files),
        Command::Doctor => run_doctor_cli(&state_dir, &cwd, json).await,
        Command::Inspect {
            target,
            context_lines,
            timeout_ms,
        } => run_inspect_cli(&state_dir, &cwd, json, target, context_lines, timeout_ms).await,
        Command::Impact {
            target,
            limit,
            timeout_ms,
        } => run_impact_cli(&state_dir, &cwd, json, target, limit, timeout_ms).await,
        Command::Check {
            files,
            delta,
            dependents,
            workspace,
            wait_ms,
            max_items,
            fail_on_error,
        } => {
            run_check_cli(
                &state_dir,
                &cwd,
                json,
                files,
                delta,
                dependents,
                workspace,
                wait_ms,
                max_items,
                fail_on_error,
            )
            .await
        }
        Command::Rename {
            target,
            new_name,
            apply,
            force,
            timeout_ms,
        } => {
            run_rename_cli(
                &state_dir, &cwd, json, target, new_name, apply, force, timeout_ms,
            )
            .await
        }
        Command::Daemon { action } => run_daemon_cli(&cwd, json, action).await,
    }
}

fn run_outline_cli(
    cwd: &std::path::Path,
    json: bool,
    path: String,
    exported: bool,
    max_items: usize,
    max_files: usize,
) -> Result<ExitStatus, AppError> {
    let env = run_outline(
        cwd,
        OutlineOptions {
            path,
            exported_only: exported,
            max_items_per_file: max_items,
            max_files,
        },
    )?;
    print_output(json, &env, format_outline_human(&env));
    Ok(ExitStatus::Success)
}

async fn run_doctor_cli(
    state_dir: &std::path::Path,
    cwd: &std::path::Path,
    json: bool,
) -> Result<ExitStatus, AppError> {
    let running = is_daemon_running(state_dir).await;
    let env = run_doctor(cwd, running)?;
    print_output(json, &env, format_doctor_human(&env));
    Ok(ExitStatus::Success)
}

async fn run_inspect_cli(
    state_dir: &std::path::Path,
    cwd: &std::path::Path,
    json: bool,
    target: String,
    context_lines: usize,
    timeout_ms: u64,
) -> Result<ExitStatus, AppError> {
    let ipc_timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000) + 10_000);
    let raw = request_with_autostart(
        state_dir,
        &DaemonRequest::Inspect {
            workspace: cwd.display().to_string(),
            target,
            context_lines,
            timeout_ms,
        },
        ipc_timeout,
    )
    .await?;
    let env: ResponseEnvelope<InspectData> = decode_envelope(raw)?;
    print_output(json, &env, format_inspect_human(&env));
    Ok(ExitStatus::Success)
}

async fn run_impact_cli(
    state_dir: &std::path::Path,
    cwd: &std::path::Path,
    json: bool,
    target: String,
    limit: usize,
    timeout_ms: u64,
) -> Result<ExitStatus, AppError> {
    let ipc_timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000) + 10_000);
    let raw = request_with_autostart(
        state_dir,
        &DaemonRequest::Impact {
            workspace: cwd.display().to_string(),
            target,
            limit,
            timeout_ms,
        },
        ipc_timeout,
    )
    .await?;
    let env: ResponseEnvelope<ImpactData> = decode_envelope(raw)?;
    print_output(json, &env, format_impact_human(&env));
    Ok(ExitStatus::Success)
}

#[allow(clippy::too_many_arguments)]
async fn run_check_cli(
    state_dir: &std::path::Path,
    cwd: &std::path::Path,
    json: bool,
    files: Vec<String>,
    delta: bool,
    dependents: bool,
    workspace: bool,
    wait_ms: Option<u64>,
    max_items: usize,
    fail_on_error: bool,
) -> Result<ExitStatus, AppError> {
    let env: ResponseEnvelope<CheckData> = if workspace {
        let effective_wait = wait_ms.unwrap_or(60_000);
        let ws_root = resolve_workspace_root(cwd)?;
        execute_workspace_check(&ws_root, effective_wait).await?
    } else {
        let effective_wait = wait_ms.unwrap_or(1200);
        let ipc_timeout = Duration::from_millis(effective_wait.clamp(100, 30_000) + 15_000);
        let raw = request_with_autostart(
            state_dir,
            &DaemonRequest::Check {
                workspace: cwd.display().to_string(),
                files,
                delta,
                workspace_mode: false,
                dependents,
                wait_ms: effective_wait,
                max_items,
            },
            ipc_timeout,
        )
        .await?;
        decode_envelope(raw)?
    };
    let has_errors = env.data.error_count > 0 || env.data.compiler_sections.iter().any(|s| !s.ok);
    let missing_required_backend = if workspace {
        env.data.compiler_sections.is_empty() || env.confidence == Confidence::Textual
    } else {
        env.confidence == Confidence::Textual
    };
    print_output(json, &env, format_check_human(&env));
    if fail_on_error && (has_errors || missing_required_backend) {
        Ok(ExitStatus::CheckOrBackend)
    } else {
        Ok(ExitStatus::Success)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_rename_cli(
    state_dir: &std::path::Path,
    cwd: &std::path::Path,
    json: bool,
    target: String,
    new_name: String,
    apply: bool,
    force: bool,
    timeout_ms: u64,
) -> Result<ExitStatus, AppError> {
    let ipc_timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000) + 10_000);
    let raw = request_with_autostart(
        state_dir,
        &DaemonRequest::Rename {
            workspace: cwd.display().to_string(),
            target,
            new_name,
            apply,
            force,
            timeout_ms,
        },
        ipc_timeout,
    )
    .await?;
    let env: ResponseEnvelope<RenameData> = decode_envelope(raw)?;
    print_output(json, &env, format_rename_human(&env));
    Ok(ExitStatus::Success)
}

async fn run_daemon_cli(
    cwd: &std::path::Path,
    json: bool,
    action: DaemonAction,
) -> Result<ExitStatus, AppError> {
    match action {
        DaemonAction::Status => {
            let env = run_daemon_status(cwd).await?;
            print_output(json, &env, format_daemon_status_human(&env));
        }
        DaemonAction::Warm { language } => {
            let lang = language.as_deref().map(parse_language_arg).transpose()?;
            let env = run_daemon_warm(cwd, lang).await?;
            let human = format!(
                "daemon warm ({}): {}\n",
                env.workspace,
                serde_json::to_string(&env.data).unwrap_or_default()
            );
            print_output(json, &env, human);
        }
        DaemonAction::Reload { all, language } => {
            let lang = language.as_deref().map(parse_language_arg).transpose()?;
            let env = run_daemon_reload(cwd, all, lang).await?;
            let human = format!(
                "daemon reload: {}\n",
                serde_json::to_string(&env.data).unwrap_or_default()
            );
            print_output(json, &env, human);
        }
        DaemonAction::Stop => {
            let env = run_daemon_stop(cwd).await?;
            let stopped = env
                .data
                .get("stopped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let human = if stopped {
                "tea-lens daemon stopped.\n".into()
            } else {
                "tea-lens daemon was not running.\n".into()
            };
            print_output(json, &env, human);
        }
        DaemonAction::Logs { lines } => {
            let env = run_daemon_logs(cwd, lines)?;
            let mut human = String::new();
            if let Some(arr) = env.data.get("lines").and_then(Value::as_array) {
                for line in arr {
                    if let Some(s) = line.as_str() {
                        human.push_str(s);
                        human.push('\n');
                    }
                }
            }
            if human.is_empty() {
                human.push_str("(no daemon logs yet)\n");
            }
            print_output(json, &env, human);
        }
        DaemonAction::Serve => unreachable!(),
    }
    Ok(ExitStatus::Success)
}

fn print_output<T: serde::Serialize>(json: bool, env: &ResponseEnvelope<T>, human: String) {
    if json {
        println!("{}", serde_json::to_string_pretty(env).unwrap_or_default());
    } else {
        print!("{human}");
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    let raw_args: Vec<String> = env::args().collect();
    let wants_json = raw_args.iter().any(|a| a == "--json");
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(clap_err) => {
            use clap::error::ErrorKind;
            if matches!(
                clap_err.kind(),
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
            ) {
                let _ = clap_err.print();
                return ExitCode::from(ExitStatus::Success.as_u8());
            }
            let app_err = AppError::usage(clap_err.to_string().trim(), None);
            if wants_json {
                let env = app_err.to_json_envelope();
                eprintln!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
            } else {
                let _ = clap_err.print();
            }
            return ExitCode::from(ExitStatus::Usage.as_u8());
        }
    };
    let json = cli.json;
    match run(cli).await {
        Ok(status) => ExitCode::from(status.as_u8()),
        Err(err) => {
            if json {
                let env = err.to_json_envelope();
                eprintln!("{}", serde_json::to_string_pretty(&env).unwrap_or_default());
            } else {
                eprintln!(
                    "error[{}]: {}",
                    sanitize_line_preserve_indent(&err.category),
                    sanitize_line_preserve_indent(&err.message)
                );
                if let Some(candidates) = &err.candidates {
                    eprintln!("candidates:");
                    for c in candidates {
                        let container = c
                            .container
                            .as_deref()
                            .map(|ct| format!("{}.", sanitize_line_preserve_indent(ct)))
                            .unwrap_or_default();
                        eprintln!(
                            "  {}:{} [{}] {}{} — {}",
                            sanitize_line_preserve_indent(&c.file),
                            c.line,
                            sanitize_line_preserve_indent(&c.kind),
                            container,
                            sanitize_line_preserve_indent(&c.name),
                            sanitize_line_preserve_indent(&c.preview)
                        );
                    }
                }
                if let Some(hint) = &err.hint {
                    eprintln!("hint: {}", sanitize_line_preserve_indent(hint));
                }
            }
            ExitCode::from(err.exit.as_u8())
        }
    }
}
