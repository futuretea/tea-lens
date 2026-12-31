use tree_sitter::Node;

use crate::protocol::Language;

fn node_slice<'a>(node: Node<'_>, src: &'a str) -> &'a str {
    src.get(node.byte_range()).unwrap_or("")
}

pub(crate) fn is_extra_inline_test_context(lang: Language, leaf: Node<'_>, src: &str) -> bool {
    match lang {
        Language::Kotlin => is_kotlin_test_context(leaf, src),
        Language::Scala => is_scala_test_context(leaf, src),
        Language::Swift => is_swift_test_context(leaf, src),
        Language::Php => is_php_test_context(leaf, src),
        Language::Ruby => is_ruby_test_context(leaf, src),
        Language::CSharp => is_csharp_test_context(leaf, src),
        Language::Lua => false,
        _ => false,
    }
}

fn simple_annotation_name(raw: &str) -> &str {
    let stripped = raw
        .trim()
        .trim_start_matches('@')
        .split('(')
        .next()
        .unwrap_or("")
        .trim();
    stripped.rsplit('.').next().unwrap_or(stripped)
}

fn is_jvm_test_annotation_name(simple: &str) -> bool {
    matches!(
        simple,
        "Test"
            | "ParameterizedTest"
            | "RepeatedTest"
            | "TestFactory"
            | "BeforeEach"
            | "AfterEach"
            | "BeforeAll"
            | "AfterAll"
            | "BeforeTest"
            | "AfterTest"
    )
}

fn is_kotlin_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "function_declaration" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "modifiers" {
                    let mut mc = ch.walk();
                    for m in ch.named_children(&mut mc) {
                        if m.kind() == "annotation"
                            && is_jvm_test_annotation_name(simple_annotation_name(node_slice(
                                m, src,
                            )))
                        {
                            return true;
                        }
                    }
                }
            }
        }
        cur = node.parent();
    }
    false
}

fn is_scala_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "function_definition" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "annotation"
                    && is_jvm_test_annotation_name(simple_annotation_name(node_slice(ch, src)))
                {
                    return true;
                }
            }
        }
        cur = node.parent();
    }
    false
}

fn is_swift_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "function_declaration" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "attribute" && simple_annotation_name(node_slice(ch, src)) == "Test"
                {
                    return true;
                }
                if ch.kind() == "modifiers" {
                    let mut mc = ch.walk();
                    for m in ch.named_children(&mut mc) {
                        if m.kind() == "attribute"
                            && simple_annotation_name(node_slice(m, src)) == "Test"
                        {
                            return true;
                        }
                    }
                }
            }
        }
        if node.kind() == "class_declaration" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "inheritance_specifier"
                    && node_slice(ch, src).contains("XCTestCase")
                {
                    return true;
                }
            }
        }
        cur = node.parent();
    }
    false
}

fn is_php_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "method_declaration"
            && let Some(attrs) = node.child_by_field_name("attributes")
            && has_php_test_attribute(attrs, src)
        {
            return true;
        }
        if node.kind() == "class_declaration" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "base_clause" && node_slice(ch, src).contains("TestCase") {
                    return true;
                }
            }
        }
        cur = node.parent();
    }
    false
}

fn has_php_test_attribute(attr_list: Node<'_>, src: &str) -> bool {
    let mut cursor = attr_list.walk();
    for group in attr_list.named_children(&mut cursor) {
        if group.kind() != "attribute_group" {
            continue;
        }
        let mut gc = group.walk();
        for attr in group.named_children(&mut gc) {
            if attr.kind() != "attribute" {
                continue;
            }
            let mut ac = attr.walk();
            for ch in attr.named_children(&mut ac) {
                if matches!(ch.kind(), "name" | "qualified_name" | "relative_name") {
                    let raw = node_slice(ch, src).trim();
                    let simple = raw.rsplit('\\').next().unwrap_or(raw);
                    if simple == "Test" {
                        return true;
                    }
                    break;
                }
            }
        }
    }
    false
}

fn is_ruby_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "class"
            && let Some(sup) = node.child_by_field_name("superclass")
        {
            let txt = node_slice(sup, src);
            if txt.contains("TestCase") || txt.contains("Minitest::Test") {
                return true;
            }
        }
        cur = node.parent();
    }
    false
}

fn is_csharp_test_context(leaf: Node<'_>, src: &str) -> bool {
    let mut cur = Some(leaf);
    while let Some(node) = cur {
        if node.kind() == "method_declaration" {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() == "attribute_list" && has_csharp_test_attr(ch, src) {
                    return true;
                }
            }
        }
        cur = node.parent();
    }
    false
}

fn has_csharp_test_attr(attr_list: Node<'_>, src: &str) -> bool {
    let mut cursor = attr_list.walk();
    for ch in attr_list.named_children(&mut cursor) {
        if ch.kind() == "attribute"
            && let Some(name) = ch.child_by_field_name("name")
        {
            let raw = node_slice(name, src).trim();
            let simple = raw.rsplit('.').next().unwrap_or(raw);
            let bare = simple.strip_suffix("Attribute").unwrap_or(simple);
            if matches!(
                bare,
                "Fact"
                    | "Theory"
                    | "Test"
                    | "TestMethod"
                    | "TestCase"
                    | "DataTestMethod"
                    | "SetUp"
                    | "TearDown"
            ) {
                return true;
            }
        }
    }
    false
}
