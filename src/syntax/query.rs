use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ignore::WalkBuilder;

use crate::completeness::find_whole_word_matches;
use crate::error::{AppError, sanitize_inline};
use crate::protocol::{Language, SymbolCandidate};
use crate::syntax::{ParsedFileInfo, ParsedSymbol, analyze_file, enclosing_symbol_at_line};
use crate::workspace::{
    detect_file_language, line_text_1based, read_source_bounded, relative_display,
    resolve_in_workspace, utf8_byte_to_utf16_col,
};

const BARE_SYMBOL_MAX_FILES: usize = 500;
const BARE_SYMBOL_SCAN_TIMEOUT: Duration = Duration::from_secs(2);

/// Parsed user symbol query (`file[:line]::[Container.]Symbol[#N]` or bare `[Container.]Symbol[#N]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolQuery {
    pub file: Option<String>,
    pub line: Option<u32>,
    pub container: Option<String>,
    pub symbol: String,
    pub occurrence: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ResolvedSymbolTarget {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub language: Language,
    pub symbol: String,
    pub container: Option<String>,
    pub kind: String,
    /// 1-indexed line number.
    pub line1: u32,
    /// 0-indexed LSP UTF-16 code-unit column.
    pub col_utf16: u32,
    pub preview: String,
}

/// Parse `<file>[:<line>]::[<Container>.]<Symbol>[#<N>]` or bare `[<Container>.]<Symbol>[#<N>]`.
pub fn parse_symbol_query(raw: &str) -> Result<SymbolQuery, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::usage(
            "Symbol target cannot be empty.",
            Some("Use `path/to/file::Symbol`, `path/to/file:line::Symbol`, or an unambiguous bare `Symbol`.".into()),
        ));
    }

    let (file_part, sym_part) = match trimmed.split_once("::") {
        Some((lhs, rhs)) => (Some(lhs.trim()), rhs.trim()),
        None => (None, trimmed),
    };
    if sym_part.is_empty() {
        return Err(AppError::usage(
            format!("Missing symbol name after `::` in `{trimmed}`."),
            None,
        ));
    }

    let (file, line) = parse_file_and_line(file_part, trimmed)?;
    let (sym_no_occ, occurrence) = parse_occurrence_suffix(sym_part, trimmed)?;
    let (container, symbol) = match sym_no_occ.rsplit_once('.') {
        Some((c, m)) if !c.is_empty() && !m.is_empty() => (Some(c.to_string()), m.to_string()),
        _ => (None, sym_no_occ.to_string()),
    };

    Ok(SymbolQuery {
        file,
        line,
        container,
        symbol,
        occurrence,
    })
}

fn parse_file_and_line(
    file_part: Option<&str>,
    trimmed: &str,
) -> Result<(Option<String>, Option<u32>), AppError> {
    let Some(lhs) = file_part else {
        return Ok((None, None));
    };
    if lhs.is_empty() {
        return Err(AppError::usage(
            format!("Missing file path before `::` in `{trimmed}`."),
            None,
        ));
    }
    if let Some((path_str, line_str)) = lhs.rsplit_once(':')
        && !path_str.is_empty()
        && !line_str.is_empty()
        && line_str.chars().all(|c| c.is_ascii_digit())
    {
        let parsed_line = line_str.parse::<u32>().map_err(|_| {
            AppError::usage(
                format!("Invalid line number `{line_str}` in `{trimmed}`."),
                None,
            )
        })?;
        if parsed_line == 0 {
            return Err(AppError::usage(
                "Line numbers are 1-indexed (must be >= 1).",
                None,
            ));
        }
        return Ok((Some(path_str.to_string()), Some(parsed_line)));
    }
    Ok((Some(lhs.to_string()), None))
}

fn parse_occurrence_suffix<'a>(
    sym_part: &'a str,
    trimmed: &str,
) -> Result<(&'a str, Option<usize>), AppError> {
    // Parse trailing `#N` only when preceded by a non-empty symbol and followed by ASCII digits,
    // preserving JS/TS `#private` member names like `Engine.#secret`.
    if let Some((s, occ_str)) = sym_part.rsplit_once('#')
        && !s.is_empty()
        && !s.ends_with('.')
        && !occ_str.is_empty()
        && occ_str.chars().all(|c| c.is_ascii_digit())
    {
        let occ = occ_str.parse::<usize>().map_err(|_| {
            AppError::usage(
                format!("Invalid occurrence index `#{occ_str}` in `{trimmed}`."),
                None,
            )
        })?;
        if occ == 0 {
            return Err(AppError::usage(
                "Occurrence index `#N` is 1-indexed (must be >= 1).",
                None,
            ));
        }
        return Ok((s.trim(), Some(occ)));
    }
    Ok((sym_part, None))
}

/// Resolve a `SymbolQuery` within `workspace_root` using L1 `tree-sitter` and UTF-16 column conversion.
pub fn resolve_symbol_target(
    workspace_root: &Path,
    raw_query: &str,
) -> Result<ResolvedSymbolTarget, AppError> {
    let query = parse_symbol_query(raw_query)?;
    let Some(file_str) = query.file.as_deref() else {
        return resolve_bare_symbol_in_workspace(workspace_root, &query);
    };

    let abs_path = resolve_in_workspace(workspace_root, Path::new(file_str), false)?;
    let rel_path = relative_display(workspace_root, &abs_path);
    let lang = detect_file_language(&abs_path).ok_or_else(|| {
        AppError::usage(
            format!(
                "Unsupported language for file `{rel_path}` (supported: Go, TypeScript/JS, Rust)."
            ),
            None,
        )
    })?;
    let content = read_source_bounded(&abs_path)?;
    let info = analyze_file(lang, &abs_path, &content)?;

    if let Some(target_line) = query.line {
        return resolve_on_specific_line(
            &abs_path,
            &rel_path,
            lang,
            &content,
            &info,
            target_line,
            &query.symbol,
            query.occurrence,
        );
    }

    let matched = match_declarations(&info, &query.symbol, query.container.as_deref());
    pick_file_declaration(&abs_path, &rel_path, lang, &content, &query, &matched)
}

fn pick_file_declaration(
    abs_path: &Path,
    rel_path: &str,
    lang: Language,
    content: &str,
    query: &SymbolQuery,
    matched: &[&ParsedSymbol],
) -> Result<ResolvedSymbolTarget, AppError> {
    if matched.len() == 1 {
        return Ok(target_from_symbol(
            abs_path, rel_path, lang, content, matched[0],
        ));
    }
    if matched.len() > 1 {
        if let Some(occ) = query.occurrence
            && occ <= matched.len()
        {
            return Ok(target_from_symbol(
                abs_path,
                rel_path,
                lang,
                content,
                matched[occ - 1],
            ));
        }
        let candidates: Vec<SymbolCandidate> = matched
            .iter()
            .map(|s| SymbolCandidate {
                file: rel_path.to_string(),
                line: s.line1,
                col: s.col_utf16 + 1,
                kind: s.item.kind.clone(),
                name: s.item.name.clone(),
                container: s.item.container.clone(),
                preview: s.item.signature.clone(),
            })
            .collect();
        return Err(AppError::ambiguous(
            format!(
                "Ambiguous symbol `{}` in `{}` ({} declarations matched).",
                query.symbol,
                rel_path,
                candidates.len()
            ),
            candidates,
            Some(
                "Specify `file:line::Symbol`, `file::Container.Symbol`, or `file::Symbol#N`."
                    .into(),
            ),
        ));
    }
    Err(AppError::not_found(
        format!("Symbol `{}` not found in `{}`.", query.symbol, rel_path),
        Some(format!(
            "Run `tea-lens outline {rel_path}` or pass `file:line::Symbol` for non-declaration callsites."
        )),
    ))
}

fn resolve_bare_symbol_in_workspace(
    workspace_root: &Path,
    query: &SymbolQuery,
) -> Result<ResolvedSymbolTarget, AppError> {
    let files = collect_workspace_source_files(workspace_root);
    let deadline = Instant::now() + BARE_SYMBOL_SCAN_TIMEOUT;
    let mut matches: Vec<ResolvedSymbolTarget> = Vec::new();

    for path in files {
        if Instant::now() >= deadline {
            break;
        }
        let Some(lang) = detect_file_language(&path) else {
            continue;
        };
        let Ok(content) = read_source_bounded(&path) else {
            continue;
        };
        if !content.contains(&query.symbol) {
            continue;
        }
        let Ok(info) = analyze_file(lang, &path, &content) else {
            continue;
        };
        let rel = relative_display(workspace_root, &path);
        for sym in match_declarations(&info, &query.symbol, query.container.as_deref()) {
            matches.push(target_from_symbol(&path, &rel, lang, &content, sym));
        }
    }
    pick_bare_match(query, matches)
}

fn collect_workspace_source_files(workspace_root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let walker = WalkBuilder::new(workspace_root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                "node_modules" | "target" | "vendor" | "dist" | ".git"
            )
        })
        .build();
    for entry in walker.flatten() {
        let p = entry.path();
        if p.is_file() && detect_file_language(p).is_some() {
            files.push(p.to_path_buf());
            if files.len() >= BARE_SYMBOL_MAX_FILES {
                break;
            }
        }
    }
    files.sort();
    files
}

fn pick_bare_match(
    query: &SymbolQuery,
    mut matches: Vec<ResolvedSymbolTarget>,
) -> Result<ResolvedSymbolTarget, AppError> {
    if matches.len() == 1 {
        return Ok(matches.remove(0));
    }
    if matches.len() > 1 {
        if let Some(occ) = query.occurrence
            && occ <= matches.len()
        {
            return Ok(matches.remove(occ - 1));
        }
        let candidates = matches
            .iter()
            .take(15)
            .map(|m| SymbolCandidate {
                file: m.rel_path.clone(),
                line: m.line1,
                col: m.col_utf16 + 1,
                kind: m.kind.clone(),
                name: m.symbol.clone(),
                container: m.container.clone(),
                preview: m.preview.clone(),
            })
            .collect();
        return Err(AppError::ambiguous(
            format!(
                "Bare symbol `{}` matched {} declarations across workspace.",
                query.symbol,
                matches.len()
            ),
            candidates,
            Some("Qualify with `path/to/file::Symbol` or `path/to/file::Container.Symbol`.".into()),
        ));
    }
    Err(AppError::not_found(
        format!("Symbol `{}` not found in workspace.", query.symbol),
        Some("Run `tea-lens outline <dir>` or pass `path/to/file::Symbol`.".into()),
    ))
}

fn match_declarations<'a>(
    info: &'a ParsedFileInfo,
    symbol: &str,
    container: Option<&str>,
) -> Vec<&'a ParsedSymbol> {
    let mut matched: Vec<&ParsedSymbol> = info
        .symbols
        .iter()
        .filter(|s| {
            s.item.name == symbol
                && match container {
                    Some(c) => s.item.container.as_deref() == Some(c),
                    None => true,
                }
        })
        .collect();

    if matched.is_empty()
        && let Some(want_container) = container
    {
        matched = info
            .symbols
            .iter()
            .filter(|s| {
                s.item.name == symbol
                    && s.item
                        .container
                        .as_deref()
                        .is_some_and(|c| c.starts_with(want_container))
            })
            .collect();
    }
    matched
}

fn target_from_symbol(
    abs_path: &Path,
    rel_path: &str,
    lang: Language,
    content: &str,
    sym: &ParsedSymbol,
) -> ResolvedSymbolTarget {
    let preview = line_text_1based(content, sym.line1)
        .map(sanitize_inline)
        .unwrap_or_else(|| sym.item.signature.clone());
    ResolvedSymbolTarget {
        abs_path: abs_path.to_path_buf(),
        rel_path: rel_path.to_string(),
        language: lang,
        symbol: sym.item.name.clone(),
        container: sym.item.container.clone(),
        kind: sym.item.kind.clone(),
        line1: sym.line1,
        col_utf16: sym.col_utf16,
        preview,
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_on_specific_line(
    abs_path: &Path,
    rel_path: &str,
    lang: Language,
    content: &str,
    info: &ParsedFileInfo,
    target_line: u32,
    symbol: &str,
    occurrence: Option<usize>,
) -> Result<ResolvedSymbolTarget, AppError> {
    let line_str = line_text_1based(content, target_line).ok_or_else(|| {
        AppError::not_found(
            format!(
                "Line {target_line} out of range in `{rel_path}` (file has {} lines).",
                info.total_lines
            ),
            None,
        )
    })?;

    // Enforce whole-word identifier boundaries so `run` never accidentally matches inside `runner`.
    let byte_hits = find_whole_word_matches(line_str, symbol);

    let chosen_byte = select_line_occurrence(
        rel_path,
        target_line,
        symbol,
        occurrence,
        line_str,
        info,
        &byte_hits,
    )?;
    let col_utf16 = utf8_byte_to_utf16_col(line_str, chosen_byte);
    let decl = info
        .symbols
        .iter()
        .find(|s| s.line1 == target_line && s.item.name == symbol);

    Ok(ResolvedSymbolTarget {
        abs_path: abs_path.to_path_buf(),
        rel_path: rel_path.to_string(),
        language: lang,
        symbol: symbol.to_string(),
        container: decl
            .and_then(|d| d.item.container.clone())
            .or_else(|| enclosing_symbol_at_line(info, target_line)),
        kind: decl.map_or_else(|| "reference".into(), |d| d.item.kind.clone()),
        line1: target_line,
        col_utf16,
        preview: sanitize_inline(line_str),
    })
}

fn select_line_occurrence(
    rel_path: &str,
    target_line: u32,
    symbol: &str,
    occurrence: Option<usize>,
    line_str: &str,
    info: &ParsedFileInfo,
    byte_hits: &[usize],
) -> Result<usize, AppError> {
    if byte_hits.is_empty() {
        return Err(AppError::not_found(
            format!(
                "Whole-word symbol `{symbol}` not found on line {target_line} of `{rel_path}`."
            ),
            Some(format!("Line {target_line}: {}", sanitize_inline(line_str))),
        ));
    }
    if byte_hits.len() == 1 {
        return Ok(byte_hits[0]);
    }
    if let Some(occ) = occurrence {
        return byte_hits.get(occ - 1).copied().ok_or_else(|| {
            AppError::not_found(
                format!(
                    "Occurrence #{occ} of `{symbol}` not found on line {target_line} (only {} matches).",
                    byte_hits.len()
                ),
                None,
            )
        });
    }
    let candidates = byte_hits
        .iter()
        .enumerate()
        .map(|(i, &b)| SymbolCandidate {
            file: rel_path.to_string(),
            line: target_line,
            col: utf8_byte_to_utf16_col(line_str, b) + 1,
            kind: "occurrence".into(),
            name: format!("{symbol}#{}", i + 1),
            container: enclosing_symbol_at_line(info, target_line),
            preview: sanitize_inline(line_str),
        })
        .collect();
    Err(AppError::ambiguous(
        format!(
            "Symbol `{symbol}` appears {} times on line {target_line} of `{rel_path}`.",
            byte_hits.len()
        ),
        candidates,
        Some(format!(
            "Pass `{rel_path}:{target_line}::{symbol}#1` (or #N) to pick an occurrence."
        )),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn parses_symbol_query_variants() {
        let q1 = parse_symbol_query("src/a.ts::foo").unwrap();
        assert_eq!(q1.file.as_deref(), Some("src/a.ts"));
        assert_eq!(q1.line, None);
        assert_eq!(q1.container, None);
        assert_eq!(q1.symbol, "foo");

        let q2 = parse_symbol_query("src/a.ts:42::Server.handle#2").unwrap();
        assert_eq!(q2.file.as_deref(), Some("src/a.ts"));
        assert_eq!(q2.line, Some(42));
        assert_eq!(q2.container.as_deref(), Some("Server"));
        assert_eq!(q2.symbol, "handle");
        assert_eq!(q2.occurrence, Some(2));

        let q3 = parse_symbol_query("src/a.ts::Engine.#secret").unwrap();
        assert_eq!(q3.container.as_deref(), Some("Engine"));
        assert_eq!(q3.symbol, "#secret");
        assert_eq!(q3.occurrence, None);

        let q4 = parse_symbol_query("src/a.ts::Engine.#secret#2").unwrap();
        assert_eq!(q4.container.as_deref(), Some("Engine"));
        assert_eq!(q4.symbol, "#secret");
        assert_eq!(q4.occurrence, Some(2));
    }

    #[test]
    fn line_resolution_enforces_whole_word_boundaries() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        fs::write(&file, "fn demo() {\n    let runner = run();\n}\n").unwrap();

        let hit = resolve_symbol_target(dir.path(), "lib.rs:2::run").unwrap();
        assert_eq!(hit.line1, 2);
        // Must match `run()` at column 17 (0-indexed), NOT `runner` at column 8!
        assert_eq!(hit.col_utf16, 17);

        // Must NOT match substring `run` when only `runner` is present.
        fs::write(&file, "fn demo() {\n    let runner = 1;\n}\n").unwrap();
        assert!(resolve_symbol_target(dir.path(), "lib.rs:2::run").is_err());
    }

    #[test]
    fn resolves_unambiguous_bare_symbol_in_workspace() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("lib.rs"), "pub fn unique_worker() {}\n").unwrap();
        let hit = resolve_symbol_target(dir.path(), "unique_worker").unwrap();
        assert_eq!(hit.rel_path, "lib.rs");
        assert_eq!(hit.symbol, "unique_worker");
    }
}
