pub mod c_cpp;
pub mod classify;
mod classify_extra;
pub mod go;
pub mod java;
pub mod lang;
pub mod parser;
pub mod python;
pub mod query;
pub mod rust;
pub mod test_context;
mod test_context_extra;
pub mod typescript;

use std::path::Path;

use tree_sitter::Node;

use crate::error::{AppError, sanitize_inline};
use crate::protocol::{Language, OutlineItem};
use crate::workspace::{line_text_1based, utf8_byte_to_utf16_col};

pub use classify::{
    ReferenceKind, classify_reference_in_tree, fallback_kind, parse_for_classification,
};
pub use parser::{collect_non_code_ranges, parse_tree, ts_language_for};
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

type ExtractorFn = fn(Node<'_>, &str) -> (Vec<ParsedSymbol>, Vec<String>);

const EXTRACTORS: &[(Language, ExtractorFn)] = &[
    (Language::Go, go::extract),
    (Language::TypeScript, typescript::extract),
    (Language::JavaScript, typescript::extract),
    (Language::Rust, rust::extract),
    (Language::Python, python::extract),
    (Language::Java, java::extract),
    (Language::Kotlin, lang::kotlin::extract),
    (Language::Scala, lang::scala::extract),
    (Language::Swift, lang::swift::extract),
    (Language::Php, lang::php::extract),
    (Language::Ruby, lang::ruby::extract),
    (Language::CSharp, lang::csharp::extract),
    (Language::C, c_cpp::extract),
    (Language::Cpp, c_cpp::extract),
    (Language::Lua, lang::lua::extract),
];

pub fn analyze_file(
    lang: Language,
    path: &Path,
    content: &str,
) -> Result<ParsedFileInfo, AppError> {
    let tree = parse_tree(lang, path, content)?;
    let root = tree.root_node();
    let total_lines = content.lines().count() as u32;
    let extract_fn = EXTRACTORS
        .iter()
        .find_map(|&(l, f)| (l == lang).then_some(f))
        .ok_or_else(|| AppError::usage(format!("Unsupported language: {}", lang.as_str()), None))?;
    let (symbols, local_imports) = extract_fn(root, content);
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
                .trim_start_matches("---")
                .trim_start_matches("--")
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
