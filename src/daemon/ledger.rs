use std::collections::HashMap;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::Value;

use crate::error::sanitize_inline;
use crate::protocol::{DiagnosticItem, DiagnosticSeverity, Language};
use crate::syntax::{analyze_file, enclosing_symbol_at_line};
use crate::workspace::{line_text_1based, relative_display, sha256_hex};

/// Drift-resistant fingerprint for a diagnostic so inserting/deleting lines above an
/// existing error never triggers false `introduced`/`resolved` churn.
pub fn compute_diagnostic_fingerprint(
    rel_path: &str,
    severity: DiagnosticSeverity,
    code: Option<&str>,
    message: &str,
    enclosing_symbol: Option<&str>,
    source_line: Option<&str>,
) -> String {
    let norm_msg = normalize_volatile_locations(message);
    let trimmed_src = source_line.map(str::trim).unwrap_or("");
    let key = format!(
        "{}|{}|{}|{}|{}|{}",
        rel_path,
        severity.as_str(),
        code.unwrap_or(""),
        norm_msg,
        enclosing_symbol.unwrap_or(""),
        trimmed_src
    );
    sha256_hex(key.as_bytes())[..16].to_string()
}

fn normalize_volatile_locations(message: &str) -> String {
    static LOC_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = LOC_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\bline\s+\d+(?:\s*,\s*col(?:umn)?\s+\d+)?\b|:\d+:\d+\b)")
            .expect("valid diagnostic location regex")
    });
    re.replace_all(&sanitize_inline(message), "<loc>")
        .into_owned()
}

/// Parse raw LSP Diagnostic JSON objects into structured `DiagnosticItem`s enriched with L1 enclosing symbol & fingerprint.
pub fn parse_lsp_diagnostics(
    workspace_root: &Path,
    abs_path: &Path,
    lang: Language,
    content: &str,
    raw_items: &[Value],
) -> Vec<DiagnosticItem> {
    let rel_path = relative_display(workspace_root, abs_path);
    let parsed_info = analyze_file(lang, abs_path, content).ok();

    let mut out = Vec::with_capacity(raw_items.len());
    for raw in raw_items {
        let line0 = raw
            .pointer("/range/start/line")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let col0 = raw
            .pointer("/range/start/character")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let line1 = line0 + 1;
        let severity = DiagnosticSeverity::from_lsp(raw.get("severity").and_then(Value::as_u64));
        let code = raw.get("code").and_then(|c| {
            c.as_str()
                .map(sanitize_inline)
                .or_else(|| c.as_i64().map(|n| n.to_string()))
        });
        let source = raw
            .get("source")
            .and_then(Value::as_str)
            .map(sanitize_inline)
            .filter(|s| !s.is_empty());
        let message = raw
            .get("message")
            .and_then(Value::as_str)
            .map(sanitize_inline)
            .unwrap_or_default();
        if message.is_empty() {
            continue;
        }
        let symbol = parsed_info
            .as_ref()
            .and_then(|info| enclosing_symbol_at_line(info, line1));
        let src_line = line_text_1based(content, line1);
        let fingerprint = compute_diagnostic_fingerprint(
            &rel_path,
            severity,
            code.as_deref(),
            &message,
            symbol.as_deref(),
            src_line,
        );
        out.push(DiagnosticItem {
            file: rel_path.clone(),
            line: line1,
            col: col0 + 1,
            severity,
            code,
            source,
            message,
            symbol,
            fingerprint,
        });
    }

    // Deduplicate identical `(line, col, severity, message)` and sort by severity then line.
    let mut seen = std::collections::HashSet::new();
    out.retain(|d| seen.insert((d.line, d.col, d.severity, d.message.clone())));
    out.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.line.cmp(&b.line))
    });
    out
}

/// Multiset diff between `prev` and `curr` diagnostics using drift-resistant fingerprints.
pub fn diff_diagnostics(
    prev: &[DiagnosticItem],
    curr: &[DiagnosticItem],
) -> (Vec<DiagnosticItem>, Vec<DiagnosticItem>) {
    let mut prev_counts: HashMap<&str, usize> = HashMap::new();
    for item in prev {
        *prev_counts.entry(item.fingerprint.as_str()).or_insert(0) += 1;
    }

    let mut curr_counts: HashMap<&str, usize> = HashMap::new();
    for item in curr {
        *curr_counts.entry(item.fingerprint.as_str()).or_insert(0) += 1;
    }

    let mut introduced = Vec::new();
    let mut remaining_prev = prev_counts.clone();
    for item in curr {
        if let Some(c) = remaining_prev.get_mut(item.fingerprint.as_str())
            && *c > 0
        {
            *c -= 1;
            continue;
        }
        introduced.push(item.clone());
    }

    let mut resolved = Vec::new();
    let mut remaining_curr = curr_counts;
    for item in prev {
        if let Some(c) = remaining_curr.get_mut(item.fingerprint.as_str())
            && *c > 0
        {
            *c -= 1;
            continue;
        }
        resolved.push(item.clone());
    }

    (introduced, resolved)
}

pub const DEFAULT_SESSION_ID: &str = "default";
const MAX_LEDGER_SESSIONS: usize = 64;
const MAX_SESSION_ID_LEN: usize = 128;

/// Normalize an optional caller session identifier into a bounded, non-empty ledger key.
pub fn normalize_session_id(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_SESSION_ID.to_string();
    };
    let clean = sanitize_inline(s);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return DEFAULT_SESSION_ID.to_string();
    }
    trimmed.chars().take(MAX_SESSION_ID_LEN).collect()
}

#[derive(Debug, Default)]
pub struct DiagnosticsLedger {
    /// `(session_id, canonical_workspace, canonical_file) -> last reported diagnostics`
    snapshots: HashMap<(String, PathBuf, PathBuf), Vec<DiagnosticItem>>,
    /// `session_id -> monotonically increasing touch sequence` for bounded LRU eviction.
    session_order: HashMap<String, u64>,
    seq: u64,
}

impl DiagnosticsLedger {
    fn touch_session(&mut self, session_id: &str) {
        self.seq = self.seq.saturating_add(1);
        self.session_order.insert(session_id.to_string(), self.seq);
        if self.session_order.len() > MAX_LEDGER_SESSIONS {
            self.evict_oldest_sessions();
        }
    }

    fn evict_oldest_sessions(&mut self) {
        while self.session_order.len() > MAX_LEDGER_SESSIONS {
            let victim = self
                .session_order
                .iter()
                .filter(|(id, _)| id.as_str() != DEFAULT_SESSION_ID)
                .min_by_key(|(_, ts)| *ts)
                .map(|(id, _)| id.clone());
            let Some(victim_id) = victim else {
                break;
            };
            self.session_order.remove(&victim_id);
            self.snapshots.retain(|(sid, _, _), _| sid != &victim_id);
        }
    }

    pub fn update_and_diff(
        &mut self,
        session_id: &str,
        workspace: &Path,
        file: &Path,
        current: Vec<DiagnosticItem>,
    ) -> (Vec<DiagnosticItem>, Vec<DiagnosticItem>) {
        let sid = normalize_session_id(Some(session_id));
        self.touch_session(&sid);
        let key = (sid, workspace.to_path_buf(), file.to_path_buf());
        let prev = self.snapshots.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let (introduced, resolved) = diff_diagnostics(prev, &current);
        self.snapshots.insert(key, current);
        (introduced, resolved)
    }

    pub fn clear_session(
        &mut self,
        session_id: &str,
        workspace: Option<&Path>,
        files: Option<&[PathBuf]>,
    ) -> usize {
        let sid = normalize_session_id(Some(session_id));
        let before = self.snapshots.len();
        self.snapshots.retain(|(s, ws, file), _| {
            if s != &sid {
                return true;
            }
            if let Some(target_ws) = workspace
                && !ws.starts_with(target_ws)
            {
                return true;
            }
            if let Some(target_files) = files
                && !target_files.is_empty()
                && !target_files.iter().any(|f| f == file)
            {
                return true;
            }
            false
        });
        if !self.snapshots.keys().any(|(s, _, _)| s == &sid) {
            self.session_order.remove(&sid);
        }
        before.saturating_sub(self.snapshots.len())
    }

    pub fn clear_workspace(&mut self, workspace: &Path, language: Option<Language>) {
        let target_group = language.map(Language::worker_group);
        self.snapshots.retain(|(_, ws, file), _| {
            if !ws.starts_with(workspace) {
                return true;
            }
            if let Some(group) = target_group {
                crate::workspace::detect_file_language(file).map(Language::worker_group)
                    != Some(group)
            } else {
                false
            }
        });
        self.session_order
            .retain(|sid, _| self.snapshots.keys().any(|(s, _, _)| s == sid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fingerprint_is_immune_to_line_shifts_above_existing_error() {
        let ws = Path::new("/repo");
        let file = Path::new("/repo/src/lib.rs");

        let before_src = "pub fn compute() {\n    let x: u32 = \"bad\";\n}\n";
        let before_raw = vec![json!({
            "range": { "start": { "line": 1, "character": 17 }, "end": { "line": 1, "character": 22 } },
            "severity": 1,
            "code": "E0308",
            "message": "mismatched types at line 2"
        })];
        let before = parse_lsp_diagnostics(ws, file, Language::Rust, before_src, &before_raw);

        // Insert 3 blank/comment lines above `compute()` so the same error moves from line 2 to line 5.
        let after_src =
            "// header 1\n// header 2\n\npub fn compute() {\n    let x: u32 = \"bad\";\n}\n";
        let after_raw = vec![json!({
            "range": { "start": { "line": 4, "character": 17 }, "end": { "line": 4, "character": 22 } },
            "severity": 1,
            "code": "E0308",
            "message": "mismatched types at line 5"
        })];
        let after = parse_lsp_diagnostics(ws, file, Language::Rust, after_src, &after_raw);

        assert_eq!(before[0].fingerprint, after[0].fingerprint);
        let (introduced, resolved) = diff_diagnostics(&before, &after);
        assert!(
            introduced.is_empty(),
            "line shift must not produce false introduced error"
        );
        assert!(
            resolved.is_empty(),
            "line shift must not produce false resolved error"
        );
    }

    #[test]
    fn ledger_isolates_sessions_resets_and_enforces_lru_cap() {
        let ws = Path::new("/repo");
        let file = Path::new("/repo/src/lib.rs");
        let src = "pub fn f() { let x: u32 = \"bad\"; }\n";
        let raw = vec![json!({
            "range": { "start": { "line": 0, "character": 26 }, "end": { "line": 0, "character": 31 } },
            "severity": 1,
            "code": "E0308",
            "message": "mismatched types"
        })];
        let diag = parse_lsp_diagnostics(ws, file, Language::Rust, src, &raw);

        let mut ledger = DiagnosticsLedger::default();
        let (intro_a1, _) = ledger.update_and_diff("sess-a", ws, file, diag.clone());
        assert_eq!(intro_a1.len(), 1);
        let (intro_a2, _) = ledger.update_and_diff("sess-a", ws, file, diag.clone());
        assert!(intro_a2.is_empty());

        // Session B has an independent baseline and still sees the diagnostic as new once.
        let (intro_b1, _) = ledger.update_and_diff("sess-b", ws, file, diag.clone());
        assert_eq!(intro_b1.len(), 1);

        // Resetting Session A does not affect Session B.
        let cleared = ledger.clear_session("sess-a", Some(ws), None);
        assert_eq!(cleared, 1);
        let (intro_b2, _) = ledger.update_and_diff("sess-b", ws, file, diag.clone());
        assert!(intro_b2.is_empty());
        let (intro_a3, _) = ledger.update_and_diff("sess-a", ws, file, diag.clone());
        assert_eq!(intro_a3.len(), 1);

        // Exceeding MAX_LEDGER_SESSIONS evicts oldest non-default sessions.
        for i in 0..(MAX_LEDGER_SESSIONS + 5) {
            let sid = format!("ephemeral-{i}");
            ledger.update_and_diff(&sid, ws, file, diag.clone());
        }
        assert!(ledger.session_order.len() <= MAX_LEDGER_SESSIONS);
    }
}
