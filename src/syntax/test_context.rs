use tree_sitter::Node;

use crate::protocol::Language;
use crate::syntax::test_context_extra::is_extra_inline_test_context;

/// Detect whether `leaf` lies inside an inline test scope within a non-test source file
/// (e.g. Rust `#[cfg(test)] mod tests` / `#[test]` / `#![cfg(test)]`, Go `func Test*(t *testing.T)`,
/// Python `def test_*` / `TestCase`, Java/Kotlin/Scala `@Test`, Swift `@Test` / `XCTestCase`,
/// PHP `#[Test]` / `TestCase`, Ruby `TestCase`, C# `[Fact]`/`[Test]`, JS/TS `import.meta.vitest`, C++ `TEST*`).
pub(crate) fn is_inline_test_context(lang: Language, leaf: Node<'_>, src: &str) -> bool {
    match lang {
        Language::Rust => is_rust_test_context(leaf, src),
        Language::Go => is_go_test_context(leaf, src),
        Language::Python => is_python_test_context(leaf, src),
        Language::Java => is_java_test_context(leaf, src),
        Language::TypeScript | Language::JavaScript => is_js_ts_inline_test(leaf, src),
        Language::C | Language::Cpp => is_cpp_inline_test(leaf, src),
        other => is_extra_inline_test_context(other, leaf, src),
    }
}

fn is_rust_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        match node.kind() {
            "mod_item"
            | "function_item"
            | "impl_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "type_item"
            | "const_item"
            | "static_item"
            | "macro_invocation"
            | "expression_statement" => {
                if has_rust_test_outer_attr(node, src) {
                    return true;
                }
                if let Some(body) = node.child_by_field_name("body")
                    && has_rust_test_inner_attr(body, src)
                {
                    return true;
                }
            }
            "source_file" if has_rust_test_inner_attr(node, src) => return true,
            _ => {}
        }
        cur = node.parent();
    }
    false
}

fn has_rust_test_outer_attr(item: Node<'_>, src: &str) -> bool {
    let mut prev = item.prev_named_sibling();
    while let Some(sib) = prev {
        match sib.kind() {
            "attribute_item" => {
                if is_rust_test_attribute(node_slice(sib, src)) {
                    return true;
                }
            }
            "line_comment" | "block_comment" => {}
            _ => break,
        }
        prev = sib.prev_named_sibling();
    }
    false
}

fn has_rust_test_inner_attr(container: Node<'_>, src: &str) -> bool {
    let mut cursor = container.walk();
    for ch in container.named_children(&mut cursor) {
        if ch.kind() == "inner_attribute_item" && is_rust_test_attribute(node_slice(ch, src)) {
            return true;
        }
    }
    false
}

fn is_rust_test_attribute(raw_attr: &str) -> bool {
    let inner = raw_attr
        .trim()
        .strip_prefix("#![")
        .or_else(|| raw_attr.trim().strip_prefix("#["))
        .and_then(|s| s.strip_suffix(']'))
        .map(str::trim)
        .unwrap_or("");
    if inner.is_empty() {
        return false;
    }
    let path = inner
        .split('(')
        .next()
        .unwrap_or(inner)
        .trim()
        .replace(' ', "");
    if path == "cfg" {
        return cfg_expr_requires_test(inner);
    }
    matches!(
        path.as_str(),
        "test" | "rstest" | "test_case" | "proptest" | "bench"
    ) || path.ends_with("::test")
        || path.ends_with("::rstest")
        || path.ends_with("::test_case")
        || path.ends_with("::proptest")
        || path.ends_with("::bench")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CfgVal {
    True,
    False,
    Unknown,
}

impl CfgVal {
    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }
}

const MAX_CFG_DEPTH: usize = 64;

/// Evaluate a Rust `cfg(...)` expression under Kleene 3-valued logic with `test = False` and all
/// other atoms `Unknown`. Returns `true` iff the item is guaranteed NOT to compile when `test` is
/// disabled (i.e. `cfg(test)`, `cfg(all(unix, test))`, `cfg(not(not(test)))` → true;
/// `cfg(any(test, unix))`, `cfg(not(test))`, `cfg(feature = "test")` → false).
fn cfg_expr_requires_test(inner: &str) -> bool {
    let Some(open) = inner.find('(') else {
        return false;
    };
    let Some(close) = inner.rfind(')') else {
        return false;
    };
    let mut parser = CfgParser {
        src: &inner[open + 1..close],
        pos: 0,
    };
    parser.eval_expr(0) == CfgVal::False
}

struct CfgParser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> CfgParser<'a> {
    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn advance_char(&mut self) {
        if let Some(ch) = self.rest().chars().next() {
            self.pos += ch.len_utf8();
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            let before = self.pos;
            while let Some(ch) = self.rest().chars().next() {
                if ch.is_whitespace() {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            if self.rest().starts_with("//") {
                self.pos += 2;
                while let Some(ch) = self.rest().chars().next() {
                    self.pos += ch.len_utf8();
                    if ch == '\n' {
                        break;
                    }
                }
            } else if self.rest().starts_with("/*") {
                self.skip_block_comment();
            }
            if self.pos == before {
                break;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        let mut depth = 1usize;
        while depth > 0 && self.pos < self.src.len() {
            if self.rest().starts_with("/*") {
                self.pos += 2;
                depth += 1;
            } else if self.rest().starts_with("*/") {
                self.pos += 2;
                depth -= 1;
            } else {
                self.advance_char();
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.as_bytes().get(self.pos).copied()
    }

    fn read_ident(&mut self) -> &'a str {
        let bytes = self.src.as_bytes();
        let start = self.pos;
        while self.pos < bytes.len()
            && (bytes[self.pos].is_ascii_alphanumeric() || bytes[self.pos] == b'_')
        {
            self.pos += 1;
        }
        &self.src[start..self.pos]
    }

    fn skip_string(&mut self) {
        self.advance_char(); // opening '"'
        while self.pos < self.src.len() {
            match self.peek() {
                Some(b'\\') => {
                    self.pos += 1;
                    self.advance_char();
                }
                Some(b'"') => {
                    self.pos += 1;
                    return;
                }
                _ => self.advance_char(),
            }
        }
    }

    fn eval_expr(&mut self, depth: usize) -> CfgVal {
        if depth >= MAX_CFG_DEPTH {
            return CfgVal::Unknown;
        }
        self.skip_ws_and_comments();
        let ident = self.read_ident();
        if ident.is_empty() {
            return CfgVal::Unknown;
        }
        self.skip_ws_and_comments();
        match self.peek() {
            Some(b'(') => self.eval_combinator(ident, depth + 1),
            Some(b'=') => {
                self.pos += 1;
                self.skip_ws_and_comments();
                if self.peek() == Some(b'"') {
                    self.skip_string();
                } else {
                    self.read_ident();
                }
                CfgVal::Unknown
            }
            _ => {
                if ident == "test" {
                    CfgVal::False
                } else {
                    CfgVal::Unknown
                }
            }
        }
    }

    fn eval_combinator(&mut self, ident: &str, depth: usize) -> CfgVal {
        self.pos += 1; // consume '('
        let mut args = Vec::new();
        loop {
            self.skip_ws_and_comments();
            match self.peek() {
                None => break,
                Some(b')') => {
                    self.pos += 1;
                    break;
                }
                Some(b',') => {
                    self.pos += 1;
                }
                _ => {
                    let before = self.pos;
                    args.push(self.eval_expr(depth));
                    if self.pos == before {
                        self.advance_char();
                    }
                }
            }
        }
        match ident {
            "not" => args.first().copied().unwrap_or(CfgVal::Unknown).not(),
            "all" => eval_cfg_all(&args),
            "any" => eval_cfg_any(&args),
            _ => CfgVal::Unknown,
        }
    }
}

fn eval_cfg_all(args: &[CfgVal]) -> CfgVal {
    if args.contains(&CfgVal::False) {
        CfgVal::False
    } else if args.iter().all(|v| *v == CfgVal::True) {
        CfgVal::True
    } else {
        CfgVal::Unknown
    }
}

fn eval_cfg_any(args: &[CfgVal]) -> CfgVal {
    if args.contains(&CfgVal::True) {
        CfgVal::True
    } else if !args.is_empty() && args.iter().all(|v| *v == CfgVal::False) {
        CfgVal::False
    } else {
        CfgVal::Unknown
    }
}

fn is_go_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "function_declaration"
            && let Some(name) = node.child_by_field_name("name")
            && let Some(params) = node.child_by_field_name("parameters")
        {
            let fn_name = node_slice(name, src);
            let param_txt = node_slice(params, src);
            if (fn_name.starts_with("Test")
                || fn_name.starts_with("Benchmark")
                || fn_name.starts_with("Fuzz"))
                && param_txt.contains("*testing.")
            {
                return true;
            }
        }
        cur = node.parent();
    }
    false
}

fn is_python_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "function_definition"
            && let Some(name) = node.child_by_field_name("name")
            && node_slice(name, src).starts_with("test_")
        {
            return true;
        }
        if node.kind() == "class_definition"
            && let Some(name) = node.child_by_field_name("name")
            && node_slice(name, src).starts_with("Test")
            && node
                .child_by_field_name("superclasses")
                .is_some_and(|s| node_slice(s, src).contains("TestCase"))
        {
            return true;
        }
        cur = node.parent();
    }
    false
}

fn is_java_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "method_declaration" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "modifiers" && has_java_test_annotation(ch, src) {
                    return true;
                }
            }
        }
        cur = node.parent();
    }
    false
}

fn has_java_test_annotation(modifiers: Node<'_>, src: &str) -> bool {
    let mut cursor = modifiers.walk();
    for ch in modifiers.named_children(&mut cursor) {
        if matches!(ch.kind(), "marker_annotation" | "annotation") {
            let txt = node_slice(ch, src);
            let name = txt
                .trim()
                .trim_start_matches('@')
                .split('(')
                .next()
                .unwrap_or("")
                .trim();
            let simple = name.rsplit('.').next().unwrap_or(name);
            if matches!(
                simple,
                "Test"
                    | "ParameterizedTest"
                    | "RepeatedTest"
                    | "TestFactory"
                    | "BeforeEach"
                    | "AfterEach"
                    | "BeforeAll"
                    | "AfterAll"
            ) {
                return true;
            }
        }
    }
    false
}

fn is_js_ts_inline_test(leaf: Node<'_>, src: &str) -> bool {
    let mut prev = leaf;
    let mut cur = leaf.parent();
    while let Some(node) = cur {
        if node.kind() == "if_statement"
            && node.child_by_field_name("consequence") == Some(prev)
            && let Some(cond) = node.child_by_field_name("condition")
        {
            let trimmed = node_slice(cond, src)
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .trim();
            if trimmed.contains("import.meta.vitest") && !trimmed.starts_with('!') {
                return true;
            }
        }
        prev = node;
        cur = node.parent();
    }
    false
}

fn is_cpp_inline_test(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "function_definition"
            && let Some(decl) = node.child_by_field_name("declarator")
            && let Some(callee) = decl.child_by_field_name("declarator")
        {
            let name = node_slice(callee, src).trim();
            if matches!(
                name,
                "TEST" | "TEST_F" | "TEST_P" | "TEST_CASE" | "SCENARIO"
            ) {
                return true;
            }
        }
        cur = node.parent();
    }
    false
}

fn node_slice<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    src.get(node.byte_range()).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rust_test_attributes_with_three_valued_cfg_logic() {
        assert!(is_rust_test_attribute("#[test]"));
        assert!(is_rust_test_attribute(
            "#[tokio::test(flavor = \"multi_thread\")]"
        ));
        assert!(is_rust_test_attribute("#[cfg(test)]"));
        assert!(is_rust_test_attribute("#[cfg(all(unix, test))]"));
        assert!(is_rust_test_attribute("#[cfg(not(not(test)))]"));
        assert!(is_rust_test_attribute("#![cfg(test)]"));
        // Non-test-only / production-compiled predicates must return false.
        assert!(!is_rust_test_attribute("#[cfg(not(test))]"));
        assert!(!is_rust_test_attribute("#[cfg(all(unix, not(test)))]"));
        assert!(!is_rust_test_attribute("#[cfg(any(test, unix))]"));
        assert!(!is_rust_test_attribute(
            "#[cfg(any(test, feature = \"test-utils\"))]"
        ));
        assert!(!is_rust_test_attribute("#[cfg(feature = \"test\")]"));
        assert!(!is_rust_test_attribute(
            "#[cfg_attr(test, allow(dead_code))]"
        ));
        // UTF-8 comments, line comments, escaped UTF-8 strings, and deep nesting must never panic.
        assert!(is_rust_test_attribute("#[cfg(all(/* 中文 */ test))]"));
        assert!(is_rust_test_attribute(
            "#[cfg(all(\n    // 测试环境\n    test,\n    unix,\n))]"
        ));
        assert!(!is_rust_test_attribute(
            "#[cfg(all(\n    // test\n    unix,\n))]"
        ));
        assert!(!is_rust_test_attribute("#[cfg(all(/* 🚀 */ unix))]"));
        assert!(!is_rust_test_attribute("#[cfg(feature = \"a\\中\")]"));
        let deep = format!("#[cfg({}test{})]", "not(".repeat(100), ")".repeat(100));
        assert!(!is_rust_test_attribute(&deep));
    }
}
