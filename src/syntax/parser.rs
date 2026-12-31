use std::path::Path;

use tree_sitter::{Node, Parser, Tree};

use crate::error::AppError;
use crate::protocol::Language;

type GrammarLoader = fn() -> tree_sitter::Language;

const GRAMMARS: &[(Language, GrammarLoader)] = &[
    (Language::Go, || tree_sitter_go::LANGUAGE.into()),
    (Language::Rust, || tree_sitter_rust::LANGUAGE.into()),
    (Language::TypeScript, || {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
    }),
    (Language::JavaScript, || {
        tree_sitter_javascript::LANGUAGE.into()
    }),
    (Language::Python, || tree_sitter_python::LANGUAGE.into()),
    (Language::Java, || tree_sitter_java::LANGUAGE.into()),
    (Language::Kotlin, || tree_sitter_kotlin_ng::LANGUAGE.into()),
    (Language::Scala, || tree_sitter_scala::LANGUAGE.into()),
    (Language::Swift, || tree_sitter_swift::LANGUAGE.into()),
    (Language::Php, || tree_sitter_php::LANGUAGE_PHP.into()),
    (Language::Ruby, || tree_sitter_ruby::LANGUAGE.into()),
    (Language::CSharp, || tree_sitter_c_sharp::LANGUAGE.into()),
    (Language::C, || tree_sitter_c::LANGUAGE.into()),
    (Language::Cpp, || tree_sitter_cpp::LANGUAGE.into()),
    (Language::Lua, || tree_sitter_lua::LANGUAGE.into()),
];

pub fn ts_language_for(lang: Language, path: &Path) -> tree_sitter::Language {
    if lang == Language::TypeScript
        && path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("tsx"))
    {
        return tree_sitter_typescript::LANGUAGE_TSX.into();
    }
    GRAMMARS
        .iter()
        .find_map(|&(l, loader)| (l == lang).then(loader))
        .expect("all Language variants must have a registered tree-sitter grammar")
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
        // Java and Kotlin `string_literal` wrap interpolations (`\{expr}`, `$x`/`${expr}`);
        // C# `string_literal` wraps `string_literal_content`. Recurse so interpolations stay code.
        return matches!(lang, Language::Rust | Language::C | Language::Cpp);
    }
    if kind == "string" {
        // Scala `string` has no `string_content` child (interpolated strings use `interpolated_string`).
        return lang == Language::Scala;
    }
    if kind == "raw_string_literal" {
        // Swift `raw_string_literal` (`#"..."#`) wraps `raw_str_part` and `raw_str_interpolation`;
        // recurse so `\#(expr)` interpolations stay code.
        return lang != Language::Swift;
    }
    matches!(
        kind,
        "string_content"
            | "string_fragment"
            | "string_literal_content"
            | "raw_string_content"
            | "multiline_string_fragment"
            | "verbatim_string_literal"
            | "line_str_text"
            | "multi_line_str_text"
            | "raw_str_part"
            | "raw_str_end_part"
            | "str_escaped_char"
            | "heredoc_content"
            | "nowdoc_string"
            | "escape_sequence"
            | "interpreted_string_literal"
            | "char_literal"
            | "character_literal"
            | "character_literal_content"
            | "character"
            | "rune_literal"
            | "system_lib_string"
    )
}

/// Collect sorted, non-overlapping byte ranges of comments and non-interpolated literal text
/// so completeness scans skip doc comments and plain strings while preserving code inside
/// interpolated expressions (JS/TS `${...}`, Python `{...}`, Java `\{...}`, Kotlin `$x`/`${...}`,
/// Scala `$x`/`${...}`, Swift `\(...)`, PHP `$x`/`{$x}`, Ruby `#{...}`, C# `{...}`).
pub fn collect_non_code_ranges(lang: Language, path: &Path, content: &str) -> Vec<(usize, usize)> {
    let Ok(tree) = parse_tree(lang, path, content) else {
        return Vec::new();
    };
    let mut raw: Vec<(usize, usize)> = Vec::new();
    let mut stack: Vec<Node<'_>> = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if lang == Language::Scala && node.kind() == "interpolated_string" {
            collect_scala_interpolated_literal_ranges(node, &mut raw, &mut stack);
            continue;
        }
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

/// In `tree-sitter-scala`, `interpolated_string` stores literal text as raw byte gaps around
/// `interpolation` subtrees (`$x` / `${expr}`). Mask the complement of `interpolation` spans
/// while pushing each `interpolation` node back onto the traversal stack.
fn collect_scala_interpolated_literal_ranges<'a>(
    node: Node<'a>,
    raw: &mut Vec<(usize, usize)>,
    stack: &mut Vec<Node<'a>>,
) {
    let mut cursor = node.walk();
    let mut pos = node.start_byte();
    let mut interps = Vec::new();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "interpolation" {
            if pos < ch.start_byte() {
                raw.push((pos, ch.start_byte()));
            }
            pos = ch.end_byte();
            interps.push(ch);
        }
    }
    if pos < node.end_byte() {
        raw.push((pos, node.end_byte()));
    }
    for interp in interps.into_iter().rev() {
        stack.push(interp);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::collect_non_code_ranges;
    use crate::protocol::Language;

    fn is_masked(ranges: &[(usize, usize)], start: usize, end: usize) -> bool {
        let idx = ranges.partition_point(|&(s, _)| s <= start);
        idx > 0 && end <= ranges[idx - 1].1
    }

    fn assert_masked_vs_code(
        lang: Language,
        file: &str,
        src: &str,
        needle: &str,
        expected_code_hits: usize,
    ) {
        let ranges = collect_non_code_ranges(lang, Path::new(file), src);
        let unmasked: Vec<usize> = src
            .match_indices(needle)
            .filter(|&(start, _)| !is_masked(&ranges, start, start + needle.len()))
            .map(|(start, _)| start)
            .collect();
        assert_eq!(
            unmasked.len(),
            expected_code_hits,
            "{file}: unexpected unmasked matches for `{needle}` (ranges={ranges:?})"
        );
    }

    #[test]
    fn masks_comments_and_plain_strings_while_preserving_interpolations_for_extended_languages() {
        assert_masked_vs_code(
            Language::Kotlin,
            "Auth.kt",
            "// verifyToken\nval a = \"verifyToken\"\nval b = \"ok=${verifyToken()}\"\n",
            "verifyToken",
            1,
        );
        assert_masked_vs_code(
            Language::Scala,
            "Auth.scala",
            "// verifyToken\nval a = \"verifyToken\"\nval b = s\"verifyToken=${verifyToken()}\"\n",
            "verifyToken",
            1,
        );
        assert_masked_vs_code(
            Language::Swift,
            "Auth.swift",
            "// verifyToken\nlet a = \"verifyToken\"\nlet b = #\"verifyToken\"#\nlet c = #\"ok=\\#(verifyToken())\"#\n",
            "verifyToken",
            1,
        );
        assert_masked_vs_code(
            Language::Php,
            "Auth.php",
            "<?php\n// tokenVal\n$a = 'tokenVal';\n$b = \"tokenVal\";\n$c = \"ok={$tokenVal}\";\n",
            "tokenVal",
            1,
        );
        assert_masked_vs_code(
            Language::Ruby,
            "auth.rb",
            "# verify_token\na = 'verify_token'\nb = \"verify_token\"\nc = \"ok=#{verify_token}\"\n",
            "verify_token",
            1,
        );
        assert_masked_vs_code(
            Language::CSharp,
            "Auth.cs",
            "// VerifyToken\nvar a = \"VerifyToken\";\nvar b = @\"VerifyToken\";\nvar c = $\"ok={VerifyToken()}\";\n",
            "VerifyToken",
            1,
        );
        assert_masked_vs_code(
            Language::Lua,
            "auth.lua",
            "-- verify_token\nlocal a = \"verify_token\"\nlocal b = [[verify_token]]\nverify_token()\n",
            "verify_token",
            1,
        );
    }
}
