use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use serde::de::DeserializeOwned;
use serde_json::Value;

use tea_lens::cli::{Cli, Command, DaemonAction};
use tea_lens::commands::agent_format::{
    format_check_agent, format_daemon_endpoint_agent, format_daemon_status_agent,
    format_doctor_agent, format_impact_agent, format_inspect_agent, format_outline_agent,
    format_rename_agent, format_reset_baseline_agent,
};
use tea_lens::commands::check::{execute_workspace_check, format_check_human};
use tea_lens::commands::daemon::{
    format_daemon_endpoint_human, format_daemon_logs_text, format_daemon_status_human,
    parse_language_arg, run_daemon_endpoint, run_daemon_logs, run_daemon_reload, run_daemon_status,
    run_daemon_stop, run_daemon_warm,
};
use tea_lens::commands::doctor::{format_doctor_human, run_doctor};
use tea_lens::commands::impact::format_impact_human;
use tea_lens::commands::inspect::format_inspect_human;
use tea_lens::commands::outline::{OutlineOptions, format_outline_human, run_outline};
use tea_lens::commands::rename::format_rename_human;
use tea_lens::daemon::ipc::{
    DaemonRequest, is_daemon_running, request_with_autostart, send_ipc_request, socket_endpoint,
};
use tea_lens::daemon::ledger::normalize_session_id;
use tea_lens::daemon::server::run_daemon_server;
use tea_lens::error::{AppError, ExitStatus, sanitize_inline, sanitize_line_preserve_indent};
use tea_lens::lsp::backends::{env_allows_workspace_bins, resolve_state_dir};
use tea_lens::protocol::{
    CheckData, Confidence, ImpactData, InspectData, OutputFormat, RenameData, ResetBaselineData,
    ResponseEnvelope,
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

struct CliCtx<'a> {
    state_dir: &'a std::path::Path,
    cwd: &'a std::path::Path,
    fmt: OutputFormat,
    allow_workspace_bins: bool,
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
    let ctx = CliCtx {
        state_dir: &state_dir,
        cwd: &cwd,
        fmt: cli.effective_format(),
        allow_workspace_bins: cli.allow_workspace_bins || env_allows_workspace_bins(),
    };
    dispatch_command(cli.command, &ctx).await
}

async fn dispatch_command(command: Command, ctx: &CliCtx<'_>) -> Result<ExitStatus, AppError> {
    match command {
        Command::Outline {
            path,
            exported,
            max_items,
            max_files,
        } => run_outline_cli(ctx, path, exported, max_items, max_files),
        Command::Doctor => run_doctor_cli(ctx).await,
        Command::Inspect {
            target,
            context_lines,
            timeout_ms,
        } => run_inspect_cli(ctx, target, context_lines, timeout_ms).await,
        Command::Impact {
            target,
            limit,
            timeout_ms,
        } => run_impact_cli(ctx, target, limit, timeout_ms).await,
        Command::Daemon { action } => run_daemon_cli(ctx, action).await,
        other => dispatch_check_or_rename_cli(other, ctx).await,
    }
}

async fn dispatch_check_or_rename_cli(
    command: Command,
    ctx: &CliCtx<'_>,
) -> Result<ExitStatus, AppError> {
    match command {
        Command::Check {
            files,
            session,
            reset_baseline: true,
            ..
        } => run_reset_baseline_cli(ctx, session, files).await,
        Command::Check {
            files,
            delta,
            dependents,
            workspace,
            wait_ms,
            max_items,
            fail_on_error,
            session,
            quiet_when_clean,
            ..
        } => {
            run_check_cli(
                ctx,
                CheckCliArgs {
                    files,
                    delta,
                    dependents,
                    workspace,
                    wait_ms,
                    max_items,
                    fail_on_error,
                    session,
                    quiet_when_clean,
                },
            )
            .await
        }
        Command::Rename {
            target,
            new_name,
            apply,
            force,
            forbid_globs,
            expected_plan_hash,
            timeout_ms,
        } => {
            run_rename_cli(
                ctx,
                RenameCliArgs {
                    target,
                    new_name,
                    apply,
                    force,
                    forbid_globs,
                    expected_plan_hash,
                    timeout_ms,
                },
            )
            .await
        }
        _ => unreachable!(),
    }
}

struct CheckCliArgs {
    files: Vec<String>,
    delta: bool,
    dependents: bool,
    workspace: bool,
    wait_ms: Option<u64>,
    max_items: usize,
    fail_on_error: bool,
    session: Option<String>,
    quiet_when_clean: bool,
}

struct RenameCliArgs {
    target: String,
    new_name: String,
    apply: bool,
    force: bool,
    forbid_globs: Vec<String>,
    expected_plan_hash: Option<String>,
    timeout_ms: u64,
}

fn run_outline_cli(
    ctx: &CliCtx<'_>,
    path: String,
    exported: bool,
    max_items: usize,
    max_files: usize,
) -> Result<ExitStatus, AppError> {
    let env = run_outline(
        ctx.cwd,
        OutlineOptions {
            path,
            exported_only: exported,
            max_items_per_file: max_items,
            max_files,
        },
    )?;
    print_formatted(
        ctx.fmt,
        &env,
        || format_outline_human(&env),
        || format_outline_agent(&env),
    );
    Ok(ExitStatus::Success)
}

async fn run_doctor_cli(ctx: &CliCtx<'_>) -> Result<ExitStatus, AppError> {
    let running = is_daemon_running(ctx.state_dir).await;
    let env = run_doctor(ctx.cwd, running, ctx.allow_workspace_bins)?;
    print_formatted(
        ctx.fmt,
        &env,
        || format_doctor_human(&env),
        || format_doctor_agent(&env),
    );
    Ok(ExitStatus::Success)
}

async fn run_inspect_cli(
    ctx: &CliCtx<'_>,
    target: String,
    context_lines: usize,
    timeout_ms: u64,
) -> Result<ExitStatus, AppError> {
    let ipc_timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000) + 10_000);
    let raw = request_with_autostart(
        ctx.state_dir,
        &DaemonRequest::Inspect {
            workspace: ctx.cwd.display().to_string(),
            target,
            context_lines,
            timeout_ms,
            allow_workspace_bins: ctx.allow_workspace_bins,
        },
        ipc_timeout,
    )
    .await?;
    let env: ResponseEnvelope<InspectData> = decode_envelope(raw)?;
    print_formatted(
        ctx.fmt,
        &env,
        || format_inspect_human(&env),
        || format_inspect_agent(&env),
    );
    Ok(ExitStatus::Success)
}

async fn run_impact_cli(
    ctx: &CliCtx<'_>,
    target: String,
    limit: usize,
    timeout_ms: u64,
) -> Result<ExitStatus, AppError> {
    let ipc_timeout = Duration::from_millis(timeout_ms.clamp(500, 60_000) + 10_000);
    let raw = request_with_autostart(
        ctx.state_dir,
        &DaemonRequest::Impact {
            workspace: ctx.cwd.display().to_string(),
            target,
            limit,
            timeout_ms,
            allow_workspace_bins: ctx.allow_workspace_bins,
        },
        ipc_timeout,
    )
    .await?;
    let env: ResponseEnvelope<ImpactData> = decode_envelope(raw)?;
    print_formatted(
        ctx.fmt,
        &env,
        || format_impact_human(&env),
        || format_impact_agent(&env),
    );
    Ok(ExitStatus::Success)
}

async fn run_reset_baseline_cli(
    ctx: &CliCtx<'_>,
    session_id: Option<String>,
    files: Vec<String>,
) -> Result<ExitStatus, AppError> {
    let endpoint = socket_endpoint(ctx.state_dir);
    let env: ResponseEnvelope<ResetBaselineData> = match send_ipc_request(
        &endpoint,
        &DaemonRequest::ResetBaseline {
            session_id: session_id.clone(),
            workspace: Some(ctx.cwd.display().to_string()),
            files,
        },
        Duration::from_secs(5),
    )
    .await
    {
        Ok(raw) => decode_envelope(raw)?,
        Err(err) if matches!(err.category.as_str(), "ipc_connect" | "ipc_connect_timeout") => {
            ResponseEnvelope::new(
                "check.reset_baseline",
                ctx.cwd.display().to_string(),
                Confidence::Exact,
                0,
                ResetBaselineData {
                    session_id: normalize_session_id(session_id.as_deref()),
                    cleared_entries: 0,
                },
            )
        }
        Err(err) => return Err(err),
    };
    let human = format!(
        "baseline reset (session={}, cleared={})\n",
        sanitize_inline(&env.data.session_id),
        env.data.cleared_entries
    );
    print_formatted(
        ctx.fmt,
        &env,
        || human,
        || format_reset_baseline_agent(&env),
    );
    Ok(ExitStatus::Success)
}

async fn run_check_cli(ctx: &CliCtx<'_>, args: CheckCliArgs) -> Result<ExitStatus, AppError> {
    let env: ResponseEnvelope<CheckData> = if args.workspace {
        let effective_wait = args.wait_ms.unwrap_or(60_000);
        let ws_root = resolve_workspace_root(ctx.cwd)?;
        execute_workspace_check(&ws_root, effective_wait, ctx.allow_workspace_bins).await?
    } else {
        let effective_wait = args.wait_ms.unwrap_or(1200);
        let ipc_timeout = Duration::from_millis(effective_wait.clamp(100, 30_000) + 15_000);
        let raw = request_with_autostart(
            ctx.state_dir,
            &DaemonRequest::Check {
                workspace: ctx.cwd.display().to_string(),
                files: args.files,
                delta: args.delta,
                workspace_mode: false,
                dependents: args.dependents,
                wait_ms: effective_wait,
                max_items: args.max_items,
                session_id: args.session,
                quiet_when_clean: args.quiet_when_clean,
                allow_workspace_bins: ctx.allow_workspace_bins,
            },
            ipc_timeout,
        )
        .await?;
        decode_envelope(raw)?
    };
    let has_errors = env.data.error_count > 0 || env.data.compiler_sections.iter().any(|s| !s.ok);
    let missing_required_backend = if args.workspace {
        env.data.compiler_sections.is_empty() || env.confidence == Confidence::Textual
    } else {
        env.confidence == Confidence::Textual
    };
    let quiet_suppress = args.quiet_when_clean
        && env.data.mode == "delta"
        && env.data.clean
        && !env.data.deferred
        && env.data.introduced.is_empty();
    print_formatted(
        ctx.fmt,
        &env,
        || {
            if quiet_suppress {
                String::new()
            } else {
                format_check_human(&env)
            }
        },
        || format_check_agent(&env, args.quiet_when_clean),
    );
    if args.fail_on_error && (has_errors || missing_required_backend) {
        Ok(ExitStatus::CheckOrBackend)
    } else {
        Ok(ExitStatus::Success)
    }
}

async fn run_rename_cli(ctx: &CliCtx<'_>, args: RenameCliArgs) -> Result<ExitStatus, AppError> {
    let ipc_timeout = Duration::from_millis(args.timeout_ms.clamp(500, 60_000) + 10_000);
    let raw = request_with_autostart(
        ctx.state_dir,
        &DaemonRequest::Rename {
            workspace: ctx.cwd.display().to_string(),
            target: args.target,
            new_name: args.new_name,
            apply: args.apply,
            force: args.force,
            timeout_ms: args.timeout_ms,
            forbid_globs: args.forbid_globs,
            expected_plan_hash: args.expected_plan_hash,
            allow_workspace_bins: ctx.allow_workspace_bins,
        },
        ipc_timeout,
    )
    .await?;
    let env: ResponseEnvelope<RenameData> = decode_envelope(raw)?;
    print_formatted(
        ctx.fmt,
        &env,
        || format_rename_human(&env),
        || format_rename_agent(&env),
    );
    Ok(ExitStatus::Success)
}

async fn run_daemon_cli(ctx: &CliCtx<'_>, action: DaemonAction) -> Result<ExitStatus, AppError> {
    match action {
        DaemonAction::Status => {
            let env = run_daemon_status(ctx.cwd).await?;
            print_formatted(
                ctx.fmt,
                &env,
                || format_daemon_status_human(&env),
                || format_daemon_status_agent(&env),
            );
        }
        DaemonAction::Endpoint => {
            let env = run_daemon_endpoint(ctx.cwd);
            print_formatted(
                ctx.fmt,
                &env,
                || format_daemon_endpoint_human(&env),
                || format_daemon_endpoint_agent(&env),
            );
        }
        DaemonAction::Warm { language } => {
            let lang = language.as_deref().map(parse_language_arg).transpose()?;
            let env = run_daemon_warm(ctx.cwd, lang, ctx.allow_workspace_bins).await?;
            let text = format!(
                "daemon warm ({}): {}\n",
                env.workspace,
                serde_json::to_string(&env.data).unwrap_or_default()
            );
            print_formatted(ctx.fmt, &env, || text.clone(), || text.clone());
        }
        DaemonAction::Reload { all, language } => {
            let lang = language.as_deref().map(parse_language_arg).transpose()?;
            let env = run_daemon_reload(ctx.cwd, all, lang).await?;
            let text = format!(
                "daemon reload: {}\n",
                serde_json::to_string(&env.data).unwrap_or_default()
            );
            print_formatted(ctx.fmt, &env, || text.clone(), || text.clone());
        }
        DaemonAction::Stop => {
            let env = run_daemon_stop(ctx.cwd).await?;
            let stopped = env
                .data
                .get("stopped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let text: String = if stopped {
                "tea-lens daemon stopped.\n".into()
            } else {
                "tea-lens daemon was not running.\n".into()
            };
            print_formatted(ctx.fmt, &env, || text.clone(), || text.clone());
        }
        DaemonAction::Logs { lines } => {
            let env = run_daemon_logs(ctx.cwd, lines)?;
            let text = format_daemon_logs_text(&env);
            print_formatted(ctx.fmt, &env, || text.clone(), || text.clone());
        }
        DaemonAction::Serve => unreachable!(),
    }
    Ok(ExitStatus::Success)
}

fn print_formatted<T: serde::Serialize>(
    fmt: OutputFormat,
    env: &ResponseEnvelope<T>,
    human: impl FnOnce() -> String,
    agent: impl FnOnce() -> String,
) {
    match fmt {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(env).unwrap_or_default());
        }
        OutputFormat::Agent => print!("{}", agent()),
        OutputFormat::Human => print!("{}", human()),
    }
}

fn raw_args_want_json(args: &[String]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--json" || arg == "--format=json" {
            return true;
        }
        if arg == "--format" && iter.next().is_some_and(|v| v == "json") {
            return true;
        }
    }
    false
}

#[tokio::main]
async fn main() -> ExitCode {
    let raw_args: Vec<String> = env::args().collect();
    let wants_json = raw_args_want_json(&raw_args);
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
    let json = cli.effective_format() == OutputFormat::Json;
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
