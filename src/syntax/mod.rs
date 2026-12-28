pub mod c_cpp;
pub mod go;
pub mod java;
pub mod python;
pub mod query;
pub mod rust;
pub mod typescript;

use std::path::Path;

use tree_sitter::{Node, Parser, Tree};

use crate::error::{AppError, sanitize_inline};
use crate::protocol::{Language, OutlineItem};
use crate::workspace::{line_text_1based, utf8_byte_to_utf16_col};

pub use query::{ResolvedSymbolTarget, SymbolQuery, parse_symbol_query, resolve_symbol_target};

#[derive(Debug, Clone)]
pub struct ParsedSymbol {
    pub item: OutlineItem,
    pub name_start_byte: usize,
    pub name_end_byte: usize,
    pub line1: u32,
    pub col_utf16: u32,
}

#[derive(Debug, Clone)]
pub struct ParsedFileInfo {
    pub language: Language,
    pub total_lines: u32,
    pub symbols: Vec<ParsedSymbol>,
    pub local_imports: Vec<String>,
}

pub fn ts_language_for(lang: Language, path: &Path) -> tree_sitter::Language {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match lang {
        Language::Go => tree_sitter_go::LANGUAGE.into(),
        Language::Rust => tree_sitter_rust::LANGUAGE.into(),
        Language::TypeScript => {
            if ext == "tsx" {
                tree_sitter_typescript::LANGUAGE_TSX.into()
            } else {
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
            }
        }
        Language::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
        Language::Python => tree_sitter_python::LANGUAGE.into(),
        Language::Java => tree_sitter_java::LANGUAGE.into(),
        Language::C => tree_sitter_c::LANGUAGE.into(),
        Language::Cpp => tree_sitter_cpp::LANGUAGE.into(),
    }
}

pub fn parse_tree(lang: Language, path: &Path, content: &str) -> Result<Tree, AppError> {
    let mut parser = Parser::new();
    parser
        .set_language(&ts_language_for(lang, path))
        .map_err(|e| {
            AppError::backend(
                format!("Failed to initialize tree-sitter parser: {e}"),
                None,
            )
        })?;
    parser
        .parse(content, None)
        .ok_or_else(|| AppError::backend("tree-sitter failed to parse source file", None))
}

pub fn analyze_file(
    lang: Language,
    path: &Path,
    content: &str,
) -> Result<ParsedFileInfo, AppError> {
    let tree = parse_tree(lang, path, content)?;
    let root = tree.root_node();
    let total_lines = content.lines().count() as u32;
    let (symbols, local_imports) = match lang {
        Language::Go => go::extract(root, content),
        Language::TypeScript | Language::JavaScript => typescript::extract(root, content),
        Language::Rust => rust::extract(root, content),
        Language::Python => python::extract(root, content),
        Language::Java => java::extract(root, content),
        Language::C | Language::Cpp => c_cpp::extract(root, content),
    };
    Ok(ParsedFileInfo {
        language: lang,
        total_lines,
        symbols,
        local_imports,
    })
}

/// Find the innermost declaration symbol enclosing `line1` (1-indexed), used for drift-resistant fingerprints.
pub fn enclosing_symbol_at_line(info: &ParsedFileInfo, line1: u32) -> Option<String> {
    info.symbols
        .iter()
        .filter(|s| s.item.start_line <= line1 && line1 <= s.item.end_line)
        .min_by_key(|s| s.item.end_line.saturating_sub(s.item.start_line))
        .map(|s| match &s.item.container {
            Some(c) => format!("{c}.{}", s.item.name),
            None => s.item.name.clone(),
        })
}

pub(crate) fn node_text<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    src.get(node.byte_range()).unwrap_or("")
}

pub(crate) fn format_compact_signature(raw_head: &str) -> String {
    let head = raw_head
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let clean = sanitize_inline(&head);
    if clean.len() > 140 {
        let mut end = 139;
        while end > 0 && !clean.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &clean[..end])
    } else {
        clean
    }
}

pub(crate) fn compact_signature(node: Node<'_>, src: &str) -> String {
    let raw = node_text(node, src);
    let head = raw.split('{').next().unwrap_or(raw);
    format_compact_signature(head)
}

pub(crate) fn leading_doc_line(node: Node<'_>, src: &str) -> Option<String> {
    let mut prev = node.prev_sibling();
    let mut comments = Vec::new();
    let mut expected_line = node.start_position().row;
    while let Some(sib) = prev {
        if sib.kind().contains("comment") && sib.end_position().row + 1 >= expected_line {
            expected_line = sib.start_position().row;
            comments.push(node_text(sib, src));
            prev = sib.prev_sibling();
        } else {
            break;
        }
    }
    comments.reverse();
    for raw in comments {
        for line in raw.lines() {
            let trimmed = line
                .trim()
                .trim_start_matches("///")
                .trim_start_matches("//!")
                .trim_start_matches("//")
                .trim_start_matches("/**")
                .trim_start_matches("/*")
                .trim_end_matches("*/")
                .trim_start_matches('*')
                .trim_start_matches('#')
                .trim();
            if !trimmed.is_empty() {
                return Some(sanitize_inline(trimmed));
            }
        }
    }
    None
}

pub(crate) fn make_parsed_symbol(
    kind: &str,
    name_node: Node<'_>,
    decl_node: Node<'_>,
    container: Option<String>,
    exported: bool,
    src: &str,
) -> ParsedSymbol {
    let name = node_text(name_node, src).trim().to_string();
    let start_pos = name_node.start_position();
    let line1 = (start_pos.row + 1) as u32;
    let line_text = line_text_1based(src, line1).unwrap_or("");
    let col_utf16 = utf8_byte_to_utf16_col(line_text, start_pos.column);
    ParsedSymbol {
        item: OutlineItem {
            kind: kind.to_string(),
            name,
            container,
            exported,
            signature: compact_signature(decl_node, src),
            start_line: (decl_node.start_position().row + 1) as u32,
            end_line: (decl_node.end_position().row + 1) as u32,
            doc: leading_doc_line(decl_node, src),
        },
        name_start_byte: name_node.start_byte(),
        name_end_byte: name_node.end_byte(),
        line1,
        col_utf16,
    }
}
