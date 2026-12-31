use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;

use crate::error::sanitize_inline;
use crate::protocol::{CompletenessReport, Language, LocationHit};
use crate::syntax::parser::collect_non_code_ranges;
use crate::workspace::{
    detect_file_language, is_ignored_crawl_dir, read_confined_source, read_source_bounded,
    relative_display, utf8_byte_to_utf16_col,
};

const MAX_TEXTUAL_MATCHES: usize = 2_000;
const SCAN_TIMEOUT: Duration = Duration::from_secs(3);
const SAMPLE_LIMIT: usize = 5;
const SFC_TEMPLATE_EXTENSIONS: &[&str] = &["svelte", "vue", "astro"];

fn completeness_extensions(
    language: Language,
) -> (&'static [&'static str], &'static [&'static str]) {
    let group = language.worker_group();
    match group {
        Language::TypeScript | Language::JavaScript => {
            (group.file_extensions(), SFC_TEMPLATE_EXTENSIONS)
        }
        _ => (group.file_extensions(), &[]),
    }
}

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

fn is_ident_char_for(ch: char, allow_dollar: bool) -> bool {
    ch.is_alphanumeric() || ch == '_' || (allow_dollar && ch == '$')
}

fn is_scannable_symbol(language: Language, symbol: &str) -> bool {
    if symbol.is_empty() {
        return false;
    }
    let body = if language == Language::Ruby {
        symbol
            .strip_suffix('?')
            .or_else(|| symbol.strip_suffix('!'))
            .unwrap_or(symbol)
    } else {
        symbol
    };
    !body.is_empty() && body.chars().all(is_ident_char)
}

/// Find ALL non-overlapping whole-word byte offsets of `symbol` in `line` using Unicode-aware
/// identifier boundaries (`is_ident_char`).
pub fn find_whole_word_matches(line: &str, symbol: &str) -> Vec<usize> {
    find_whole_word_matches_for(line, symbol, true, false)
}

fn find_whole_word_matches_for(
    line: &str,
    symbol: &str,
    allow_dollar: bool,
    ruby_suffix_boundary: bool,
) -> Vec<usize> {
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
            .is_none_or(|c| !is_ident_char_for(c, allow_dollar));
        let right_ok = line[end..].chars().next().is_none_or(|c| {
            !(is_ident_char_for(c, allow_dollar)
                || (ruby_suffix_boundary && matches!(c, '?' | '!')))
        });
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
    if symbol.is_empty() {
        return (Vec::new(), false);
    }
    if !is_scannable_symbol(language, symbol) {
        // Non-scannable symbol (e.g. operator name): flag scan_truncated so callers never claim exact.
        return (Vec::new(), true);
    }

    let (exts, extra_exts) = completeness_extensions(language);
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
            !is_ignored_crawl_dir(&name)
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
        if !exts
            .iter()
            .chain(extra_exts.iter())
            .any(|e| e.eq_ignore_ascii_case(ext))
        {
            continue;
        }
        // WalkBuilder does not follow symlinks; skip per-file canonicalize on regular non-symlink
        // entries inside workspace_root while still confining symlinked entries.
        let read_res =
            if !entry.path_is_symlink() && entry.file_type().is_some_and(|ft| ft.is_file()) {
                read_source_bounded(path)
            } else {
                read_confined_source(workspace_root, path)
            };
        let Ok(content) = read_res else {
            continue;
        };
        if !content.contains(symbol) {
            continue;
        }
        let file_lang = detect_file_language(path);
        let rel = relative_display(workspace_root, path);
        if scan_file_occurrences(file_lang, path, &rel, &content, symbol, &mut hits) {
            limit_reached = true;
            return (hits, limit_reached);
        }
    }

    (hits, limit_reached)
}

fn scan_file_occurrences(
    file_lang: Option<Language>,
    path: &Path,
    rel: &str,
    content: &str,
    symbol: &str,
    hits: &mut Vec<TextualHit>,
) -> bool {
    let ignored = file_lang
        .map(|lang| collect_non_code_ranges(lang, path, content))
        .unwrap_or_default();
    let allow_dollar = matches!(
        file_lang,
        None | Some(Language::TypeScript | Language::JavaScript)
    );
    let ruby_suffix_boundary = file_lang == Some(Language::Ruby) && !symbol.ends_with(['?', '!']);
    let mut line_start_byte = 0usize;
    for (idx, raw_line) in content.split_inclusive('\n').enumerate() {
        let no_lf = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = no_lf.strip_suffix('\r').unwrap_or(no_lf);
        let matches = find_whole_word_matches_for(line, symbol, allow_dollar, ruby_suffix_boundary);
        if !matches.is_empty() {
            let preview = sanitize_inline(line);
            for start in matches {
                let abs_start = line_start_byte + start;
                let abs_end = abs_start + symbol.len();
                if in_ignored_ranges(&ignored, abs_start, abs_end) {
                    continue;
                }
                hits.push(TextualHit {
                    rel_path: rel.to_string(),
                    line1: (idx + 1) as u32,
                    col1: utf8_byte_to_utf16_col(line, start) + 1,
                    preview: preview.clone(),
                });
                if hits.len() >= MAX_TEXTUAL_MATCHES {
                    return true;
                }
            }
        }
        line_start_byte += raw_line.len();
    }
    false
}

fn in_ignored_ranges(ranges: &[(usize, usize)], byte_start: usize, byte_end: usize) -> bool {
    let idx = ranges.partition_point(|&(start, _)| start <= byte_start);
    idx > 0 && byte_end <= ranges[idx - 1].1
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
        "{} code occurrence(s) of `{}` across {} file(s) were not in LSP results (homonyms or incomplete index): {}",
        report.uncovered_count,
        symbol,
        report.uncovered_files,
        report.samples.join(", ")
    )
}

/// Format a completeness warning that highlights sub-project boundaries when the LSP worker is
/// rooted inside a nested manifest (e.g. a Go sub-module without `go.work`) and uncovered
/// occurrences exist outside that sub-project.
pub fn format_completeness_warning_with_scope(
    workspace: &Path,
    lang_root: &Path,
    symbol: &str,
    report: &CompletenessReport,
) -> String {
    if lang_root != workspace {
        let sub_rel = relative_display(workspace, lang_root);
        if !sub_rel.is_empty() && sub_rel != "." {
            let sub_prefix = format!("{sub_rel}/");
            let has_outside = report.samples.iter().any(|s| !s.starts_with(&sub_prefix));
            if has_outside {
                let safe_sub = sanitize_inline(&sub_rel);
                return format!(
                    "{} code occurrence(s) of `{}` across {} file(s) were not in LSP results (worker scoped to sub-project `{}`; cross-module callers outside `{}` or homonyms): {}",
                    report.uncovered_count,
                    symbol,
                    report.uncovered_files,
                    safe_sub,
                    safe_sub,
                    report.samples.join(", ")
                );
            }
        }
    }
    format_completeness_warning(symbol, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    #[test]
    fn skips_comments_and_plain_strings_while_catching_code_and_interpolations() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("store.go"),
            "// InsertTx inserts a record.\nfunc InsertTx() {\n\t_ = \"InsertTx\"\n}\n",
        )
        .unwrap();
        let go_covered = vec![LocationHit {
            file: "store.go".into(),
            line: 2,
            col: 6,
            container: None,
            preview: String::new(),
        }];
        let go_out = check_completeness(dir.path(), Language::Go, "InsertTx", &go_covered);
        assert!(
            go_out.report.is_none(),
            "Go doc comments and plain strings must not trigger false completeness warnings: {:?}",
            go_out.report
        );

        fs::write(
            dir.path().join("view.ts"),
            "// renderBadge comment\nconst a = \"renderBadge\";\nconst b = `val=${renderBadge()}`;\n",
        )
        .unwrap();
        let ts_out = check_completeness(dir.path(), Language::TypeScript, "renderBadge", &[]);
        let rep = ts_out
            .report
            .expect("template interpolation `${renderBadge()}` MUST still be detected as code");
        assert_eq!(rep.uncovered_count, 1);
        assert_eq!(rep.samples, vec!["view.ts:3"]);

        // Rust: doc comments, block comments, normal + raw strings ignored; code caught.
        fs::write(
            dir.path().join("lib.rs"),
            "/// CredentialBackend doc\n/* CredentialBackend */\nconst A: &str = \"CredentialBackend\";\nconst B: &str = r#\"CredentialBackend\"#;\npub trait CredentialBackend {}\n",
        )
        .unwrap();
        let rs_out = check_completeness(dir.path(), Language::Rust, "CredentialBackend", &[]);
        let rs_rep = rs_out.report.expect("Rust trait decl must be detected");
        assert_eq!(rs_rep.uncovered_count, 1);
        assert_eq!(rs_rep.samples, vec!["lib.rs:5"]);

        // Python: comments, docstrings, plain strings ignored; f-string `{...}` interpolation caught.
        fs::write(
            dir.path().join("app.py"),
            "# compute_tax comment\n\"\"\"compute_tax docstring\"\"\"\na = \"compute_tax\"\nb = f\"tax={compute_tax(1)}\"\n",
        )
        .unwrap();
        let py_out = check_completeness(dir.path(), Language::Python, "compute_tax", &[]);
        let py_rep = py_out
            .report
            .expect("Python f-string `{compute_tax(1)}` MUST still be detected as code");
        assert_eq!(py_rep.uncovered_count, 1);
        assert_eq!(py_rep.samples, vec!["app.py:4"]);

        // Java + C++: javadoc / comments / strings ignored; code & Java `\{...}` interpolation caught.
        fs::write(
            dir.path().join("Main.java"),
            "/** Greeter doc */\nclass Main {\n  String s = \"Greeter\";\n  String t = STR.\"val=\\{Greeter.name()}\";\n  Greeter g;\n}\n",
        )
        .unwrap();
        let java_out = check_completeness(dir.path(), Language::Java, "Greeter", &[]);
        let java_rep = java_out
            .report
            .expect("Java string interpolation and field type must be detected");
        assert_eq!(java_rep.uncovered_count, 2);
        assert_eq!(java_rep.samples, vec!["Main.java:4", "Main.java:5"]);

        fs::write(
            dir.path().join("worker.cpp"),
            "// Worker comment\n/* Worker */\nconst char* s = \"Worker\";\nstruct Worker {};\n",
        )
        .unwrap();
        let cpp_out = check_completeness(dir.path(), Language::Cpp, "Worker", &[]);
        let cpp_rep = cpp_out.report.expect("C++ struct decl must be detected");
        assert_eq!(cpp_rep.uncovered_count, 1);
        assert_eq!(cpp_rep.samples, vec!["worker.cpp:4"]);
    }

    #[test]
    fn catches_svelte_sfc_usages_and_formats_subproject_scope_warnings() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("actions.ts"),
            "export function openDialog(el: HTMLElement) {}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("Modal.svelte"),
            "<script>\nimport { openDialog } from './actions';\n</script>\n<button onclick={() => openDialog(el)}>Open</button>\n",
        )
        .unwrap();
        let covered = vec![LocationHit {
            file: "actions.ts".into(),
            line: 1,
            col: 17,
            container: None,
            preview: String::new(),
        }];
        let out = check_completeness(dir.path(), Language::TypeScript, "openDialog", &covered);
        let rep = out
            .report
            .expect("Svelte SFC references must prevent false exact confidence");
        assert_eq!(rep.uncovered_files, 1);
        assert!(rep.samples.iter().any(|s| s == "Modal.svelte:4"));

        let sub_report = CompletenessReport {
            uncovered_count: 2,
            uncovered_files: 2,
            samples: vec!["pkg/cli/root.go:36".into(), "pkg/cli/mcp.go:449".into()],
        };
        let sub_msg = format_completeness_warning_with_scope(
            dir.path(),
            &dir.path().join("apiclient"),
            "WithTokenFetcher",
            &sub_report,
        );
        assert!(sub_msg.contains("worker scoped to sub-project `apiclient`"));
        assert!(sub_msg.contains("cross-module callers outside `apiclient`"));
    }

    #[test]
    fn scans_ruby_predicate_bang_methods_and_php_dollar_interpolations() {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("pred.rb"),
            "# valid?\ns = 'valid?'\ndef check(x); x.valid?; x.save!; end\n",
        )
        .unwrap();
        let pred = check_completeness(dir.path(), Language::Ruby, "valid?", &[])
            .report
            .expect("Ruby valid? must be detected");
        assert_eq!(pred.samples, vec!["pred.rb:3"]);
        let bang = check_completeness(dir.path(), Language::Ruby, "save!", &[])
            .report
            .expect("Ruby save! must be detected");
        assert_eq!(bang.samples, vec!["pred.rb:3"]);
        // Non-scannable symbol must mark scan_truncated rather than claiming clean completeness.
        let non_scannable = check_completeness(dir.path(), Language::Cpp, "operator+", &[]);
        assert!(non_scannable.scan_truncated);
        // PHP interpolation `$tokenVal` must match `tokenVal`.
        fs::write(
            dir.path().join("auth.php"),
            "<?php\n$s = \"ok={$tokenVal}\";\n",
        )
        .unwrap();
        let php = check_completeness(dir.path(), Language::Php, "tokenVal", &[])
            .report
            .expect("PHP interpolation must be detected");
        assert_eq!(php.samples, vec!["auth.php:2"]);
    }
}
