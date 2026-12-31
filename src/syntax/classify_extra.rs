use tree_sitter::Node;

use crate::protocol::Language;

fn node_slice<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    src.get(node.byte_range()).unwrap_or("")
}

pub(crate) fn is_extra_import_node(lang: Language, node: Node<'_>, src: &str) -> bool {
    let kind = node.kind();
    match lang {
        Language::Kotlin => kind == "import",
        Language::Scala | Language::Swift => kind == "import_declaration",
        Language::Php => matches!(
            kind,
            "namespace_use_declaration"
                | "require_expression"
                | "require_once_expression"
                | "include_expression"
                | "include_once_expression"
        ),
        Language::Ruby => is_ruby_require_call(node, src),
        Language::CSharp => kind == "using_directive",
        Language::Lua => is_lua_require_call(node, src),
        _ => false,
    }
}

fn is_ruby_require_call(node: Node<'_>, src: &str) -> bool {
    if node.kind() != "call" {
        return false;
    }
    let Some(method) = node.child_by_field_name("method") else {
        return false;
    };
    let name = node_slice(method, src).trim();
    matches!(name, "require" | "require_relative" | "load" | "autoload")
        && node
            .child_by_field_name("receiver")
            .is_none_or(|r| node_slice(r, src).trim() == "Kernel")
}

fn is_lua_require_call(node: Node<'_>, src: &str) -> bool {
    if node.kind() == "assignment_statement" {
        let mut cursor = node.walk();
        for ch in node.named_children(&mut cursor) {
            if ch.kind() == "expression_list" {
                let mut ec = ch.walk();
                if ch
                    .named_children(&mut ec)
                    .any(|e| is_lua_direct_require_call(e, src))
                {
                    return true;
                }
            }
        }
        return false;
    }
    is_lua_direct_require_call(node, src)
}

fn is_lua_direct_require_call(node: Node<'_>, src: &str) -> bool {
    if node.kind() != "function_call" {
        return false;
    }
    let Some(callee) = node.child_by_field_name("name") else {
        return false;
    };
    let name = node_slice(callee, src).trim();
    if name == "require" {
        return true;
    }
    if name == "pcall"
        && let Some(args) = node.child_by_field_name("arguments")
        && let Some(first) = args.named_child(0)
    {
        return node_slice(first, src).trim() == "require";
    }
    false
}

pub(crate) fn is_extra_callee(lang: Language, leaf: Node<'_>, src: &str) -> bool {
    match lang {
        Language::Kotlin => is_kotlin_callee(leaf),
        Language::Scala => is_scala_callee(leaf),
        Language::Swift => is_swift_callee(leaf),
        Language::Php => is_php_callee(leaf),
        Language::Ruby => is_ruby_callee(leaf, src),
        Language::CSharp => is_csharp_callee(leaf),
        Language::Lua => is_lua_callee(leaf),
        _ => false,
    }
}

fn is_last_named_child(parent: Node<'_>, child: Node<'_>) -> bool {
    let count = parent.named_child_count();
    count > 0 && parent.named_child(count - 1) == Some(child)
}

fn is_kotlin_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "navigation_expression" if is_last_named_child(parent, cur) => cur = parent,
            "user_type" if is_last_named_child(parent, cur) => cur = parent,
            "parenthesized_expression" => cur = parent,
            "call_expression" => return parent.named_child(0) == Some(cur),
            "constructor_invocation" => return parent.named_child(0) == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_scala_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "field_expression" if parent.child_by_field_name("field") == Some(cur) => cur = parent,
            "generic_function" if parent.child_by_field_name("function") == Some(cur) => {
                cur = parent
            }
            "generic_type" if parent.child_by_field_name("type") == Some(cur) => cur = parent,
            "stable_type_identifier" if is_last_named_child(parent, cur) => cur = parent,
            "parenthesized_expression" => cur = parent,
            "call_expression" => return parent.child_by_field_name("function") == Some(cur),
            "instance_expression" => {
                return parent.child_by_field_name("arguments") != Some(cur)
                    && parent.named_child(0) == Some(cur);
            }
            _ => return false,
        }
    }
    false
}

fn is_swift_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "navigation_suffix" | "navigation_expression" if is_last_named_child(parent, cur) => {
                cur = parent
            }
            "user_type" if is_last_named_child(parent, cur) => cur = parent,
            "call_expression" => return parent.named_child(0) == Some(cur),
            "constructor_expression" => {
                return parent.child_by_field_name("constructed_type") == Some(cur);
            }
            "macro_invocation" => return parent.named_child(0) == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_php_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "qualified_name" if is_last_named_child(parent, cur) => cur = parent,
            "parenthesized_expression" => cur = parent,
            "function_call_expression" => {
                return parent.child_by_field_name("function") == Some(cur);
            }
            "member_call_expression"
            | "nullsafe_member_call_expression"
            | "scoped_call_expression" => {
                return parent.child_by_field_name("name") == Some(cur);
            }
            "object_creation_expression" => return parent.named_child(0) == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_ruby_callee(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "scope_resolution" if parent.child_by_field_name("name") == Some(cur) => cur = parent,
            "call" => {
                if parent.child_by_field_name("method") == Some(cur) {
                    return true;
                }
                if parent.child_by_field_name("receiver") == Some(cur)
                    && parent
                        .child_by_field_name("method")
                        .is_some_and(|m| node_slice(m, src).trim() == "new")
                {
                    return true;
                }
                return false;
            }
            _ => return false,
        }
    }
    false
}

fn is_csharp_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "generic_name" if parent.named_child(0) == Some(cur) => cur = parent,
            "member_access_expression" | "member_binding_expression" | "qualified_name"
                if parent.child_by_field_name("name") == Some(cur) =>
            {
                cur = parent
            }
            "parenthesized_expression" => cur = parent,
            "invocation_expression" => return parent.child_by_field_name("function") == Some(cur),
            "object_creation_expression" => return parent.child_by_field_name("type") == Some(cur),
            _ => return false,
        }
    }
    false
}

fn is_lua_callee(leaf: Node<'_>) -> bool {
    let mut cur = leaf;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "dot_index_expression" if parent.child_by_field_name("field") == Some(cur) => {
                cur = parent
            }
            "method_index_expression" if parent.child_by_field_name("method") == Some(cur) => {
                cur = parent
            }
            "parenthesized_expression" => cur = parent,
            "function_call" => return parent.child_by_field_name("name") == Some(cur),
            _ => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::protocol::Language;
    use crate::syntax::classify::{
        ReferenceKind, classify_reference_in_tree, parse_for_classification,
    };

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
            assert_eq!(got, expected, "{rel_path}:{line1} `{needle}`");
        }
    }

    #[test]
    fn classifies_kotlin_scala_and_swift_contexts() {
        let kt = r#"import com.acme.AuthService
fun run(s: AuthService) {
    s.verify("ok")
    AuthService()
    val f = s::verify
}
@Test
fun checksVerify() { AuthService().verify("t") }
"#;
        assert_kinds(
            Language::Kotlin,
            "src/App.kt",
            kt,
            &[
                ("AuthService", 1, ReferenceKind::Import),
                ("AuthService", 2, ReferenceKind::Reference),
                ("verify", 3, ReferenceKind::Caller),
                ("AuthService", 4, ReferenceKind::Caller),
                ("verify", 5, ReferenceKind::Reference),
                ("verify", 8, ReferenceKind::Test),
            ],
        );

        let scala = r#"import com.acme.AuthService
object App {
  def run(s: AuthService): Unit = {
    s.verify("ok")
    new AuthService()
  }
  @Test
  def checksVerify(): Unit = s.verify("t")
}
"#;
        assert_kinds(
            Language::Scala,
            "src/App.scala",
            scala,
            &[
                ("AuthService", 1, ReferenceKind::Import),
                ("AuthService", 3, ReferenceKind::Reference),
                ("verify", 4, ReferenceKind::Caller),
                ("AuthService", 5, ReferenceKind::Caller),
                ("verify", 8, ReferenceKind::Test),
            ],
        );

        let swift = r#"import AuthKit
func run(_ s: AuthService) {
    s.verify("ok")
    let x = AuthService()
    let _ = s
}
@Test func checksVerify() { AuthService().verify("t") }
"#;
        assert_kinds(
            Language::Swift,
            "Sources/App.swift",
            swift,
            &[
                ("AuthKit", 1, ReferenceKind::Import),
                ("AuthService", 2, ReferenceKind::Reference),
                ("verify", 3, ReferenceKind::Caller),
                ("AuthService", 4, ReferenceKind::Caller),
                ("verify", 7, ReferenceKind::Test),
            ],
        );
    }

    #[test]
    fn classifies_php_and_ruby_contexts() {
        let php = r#"<?php
use App\AuthService;
class Controller {
    #[Route("/api/Test")]
    public function handle(AuthService $s): void {
        $s->verify("ok");
        new AuthService();
    }
    #[Test]
    public function checksVerify(): void { (new AuthService())->verify("t"); }
}
class InlineTest extends TestCase {
    public function testIt(): void { (new AuthService())->verify("t"); }
}
"#;
        assert_kinds(
            Language::Php,
            "src/App.php",
            php,
            &[
                ("AuthService", 2, ReferenceKind::Import),
                ("AuthService", 5, ReferenceKind::Reference),
                ("verify", 6, ReferenceKind::Caller),
                ("AuthService", 7, ReferenceKind::Caller),
                ("verify", 10, ReferenceKind::Test),
                ("verify", 13, ReferenceKind::Test),
            ],
        );

        let ruby = r#"require_relative './auth_service'
def run(svc)
  svc.verify("ok")
  AuthService.new
  ref = AuthService
end
class InlineCheck < Minitest::Test
  def test_it; AuthService.new.verify("t"); end
end
"#;
        assert_kinds(
            Language::Ruby,
            "lib/app.rb",
            ruby,
            &[
                ("auth_service", 1, ReferenceKind::Import),
                ("verify", 3, ReferenceKind::Caller),
                ("AuthService", 4, ReferenceKind::Caller),
                ("AuthService", 5, ReferenceKind::Reference),
                ("verify", 8, ReferenceKind::Test),
            ],
        );
    }

    #[test]
    fn classifies_csharp_and_lua_contexts() {
        let csharp = r#"using Acme.AuthService;
class App {
    void Run(AuthService s) {
        s.Verify("ok");
        new AuthService();
        System.Action<string> f = s.Verify;
    }
    [Fact]
    void ChecksVerify() { new AuthService().Verify("t"); }
}
"#;
        assert_kinds(
            Language::CSharp,
            "src/App.cs",
            csharp,
            &[
                ("AuthService", 1, ReferenceKind::Import),
                ("AuthService", 3, ReferenceKind::Reference),
                ("Verify", 4, ReferenceKind::Caller),
                ("AuthService", 5, ReferenceKind::Caller),
                ("Verify", 6, ReferenceKind::Reference),
                ("Verify", 9, ReferenceKind::Test),
            ],
        );

        let lua = r#"local auth = require("auth")
local function run(svc)
  svc.verify("ok")
  svc:verify("ok")
  local f = svc.verify
end
"#;
        assert_kinds(
            Language::Lua,
            "lua/app.lua",
            lua,
            &[
                ("auth", 1, ReferenceKind::Import),
                ("verify", 3, ReferenceKind::Caller),
                ("verify", 4, ReferenceKind::Caller),
                ("verify", 5, ReferenceKind::Reference),
            ],
        );
    }
}
