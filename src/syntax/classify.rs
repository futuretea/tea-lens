use std::path::Path;

use tree_sitter::{Node, Tree};

use crate::protocol::{Language, is_test_file};
use crate::syntax::classify_extra::{is_extra_callee, is_extra_import_node};
use crate::syntax::parser::parse_tree;
use crate::syntax::test_context::is_inline_test_context;
use crate::workspace::lsp_pos_to_byte_offset;

/// Semantic role of a non-implementation symbol reference within its syntactic context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceKind {
    Import,
    Test,
    Caller,
    Reference,
}

/// Parse a source file once so multiple reference hits in the same file can be classified
/// without re-parsing the AST.
pub fn parse_for_classification(lang: Language, path: &Path, content: &str) -> Option<Tree> {
    parse_tree(lang, path, content).ok()
}

/// Classify a single 1-based `(line1, col1_utf16)` reference occurrence using an already-parsed
/// Tree-sitter AST. Priority order: `Import` > `Test` (test file or inline test scope) >
/// `Caller` (direct invocation / constructor / macro / JSX render) > `Reference`.
pub fn classify_reference_in_tree(
    lang: Language,
    rel_path: &str,
    content: &str,
    tree: &Tree,
    line1: u32,
    col1_utf16: u32,
) -> ReferenceKind {
    let byte_offset = lsp_pos_to_byte_offset(
        content,
        line1.saturating_sub(1),
        col1_utf16.saturating_sub(1),
    );
    let Some(leaf) = node_at_offset(tree.root_node(), byte_offset, content.len()) else {
        return fallback_kind(rel_path);
    };

    if is_import_context(lang, leaf, content) {
        return ReferenceKind::Import;
    }
    if is_test_file(rel_path) || is_inline_test_context(lang, leaf, content) {
        return ReferenceKind::Test;
    }
    if is_call_context(lang, leaf, content) {
        return ReferenceKind::Caller;
    }
    ReferenceKind::Reference
}

/// Fallback classification when a file has no Tree-sitter grammar (e.g. `.svelte` templates)
/// or cannot be read/parsed. Never guesses `Caller` without AST proof.
pub fn fallback_kind(rel_path: &str) -> ReferenceKind {
    if is_test_file(rel_path) {
        ReferenceKind::Test
    } else {
        ReferenceKind::Reference
    }
}

fn node_at_offset(root: Node<'_>, offset: usize, content_len: usize) -> Option<Node<'_>> {
    if content_len == 0 {
        return None;
    }
    let start = offset.min(content_len.saturating_sub(1));
    let end = (start + 1).min(content_len);
    root.descendant_for_byte_range(start, end)
        .or_else(|| root.descendant_for_byte_range(start, start))
}

fn is_import_context(lang: Language, leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    let mut in_export_clause = false;
    while let Some(node) = cur {
        let kind = node.kind();
        let matched = match lang {
            Language::Rust => kind == "use_declaration",
            Language::Go => matches!(kind, "import_declaration" | "import_spec"),
            Language::TypeScript | Language::JavaScript => {
                if matches!(
                    kind,
                    "export_clause" | "export_specifier" | "namespace_export"
                ) {
                    in_export_clause = true;
                }
                matches!(kind, "import_statement" | "import_alias")
                    || (kind == "export_statement"
                        && in_export_clause
                        && node.child_by_field_name("source").is_some())
            }
            Language::Python => matches!(
                kind,
                "import_statement" | "import_from_statement" | "future_import_statement"
            ),
            Language::Java => kind == "import_declaration",
            Language::C => kind == "preproc_include",
            Language::Cpp => matches!(kind, "preproc_include" | "using_declaration"),
            other => is_extra_import_node(other, node, src),
        };
        if matched {
            return true;
        }
        cur = node.parent();
    }
    false
}

fn is_call_context(lang: Language, leaf: Node<'_>, src: &str) -> bool {
    if lang == Language::Rust && is_rust_token_tree_call(leaf, src) {
        return true;
    }
    match lang {
        Language::Rust => is_rust_callee(leaf),
        Language::Go => is_go_callee(leaf),
        Language::TypeScript | Language::JavaScript => is_js_ts_callee(leaf),
        Language::Python => is_python_callee(leaf),
        Language::Java => is_java_callee(leaf),
        Language::C | Language::Cpp => is_c_cpp_callee(leaf),
        other => is_extra_callee(other, leaf, src),
    }
}

/// Detect direct function/method/macro calls inside Rust macro `token_tree` bodies
/// (e.g. `println!("{}", truncate_human(&text, &cfg))` or `assert_eq!(foo::<T>(1), 2)`),
/// where `tree-sitter-rust` emits flat tokens rather than `call_expression` nodes.
fn is_rust_token_tree_call(leaf: Node<'_>, src: &str) -> bool {
    let Some(parent) = leaf.parent() else {
        return false;
    };
    if parent.kind() != "token_tree" {
        return false;
    }
    // Attribute arguments (`#[attr(foo(1))]`) also parse as `token_tree`; exclude them.
    let mut anc = Some(parent);
    while let Some(node) = anc {
        if node.kind() != "token_tree" {
            if matches!(
                node.kind(),
                "attribute" | "attribute_item" | "inner_attribute_item"
            ) {
                return false;
            }
            break;
        }
        anc = node.parent();
    }
    if let Some(prev) = prev_non_comment_sibling(leaf)
        && matches!(
            node_slice(prev, src),
            "fn" | "struct" | "enum" | "trait" | "type" | "mod" | "use" | "const" | "static"
        )
    {
        return false;
    }
    let Some(next) = next_non_comment_sibling(leaf) else {
        return false;
    };
    if is_paren_token_tree(next, src) || node_slice(next, src) == "!" {
        return true;
    }
    node_slice(next, src) == "::" && follows_turbofish_call(next, src)
}

fn is_paren_token_tree(node: Node<'_>, src: &str) -> bool {
    node.kind() == "token_tree" && node_slice(node, src).starts_with('(')
}

fn follows_turbofish_call(colon_colon: Node<'_>, src: &str) -> bool {
    let mut cursor = next_non_comment_sibling(colon_colon);
    if cursor.is_none_or(|n| node_slice(n, src) != "<") {
        return false;
    }
    let mut angle = 0usize;
    while let Some(tok) = cursor {
        match node_slice(tok, src) {
            "<" => angle += 1,
            ">" => angle = angle.saturating_sub(1),
            ">>" => angle = angle.saturating_sub(2),
            _ => {}
        }
        if angle == 0 {
            return next_non_comment_sibling(tok).is_some_and(|n| is_paren_token_tree(n, src));
        }
        cursor = next_non_comment_sibling(tok);
    }
    false
}

fn next_non_comment_sibling(node: Node<'_>) -> Option<Node<'_>> {
    let mut next = node.next_sibling();
    while let Some(n) = next {
        if !n.kind().contains("comment") {
            return Some(n);
        }
        next = n.next_sibling();
    }
    None
}

fn prev_non_comment_sibling(node: Node<'_>) -> Option<Node<'_>> {
    let mut prev = node.prev_sibling();
    while let Some(p) = prev {
        if !p.kind().contains("comment") {
            return Some(p);
        }
        prev = p.prev_sibling();
    }
    None
}

fn is_rust_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "scoped_identifier" if parent.child_by_field_name("name") == Some(cur) => cur = parent,
            "field_expression" if parent.child_by_field_name("field") == Some(cur) => cur = parent,
            "generic_function" if parent.child_by_field_name("function") == Some(cur) => {
                cur = parent
            }
            "parenthesized_expression" => cur = parent,
            "call_expression" => return parent.child_by_field_name("function") == Some(cur),
            "macro_invocation" => return parent.child_by_field_name("macro") == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_go_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "selector_expression" if parent.child_by_field_name("field") == Some(cur) => {
                cur = parent
            }
            "index_expression" if parent.child_by_field_name("operand") == Some(cur) => {
                cur = parent
            }
            "type_instantiation_expression" if parent.child_by_field_name("type") == Some(cur) => {
                cur = parent
            }
            "parenthesized_expression" => cur = parent,
            "call_expression" => return parent.child_by_field_name("function") == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_js_ts_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "member_expression" if parent.child_by_field_name("property") == Some(cur) => {
                cur = parent
            }
            "nested_identifier" if parent.child_by_field_name("property") == Some(cur) => {
                cur = parent
            }
            "instantiation_expression"
                if parent.child_by_field_name("function") == Some(cur)
                    || (parent.child_by_field_name("type_arguments") != Some(cur)
                        && parent.named_child(0) == Some(cur)) =>
            {
                cur = parent
            }
            "non_null_expression" | "parenthesized_expression" => cur = parent,
            "call_expression" => return parent.child_by_field_name("function") == Some(cur),
            "new_expression" => return parent.child_by_field_name("constructor") == Some(cur),
            "jsx_opening_element" | "jsx_self_closing_element" => {
                return parent.child_by_field_name("name") == Some(cur);
            }
            _ => return false,
        }
    }
    false
}

fn is_python_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "attribute" if parent.child_by_field_name("attribute") == Some(cur) => cur = parent,
            "parenthesized_expression" => cur = parent,
            "call" => return parent.child_by_field_name("function") == Some(cur),
            "decorator" => return true,
            _ => return false,
        }
    }
    false
}

fn is_java_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "method_invocation" => return parent.child_by_field_name("name") == Some(cur),
            "scoped_type_identifier"
                if parent.named_child(parent.named_child_count().saturating_sub(1))
                    == Some(cur) =>
            {
                cur = parent
            }
            "generic_type" if parent.named_child(0) == Some(cur) => cur = parent,
            "object_creation_expression" => return parent.child_by_field_name("type") == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_c_cpp_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "field_expression" if parent.child_by_field_name("field") == Some(cur) => cur = parent,
            "qualified_identifier" if parent.child_by_field_name("name") == Some(cur) => {
                cur = parent
            }
            "template_function" | "template_method" | "template_type"
                if parent.child_by_field_name("name") == Some(cur) =>
            {
                cur = parent
            }
            "parenthesized_expression" => cur = parent,
            "call_expression" => return parent.child_by_field_name("function") == Some(cur),
            "new_expression" => return parent.child_by_field_name("type") == Some(cur),
            _ => return false,
        }
    }
    false
}

fn node_slice<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    src.get(node.byte_range()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_kinds(
        lang: Language,
        rel_path: &str,
        src: &str,
        cases: &[(&str, u32, ReferenceKind)],
    ) {
        let tree = parse_for_classification(lang, Path::new(rel_path), src).expect("parse tree");
        for &(needle, line1, expected) in cases {
            let line = src.lines().nth((line1 - 1) as usize).expect("line exists");
            let byte_col = line.find(needle).expect("needle on line");
            let col1 = crate::workspace::utf8_byte_to_utf16_col(line, byte_col) + 1;
            let got = classify_reference_in_tree(lang, rel_path, src, &tree, line1, col1);
            assert_eq!(
                got,
                expected,
                "{rel_path}:{line1} `{needle}` sexp={}",
                tree.root_node().to_sexp()
            );
        }
    }

    #[test]
    fn classifies_rust_imports_macro_calls_inline_cfg_test_and_other_refs() {
        let src = r#"use crate::output::truncate_human;
pub fn prod(text: &str) {
    println!("{}", truncate_human(text));
    let _direct = crate::output::truncate_human(text);
    let _turbo = truncate_human::<String>(text);
    let _fn_ptr: fn(&str) = truncate_human;
    let _passed = apply(truncate_human);
}
#[cfg(not(test))]
pub fn prod_only(text: &str) { let _ = truncate_human(text); }
#[cfg_attr(test, allow(dead_code))]
pub fn annotated_prod(text: &str) { let _ = truncate_human(text); }
#[custom_attr(truncate_human(1))]
pub fn attr_mention() {}
#[cfg(test)]
mod tests {
    use super::truncate_human;
    fn helper(s: &str) { let _ = truncate_human(s); }
    #[test]
    fn works() { assert_eq!(truncate_human("abc"), "abc"); }
}
"#;
        assert_kinds(
            Language::Rust,
            "src/cmd.rs",
            src,
            &[
                ("truncate_human", 1, ReferenceKind::Import),
                ("truncate_human", 3, ReferenceKind::Caller),
                ("truncate_human", 4, ReferenceKind::Caller),
                ("truncate_human", 5, ReferenceKind::Caller),
                ("truncate_human", 6, ReferenceKind::Reference),
                ("truncate_human", 7, ReferenceKind::Reference),
                ("truncate_human", 10, ReferenceKind::Caller),
                ("truncate_human", 12, ReferenceKind::Caller),
                ("truncate_human", 13, ReferenceKind::Reference),
                ("truncate_human", 17, ReferenceKind::Import),
                ("truncate_human", 18, ReferenceKind::Test),
                ("truncate_human", 20, ReferenceKind::Test),
            ],
        );
    }

    #[test]
    fn classifies_ts_tsx_and_go_contexts() {
        let ts = r#"import { renderBadge, Dialog, acquire } from './ui';
export { renderBadge } from './ui';
export function run(items: string[], svc: { renderBadge: () => void }) {
    renderBadge();
    svc?.renderBadge();
    const d = new Dialog();
    const el = <Dialog open={true} />;
    const mapped = items.map(renderBadge);
    using r = acquire();
    if (import.meta.vitest) { renderBadge(); } else { acquire(); }
    return [d, el, mapped, r];
}
export { Dialog };
"#;
        assert_kinds(
            Language::TypeScript,
            "src/app.tsx",
            ts,
            &[
                ("renderBadge", 1, ReferenceKind::Import),
                ("renderBadge", 2, ReferenceKind::Import),
                ("renderBadge", 4, ReferenceKind::Caller),
                ("renderBadge", 5, ReferenceKind::Caller),
                ("svc", 5, ReferenceKind::Reference),
                ("Dialog", 6, ReferenceKind::Caller),
                ("Dialog", 7, ReferenceKind::Caller),
                ("renderBadge", 8, ReferenceKind::Reference),
                ("acquire", 9, ReferenceKind::Caller),
                ("renderBadge", 10, ReferenceKind::Test),
                ("acquire", 10, ReferenceKind::Caller),
                ("Dialog", 13, ReferenceKind::Reference),
            ],
        );
        assert_kinds(
            Language::TypeScript,
            "src/inst.ts",
            "const f = (renderBadge<MyType>)();\n",
            &[
                ("renderBadge", 1, ReferenceKind::Caller),
                ("MyType", 1, ReferenceKind::Reference),
            ],
        );

        let go = r#"package main
import "testing"
func run(svc *Svc) {
    svc.DoWork()
    _ = svc.DoWork
}
func TestConnection() { DoWork() }
func TestWork(t *testing.T) { DoWork() }
"#;
        assert_kinds(
            Language::Go,
            "pkg/app.go",
            go,
            &[
                ("DoWork", 4, ReferenceKind::Caller),
                ("svc", 4, ReferenceKind::Reference),
                ("DoWork", 5, ReferenceKind::Reference),
                ("DoWork", 7, ReferenceKind::Caller),
                ("DoWork", 8, ReferenceKind::Test),
            ],
        );
    }

    #[test]
    fn classifies_python_java_and_cpp_contexts() {
        let py = r#"from auth import verify_token
def run(svc):
    verify_token("a")
    svc.verify_token("b")
    return list(map(verify_token, []))
def test_inline():
    verify_token("c")
"#;
        assert_kinds(
            Language::Python,
            "app/run.py",
            py,
            &[
                ("verify_token", 1, ReferenceKind::Import),
                ("verify_token", 3, ReferenceKind::Caller),
                ("verify_token", 4, ReferenceKind::Caller),
                ("verify_token", 5, ReferenceKind::Reference),
                ("verify_token", 7, ReferenceKind::Test),
            ],
        );

        let java = r#"import com.acme.AuthService;
class App {
    void run(AuthService s) {
        s.verify("ok");
        new AuthService();
        Runnable r = s::verify;
    }
    @Test
    void checksVerify() { new AuthService().verify("t"); }
}
"#;
        assert_kinds(
            Language::Java,
            "src/App.java",
            java,
            &[
                ("AuthService", 1, ReferenceKind::Import),
                ("verify", 4, ReferenceKind::Caller),
                ("AuthService", 5, ReferenceKind::Caller),
                ("verify", 6, ReferenceKind::Reference),
                ("verify", 9, ReferenceKind::Test),
            ],
        );

        let cpp = r#"using ns::run_job;
int run_job(int x);
void call(Worker& w) {
    run_job(1);
    w.run_job(2);
    w.run_job<int>(3);
    auto* b = new Box<int>();
    auto fn_ptr = &run_job;
}
"#;
        assert_kinds(
            Language::Cpp,
            "src/app.cpp",
            cpp,
            &[
                ("run_job", 1, ReferenceKind::Import),
                ("run_job", 2, ReferenceKind::Reference),
                ("run_job", 4, ReferenceKind::Caller),
                ("run_job", 5, ReferenceKind::Caller),
                ("run_job", 6, ReferenceKind::Caller),
                ("Box", 7, ReferenceKind::Caller),
                ("run_job", 8, ReferenceKind::Reference),
            ],
        );
    }

    #[test]
    fn golden_utf8_emoji_and_malformed_inputs_classify_without_panics() {
        // Non-BMP emoji + CJK prefixes before callees across languages must keep UTF-16 alignment.
        assert_kinds(
            Language::Rust,
            "src/utf8.rs",
            "#[cfg(all(/* 中文 🚀 */ test))]\nfn t() { println!(\"🚀 中 {}\", target(1)); }\nfn p() { let _ = \"🚀\"; target(2); }\n",
            &[
                ("target", 2, ReferenceKind::Test),
                ("target", 3, ReferenceKind::Caller),
            ],
        );
        assert_kinds(
            Language::TypeScript,
            "src/utf8.ts",
            "const s = \"🚀中文\"; target(s);\n",
            &[("target", 1, ReferenceKind::Caller)],
        );
        assert_kinds(
            Language::Go,
            "pkg/utf8.go",
            "package p\nfunc f() { _ = \"🚀中文\"; target() }\n",
            &[("target", 2, ReferenceKind::Caller)],
        );
        assert_kinds(
            Language::Python,
            "app/utf8.py",
            "x = \"🚀中文\"; target(x)\n",
            &[("target", 1, ReferenceKind::Caller)],
        );
        // Out-of-bounds line/col and malformed UTF-8 syntax must never panic.
        let malformed = "fn broken( { /* 中文 🚀 */ #[cfg(all(未闭合 target(";
        let tree = parse_for_classification(Language::Rust, Path::new("src/bad.rs"), malformed)
            .expect("tree-sitter recovers malformed input");
        let _ = classify_reference_in_tree(Language::Rust, "src/bad.rs", malformed, &tree, 99, 99);
        let _ = classify_reference_in_tree(Language::Rust, "src/bad.rs", "", &tree, 1, 1);
    }
}
