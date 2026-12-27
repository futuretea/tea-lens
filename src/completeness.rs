use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;

use crate::error::sanitize_inline;
use crate::protocol::{CompletenessReport, Language, LocationHit};
use crate::workspace::{MAX_SOURCE_FILE_BYTES, relative_display};

const MAX_TEXTUAL_MATCHES: usize = 2_000;
const SCAN_TIMEOUT: Duration = Duration::from_secs(3);
const SAMPLE_LIMIT: usize = 5;

/// Whole-word textual occurrence found by the `.gitignore`-aware scanner.
#[derive(Debug, Clone)]
pub struct TextualHit {
    pub rel_path: String,
    pub line1: u32,
    pub col1: u32,
    pub preview: String,
}

#[derive(Debug, Clone)]
pub struct CompletenessOutcome {
    pub report: Option<CompletenessReport>,
    pub scan_truncated: bool,
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

/// Find ALL non-overlapping whole-word byte offsets of `symbol` in `line` using Unicode-aware
/// identifier boundaries (`is_ident_char`).
pub fn find_whole_word_matches(line: &str, symbol: &str) -> Vec<usize> {
    if symbol.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = line[search_from..].find(symbol) {
        let start = search_from + rel;
        let end = start + symbol.len();
        let left_ok = line[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c));
        let right_ok = line[end..].chars().next().is_none_or(|c| !is_ident_char(c));
        if left_ok && right_ok {
            out.push(start);
            search_from = end;
        } else {
            // Advance by one character to keep searching cleanly.
            let step = line[start..].chars().next().map_or(1, char::len_utf8);
            search_from = start + step;
        }
    }
    out
}

/// Scan workspace files matching `language`'s extensions for all whole-word occurrences of `symbol`.
pub fn scan_textual_occurrences(
    workspace_root: &Path,
    language: Language,
    symbol: &str,
) -> (Vec<TextualHit>, bool) {
    if symbol.is_empty() || !symbol.chars().all(is_ident_char) {
        return (Vec::new(), false);
    }

    let exts = language.worker_group().file_extensions();
    let deadline = Instant::now() + SCAN_TIMEOUT;
    let mut hits = Vec::new();
    let mut limit_reached = false;

    let walker = WalkBuilder::new(workspace_root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                "node_modules" | "target" | "vendor" | "dist" | ".git"
            )
        })
        .build();

    for entry in walker.flatten() {
        if Instant::now() >= deadline {
            limit_reached = true;
            break;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if !exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
            continue;
        }
        let Ok(meta) = fs::metadata(path) else {
            continue;
        };
        if meta.len() > MAX_SOURCE_FILE_BYTES {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let rel = relative_display(workspace_root, path);
        for (idx, line) in content.lines().enumerate() {
            let matches = find_whole_word_matches(line, symbol);
            if matches.is_empty() {
                continue;
            }
            let preview = sanitize_inline(line);
            for start in matches {
                hits.push(TextualHit {
                    rel_path: rel.clone(),
                    line1: (idx + 1) as u32,
                    col1: (line[..start].chars().count() + 1) as u32,
                    preview: preview.clone(),
                });
                if hits.len() >= MAX_TEXTUAL_MATCHES {
                    limit_reached = true;
                    return (hits, limit_reached);
                }
            }
        }
    }

    (hits, limit_reached)
}

/// Compare L3 semantic locations against whole-word textual hits (counting multiple occurrences
/// per line) to detect incomplete indexes. Always propagates `scan_truncated` so callers never
/// claim `exact` confidence when the textual scan hit timeout or match cap.
pub fn check_completeness(
    workspace_root: &Path,
    language: Language,
    symbol: &str,
    covered_hits: &[LocationHit],
) -> CompletenessOutcome {
    let (textual, limit_reached) = scan_textual_occurrences(workspace_root, language, symbol);
    if textual.is_empty() {
        return CompletenessOutcome {
            report: None,
            scan_truncated: limit_reached,
        };
    }

    // Count occurrences covered per `(file, line)` so multi-occurrence lines (`foo(foo(x))`) catch partial misses.
    let mut covered_counts: HashMap<(&str, u32), usize> = HashMap::new();
    for hit in covered_hits {
        *covered_counts
            .entry((hit.file.as_str(), hit.line))
            .or_insert(0) += 1;
    }

    let mut uncovered: Vec<&TextualHit> = Vec::new();
    for hit in &textual {
        let key = (hit.rel_path.as_str(), hit.line1);
        if let Some(rem) = covered_counts.get_mut(&key)
            && *rem > 0
        {
            *rem -= 1;
            continue;
        }
        uncovered.push(hit);
    }

    if uncovered.is_empty() {
        return CompletenessOutcome {
            report: None,
            scan_truncated: limit_reached,
        };
    }

    let unique_files: HashSet<&str> = uncovered.iter().map(|h| h.rel_path.as_str()).collect();
    let samples: Vec<String> = uncovered
        .iter()
        .take(SAMPLE_LIMIT)
        .map(|h| format!("{}:{}", h.rel_path, h.line1))
        .collect();

    CompletenessOutcome {
        report: Some(CompletenessReport {
            uncovered_count: uncovered.len(),
            uncovered_files: unique_files.len(),
            samples,
        }),
        scan_truncated: limit_reached,
    }
}

/// Format a concise warning string for uncovered textual occurrences.
pub fn format_completeness_warning(symbol: &str, report: &CompletenessReport) -> String {
    format!(
        "{} textual occurrence(s) of `{}` across {} file(s) were not in LSP results (comments/strings or incomplete index): {}",
        report.uncovered_count,
        symbol,
        report.uncovered_files,
        report.samples.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn detects_uncovered_textual_occurrences_and_multi_occurrence_lines() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("a.rs"),
            "pub fn target_fn() {}\nfn caller() { target_fn(); target_fn(); }\n",
        )
        .unwrap();
        fs::write(dir.path().join("b.rs"), "fn missed() { target_fn(); }\n").unwrap();

        let covered = vec![
            LocationHit {
                file: "a.rs".into(),
                line: 1,
                col: 8,
                container: None,
                preview: String::new(),
            },
            LocationHit {
                file: "a.rs".into(),
                line: 2,
                col: 15,
                container: None,
                preview: String::new(),
            },
        ];

        let outcome = check_completeness(dir.path(), Language::Rust, "target_fn", &covered);
        assert!(!outcome.scan_truncated);
        let report = outcome
            .report
            .expect("should flag uncovered second hit on a.rs:2 and b.rs:1");
        assert_eq!(report.uncovered_count, 2);
        assert_eq!(report.uncovered_files, 2);
        assert!(report.samples.contains(&"a.rs:2".to_string()));
        assert!(report.samples.contains(&"b.rs:1".to_string()));
    }

    #[test]
    fn respects_unicode_identifier_boundaries() {
        assert!(find_whole_word_matches("let 中foo = 1;", "foo").is_empty());
        assert_eq!(find_whole_word_matches("let x = foo(foo);", "foo").len(), 2);
    }
}
