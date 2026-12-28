use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::error::AppError;
use crate::lsp::backends::{
    detect_compiler_binary_with_opts, detect_workspace_language_roots, install_hint_for,
    load_config, resolve_backend_with_opts, resolve_state_dir,
};
use crate::protocol::{BackendHealth, Confidence, DoctorData, Language, ResponseEnvelope};
use crate::workspace::{canonicalize_existing_path, resolve_workspace_root};

pub fn run_doctor(
    cwd: &Path,
    daemon_running: bool,
    allow_workspace_bins: bool,
) -> Result<ResponseEnvelope<DoctorData>, AppError> {
    let started = Instant::now();
    let workspace = resolve_workspace_root(cwd)?;
    let cwd_canon = canonicalize_existing_path(cwd);
    let lang_root = cwd_canon
        .as_deref()
        .filter(|p| p.starts_with(&workspace))
        .unwrap_or(&workspace);
    let state_dir = resolve_state_dir();
    let config = load_config(&state_dir);
    let detected_roots: HashMap<Language, PathBuf> = detect_workspace_language_roots(&workspace)
        .into_iter()
        .collect();

    let mut backends = Vec::new();
    for lang in [
        Language::Go,
        Language::TypeScript,
        Language::Rust,
        Language::Python,
        Language::Java,
        Language::Cpp,
    ] {
        let detected_root = detected_roots.get(&lang);
        let is_detected = detected_root.is_some();
        let effective_lang_root = if lang_root == workspace {
            detected_root.map(PathBuf::as_path).unwrap_or(lang_root)
        } else {
            lang_root
        };
        let resolved = resolve_backend_with_opts(
            &workspace,
            effective_lang_root,
            lang,
            &config,
            allow_workspace_bins,
        );
        let compiler =
            detect_compiler_binary_with_opts(&workspace, lang, &config, allow_workspace_bins);
        let status = if resolved.is_some() {
            "ready"
        } else if is_detected {
            "missing_lsp_fallback_l1"
        } else {
            "not_installed"
        };
        backends.push(BackendHealth {
            language: lang.as_str().into(),
            detected_in_workspace: is_detected,
            status: status.into(),
            resolved_binary: resolved.as_ref().map(|b| b.command.display().to_string()),
            compiler_binary: compiler.map(|c| c.display().to_string()),
            install_hint: if resolved.is_none() {
                Some(install_hint_for(lang).into())
            } else {
                None
            },
        });
    }

    let mut env = ResponseEnvelope::new(
        "doctor",
        workspace.display().to_string(),
        Confidence::Exact,
        started.elapsed().as_millis() as u64,
        DoctorData {
            l1_tree_sitter: "ready (go, typescript/js, rust, python, java, c/c++)".into(),
            daemon_running,
            state_dir: state_dir.display().to_string(),
            backends,
        },
    );
    env.backend = Some("builtin".into());
    Ok(env)
}

pub fn format_doctor_human(env: &ResponseEnvelope<DoctorData>) -> String {
    let mut out = String::new();
    out.push_str(&format!("tea-lens doctor ({})\n", env.workspace));
    out.push_str(&format!("  L1 syntax: {}\n", env.data.l1_tree_sitter));
    out.push_str(&format!(
        "  Daemon:    {} ({})\n",
        if env.data.daemon_running {
            "running"
        } else {
            "stopped (starts lazily on L3 query)"
        },
        env.data.state_dir
    ));
    for b in &env.data.backends {
        let tag = if b.detected_in_workspace {
            "detected"
        } else {
            "unused"
        };
        out.push_str(&format!(
            "  {:<10} [{} | {}] lsp={} compiler={}\n",
            b.language,
            tag,
            b.status,
            b.resolved_binary.as_deref().unwrap_or("missing"),
            b.compiler_binary.as_deref().unwrap_or("missing")
        ));
        if b.detected_in_workspace
            && let Some(hint) = &b.install_hint
        {
            out.push_str(&format!("             install: {hint}\n"));
        }
    }
    out
}
