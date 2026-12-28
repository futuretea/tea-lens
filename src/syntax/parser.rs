use std::path::Path;

use tree_sitter::{Node, Parser, Tree};

use crate::error::AppError;
use crate::protocol::Language;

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

fn is_non_code_literal_kind(lang: Language, kind: &str) -> bool {
    if kind.contains("comment") {
        return true;
    }
    if kind == "string_literal" {
        // In tree-sitter-java, `string_literal` can contain `string_interpolation` (`\{expr}`);
        // recurse into Java `string_literal` so only its literal fragment leaves are skipped.
        return matches!(lang, Language::Rust | Language::C | Language::Cpp);
    }
    matches!(
        kind,
        "string_content"
            | "string_fragment"
            | "raw_string_content"
            | "multiline_string_fragment"
            | "escape_sequence"
            | "interpreted_string_literal"
            | "raw_string_literal"
            | "char_literal"
            | "character_literal"
            | "rune_literal"
            | "system_lib_string"
    )
}

/// Collect sorted, non-overlapping byte ranges of comments and non-interpolated literal text
/// so completeness scans skip doc comments and plain strings while preserving code inside
/// JS/TS `${...}`, Python f-string `{...}`, and Java `\{...}` interpolations.
pub fn collect_non_code_ranges(lang: Language, path: &Path, content: &str) -> Vec<(usize, usize)> {
    let Ok(tree) = parse_tree(lang, path, content) else {
        return Vec::new();
    };
    let mut raw: Vec<(usize, usize)> = Vec::new();
    let mut stack: Vec<Node<'_>> = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if is_non_code_literal_kind(lang, node.kind()) {
            let start = node.start_byte();
            let end = node.end_byte();
            if start < end {
                raw.push((start, end));
            }
            continue;
        }
        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
        for ch in children.into_iter().rev() {
            stack.push(ch);
        }
    }
    raw.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    for (s, e) in raw {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged
}
