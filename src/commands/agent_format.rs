use crate::error::sanitize_inline;
use crate::protocol::{
    CheckData, DaemonEndpointData, DaemonStatusData, DiagnosticItem, DoctorData, ImpactData,
    ImpactGroup, InspectData, OutlineData, RenameData, ResetBaselineData, ResponseEnvelope,
};

fn header<T>(cmd: &str, env: &ResponseEnvelope<T>) -> String {
    let backend = env.backend.as_deref().unwrap_or("none");
    format!(
        "tea-lens {cmd} [{} · {} · {}ms]",
        env.confidence.as_str(),
        sanitize_inline(backend),
        env.elapsed_ms
    )
}

fn push_warnings(out: &mut String, warnings: &[String]) {
    for w in warnings {
        out.push_str(&format!("warn: {}\n", sanitize_inline(w)));
    }
}

pub fn format_outline_agent(env: &ResponseEnvelope<OutlineData>) -> String {
    let d = &env.data;
    let mut out = format!("{} files={}\n", header("outline", env), d.total_files);
    for file in &d.files {
        out.push_str(&format!(
            "file {} ({}, {}L, items={}{})\n",
            sanitize_inline(&file.file),
            sanitize_inline(&file.language),
            file.total_lines,
            file.total_items,
            if file.truncated { "+" } else { "" }
        ));
        for item in &file.items {
            let sym = match &item.container {
                Some(c) => format!("{}.{}", sanitize_inline(c), sanitize_inline(&item.name)),
                None => sanitize_inline(&item.name),
            };
            out.push_str(&format!(
                "  L{}-{} {} {}{}\n",
                item.start_line,
                item.end_line,
                sanitize_inline(&item.kind),
                sym,
                if item.exported { " [pub]" } else { "" }
            ));
        }
    }
    push_warnings(&mut out, &env.warnings);
    out
}

pub fn format_inspect_agent(env: &ResponseEnvelope<InspectData>) -> String {
    let d = &env.data;
    let def = d.definition.as_ref().unwrap_or(&d.resolved_at);
    let mut out = format!(
        "{} symbol={} at={}:{}:{} refs={} impls={}\n",
        header("inspect", env),
        sanitize_inline(&d.symbol),
        sanitize_inline(&def.file),
        def.line,
        def.col,
        d.reference_count
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into()),
        d.total_implementations
    );
    if let Some(sig) = &d.signature {
        out.push_str(&format!("sig: {}\n", sanitize_inline(sig)));
    }
    if let Some(snippet) = &d.snippet {
        out.push_str("snippet:\n");
        for line in snippet.lines().take(20) {
            out.push_str(&format!("  {}\n", sanitize_inline(line)));
        }
    }
    for hit in d.implementations.iter().take(8) {
        out.push_str(&format!(
            "impl: {}:{} {}\n",
            sanitize_inline(&hit.file),
            hit.line,
            sanitize_inline(&hit.preview)
        ));
    }
    push_warnings(&mut out, &env.warnings);
    out
}

fn push_impact_group(out: &mut String, label: &str, group: &ImpactGroup) {
    if group.total == 0 {
        return;
    }
    out.push_str(&format!(
        "{label} ({}{}):\n",
        group.total,
        if group.truncated { "+" } else { "" }
    ));
    for hit in &group.items {
        out.push_str(&format!(
            "  {}:{}:{} {}\n",
            sanitize_inline(&hit.file),
            hit.line,
            hit.col,
            sanitize_inline(&hit.preview)
        ));
    }
}

pub fn format_impact_agent(env: &ResponseEnvelope<ImpactData>) -> String {
    let d = &env.data;
    let mut out = format!(
        "{} symbol={} total={} impls={} callers={} tests={} imports={} refs={}\n",
        header("impact", env),
        sanitize_inline(&d.symbol),
        d.total_hits,
        d.implementations.total,
        d.callers.total,
        d.tests.total,
        d.imports.total,
        d.references.total
    );
    push_impact_group(&mut out, "impls", &d.implementations);
    push_impact_group(&mut out, "callers", &d.callers);
    push_impact_group(&mut out, "tests", &d.tests);
    push_impact_group(&mut out, "imports", &d.imports);
    push_impact_group(&mut out, "refs", &d.references);
    push_warnings(&mut out, &env.warnings);
    out
}

fn format_diag_line(d: &DiagnosticItem) -> String {
    let sym = d
        .symbol
        .as_deref()
        .map(|s| format!(" [{}]", sanitize_inline(s)))
        .unwrap_or_default();
    let code = d
        .code
        .as_deref()
        .map(|c| format!(" ({})", sanitize_inline(c)))
        .unwrap_or_default();
    format!(
        "  {} {}:{}:{}{}{} {}\n",
        d.severity.as_str(),
        sanitize_inline(&d.file),
        d.line,
        d.col,
        sym,
        code,
        sanitize_inline(&d.message)
    )
}

pub fn format_check_agent(env: &ResponseEnvelope<CheckData>, quiet_when_clean: bool) -> String {
    let d = &env.data;
    if quiet_when_clean && d.mode == "delta" && d.clean && !d.deferred && d.introduced.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "{} mode={} files={} errors={} warnings={} introduced={} resolved={} remaining={} deferred={}\n",
        header("check", env),
        sanitize_inline(&d.mode),
        d.checked_files.len(),
        d.error_count,
        d.warning_count,
        d.introduced.len(),
        d.resolved.len(),
        d.remaining_total,
        d.deferred
    );
    if !d.introduced.is_empty() {
        out.push_str("introduced:\n");
        for item in &d.introduced {
            out.push_str(&format_diag_line(item));
        }
    }
    if !d.resolved.is_empty() {
        out.push_str(&format!("resolved: {}\n", d.resolved.len()));
    }
    if !d.remaining.is_empty() {
        out.push_str("remaining:\n");
        for item in &d.remaining {
            out.push_str(&format_diag_line(item));
        }
    }
    for sec in &d.compiler_sections {
        out.push_str(&format!(
            "compiler {} [{} exit={}] {}\n",
            sanitize_inline(&sec.language),
            if sec.ok { "ok" } else { "fail" },
            sec.exit_code,
            sanitize_inline(&sec.command)
        ));
        if !sec.ok && !sec.output.is_empty() {
            for line in sec.output.lines().take(20) {
                out.push_str(&format!("  {}\n", sanitize_inline(line)));
            }
        }
    }
    push_warnings(&mut out, &env.warnings);
    out
}

pub fn format_rename_agent(env: &ResponseEnvelope<RenameData>) -> String {
    let d = &env.data;
    let mode = if d.applied { "applied" } else { "dry-run" };
    let mut out = format!(
        "{} mode={} {}->{} edits={} files={} plan_hash={}\n",
        header("rename", env),
        mode,
        sanitize_inline(&d.old_name),
        sanitize_inline(&d.new_name),
        d.total_edits,
        d.total_files,
        sanitize_inline(&d.plan_hash)
    );
    if !d.blocked_paths.is_empty() {
        out.push_str(&format!(
            "blocked: {}\n",
            d.blocked_paths
                .iter()
                .map(|p| sanitize_inline(p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !d.mutated_files.is_empty() {
        out.push_str(&format!(
            "mutated: {}\n",
            d.mutated_files
                .iter()
                .map(|p| sanitize_inline(p))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for f in &d.files {
        out.push_str(&format!("  {} ({})\n", sanitize_inline(&f.file), f.edits));
    }
    push_warnings(&mut out, &env.warnings);
    out
}

pub fn format_doctor_agent(env: &ResponseEnvelope<DoctorData>) -> String {
    let d = &env.data;
    let mut out = format!(
        "{} l1={} daemon={} state_dir={}\n",
        header("doctor", env),
        sanitize_inline(&d.l1_tree_sitter),
        if d.daemon_running {
            "running"
        } else {
            "stopped"
        },
        sanitize_inline(&d.state_dir)
    );
    for b in &d.backends {
        out.push_str(&format!(
            "  {} detected={} status={}{}\n",
            sanitize_inline(&b.language),
            b.detected_in_workspace,
            sanitize_inline(&b.status),
            b.resolved_binary
                .as_deref()
                .map(|p| format!(" bin={}", sanitize_inline(p)))
                .unwrap_or_default()
        ));
    }
    out
}

pub fn format_daemon_status_agent(env: &ResponseEnvelope<DaemonStatusData>) -> String {
    let d = &env.data;
    let mut out = format!(
        "{} running={} pid={} workers={} endpoint={}\n",
        header("daemon.status", env),
        d.running,
        d.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "none".into()),
        d.workers.len(),
        sanitize_inline(&d.endpoint)
    );
    for w in &d.workers {
        out.push_str(&format!(
            "  [{}] {} {} docs={} idle={}s root={}\n",
            sanitize_inline(&w.state),
            sanitize_inline(&w.language),
            sanitize_inline(&w.backend),
            w.opened_docs,
            w.idle_secs,
            sanitize_inline(&w.workspace)
        ));
    }
    out
}

pub fn format_daemon_endpoint_agent(env: &ResponseEnvelope<DaemonEndpointData>) -> String {
    format!(
        "{} endpoint={} state_dir={}\n",
        header("daemon.endpoint", env),
        sanitize_inline(&env.data.endpoint),
        sanitize_inline(&env.data.state_dir)
    )
}

pub fn format_reset_baseline_agent(env: &ResponseEnvelope<ResetBaselineData>) -> String {
    format!(
        "{} session={} cleared={}\n",
        header("check.reset_baseline", env),
        sanitize_inline(&env.data.session_id),
        env.data.cleared_entries
    )
}
