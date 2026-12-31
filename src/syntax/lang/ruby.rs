use tree_sitter::Node;

use super::{find_child_by_kind, is_upper_const_ident, join_container};
use crate::protocol::OutlineItem;
use crate::syntax::{ParsedSymbol, format_compact_signature, leading_doc_line, node_text};
use crate::workspace::{line_text_1based, utf8_byte_to_utf16_col};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, &mut symbols, &mut imports);
    (symbols, imports)
}

fn extract_children(
    parent: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let mut member_public = true;
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "identifier" => match node_text(child, src).trim() {
                "private" => member_public = false,
                "public" | "protected" => member_public = true,
                _ => {}
            },
            "call" => {
                extract_ruby_call(child, src, container, container_exported, symbols, imports)
            }
            "module" | "class" => {
                extract_type_decl(child, src, container, container_exported, symbols, imports);
            }
            "method" => {
                extract_method(
                    child,
                    src,
                    container,
                    container_exported && member_public,
                    symbols,
                );
            }
            "singleton_method" => {
                extract_singleton_method(
                    child,
                    src,
                    container,
                    container_exported && member_public,
                    symbols,
                );
            }
            "assignment" => {
                extract_const_assignment(child, src, container, container_exported, symbols);
            }
            _ => {}
        }
    }
}

fn extract_ruby_call(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let Some(method_node) = node.child_by_field_name("method") else {
        return;
    };
    let method_name = node_text(method_node, src).trim();
    if matches!(method_name, "require" | "require_relative" | "load")
        && node
            .child_by_field_name("receiver")
            .is_none_or(|r| node_text(r, src).trim() == "Kernel")
    {
        if let Some(args) = node.child_by_field_name("arguments")
            && let Some(first) = args.named_child(0)
            && first.kind() == "string"
        {
            let spec = find_child_by_kind(first, "string_content")
                .map(|n| node_text(n, src))
                .unwrap_or("")
                .trim();
            if !spec.is_empty() {
                imports.push(spec.to_string());
            }
        }
        return;
    }
    // Handle `private def foo ... end` / `public def foo ... end` inline visibility wrappers.
    if matches!(method_name, "private" | "protected" | "public")
        && let Some(args) = node.child_by_field_name("arguments")
    {
        let exported = container_exported && method_name != "private";
        let mut cursor = args.walk();
        for arg in args.named_children(&mut cursor) {
            if arg.kind() == "method" {
                extract_method(arg, src, container, exported, symbols);
            } else if arg.kind() == "singleton_method" {
                extract_singleton_method(arg, src, container, exported, symbols);
            }
        }
    }
}

fn extract_type_decl(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let raw_name = node_text(name_node, src).trim();
    if raw_name.is_empty() {
        return;
    }
    let normalized = raw_name.replace("::", ".");
    let kind = if node.kind() == "module" {
        "module"
    } else {
        "class"
    };
    let leaf_name_node = if name_node.kind() == "scope_resolution" {
        name_node.child_by_field_name("name").unwrap_or(name_node)
    } else {
        name_node
    };
    symbols.push(make_ruby_symbol(
        kind,
        leaf_name_node,
        node,
        container.map(str::to_string),
        container_exported,
        src,
    ));
    if let Some(body) = node.child_by_field_name("body") {
        let nested = join_container(container, &normalized);
        extract_children(
            body,
            src,
            Some(&nested),
            container_exported,
            symbols,
            imports,
        );
    }
}

fn extract_method(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let kind = if container.is_some() {
        "method"
    } else {
        "function"
    };
    symbols.push(make_ruby_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_singleton_method(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let obj_container = node
        .child_by_field_name("object")
        .map(|o| node_text(o, src).trim())
        .filter(|s| !s.is_empty() && *s != "self")
        .map(|o| join_container(container, o))
        .or_else(|| container.map(str::to_string));
    symbols.push(make_ruby_symbol(
        "method",
        name_node,
        node,
        obj_container,
        exported,
        src,
    ));
}

fn extract_const_assignment(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(left) = node.child_by_field_name("left") else {
        return;
    };
    if left.kind() != "constant" {
        return;
    }
    let name = node_text(left, src).trim();
    if !is_upper_const_ident(name) {
        return;
    }
    symbols.push(make_ruby_symbol(
        "const",
        left,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn make_ruby_symbol(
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
    let head = node_text(decl_node, src).lines().next().unwrap_or("");
    ParsedSymbol {
        item: OutlineItem {
            kind: kind.to_string(),
            name,
            container,
            exported,
            signature: format_compact_signature(head),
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};

    #[test]
    fn extracts_ruby_modules_classes_methods_visibility_and_requires() {
        let src = r#"require 'json'
require_relative './token_store'

# Authenticates API requests.
module Auth
  MAX_RETRIES = 3

  class Service
    def self.build(secret)
      new(secret)
    end

    def verify_token(token)
      !token.empty?
    end

    private

    def audit
      nil
    end

    public def exposed_after_private
      true
    end
  end
end
"#;
        let info = analyze_file(Language::Ruby, Path::new("service.rb"), src).unwrap();
        let summary: Vec<_> = info
            .symbols
            .iter()
            .map(|s| {
                (
                    &s.item.kind[..],
                    &s.item.name[..],
                    s.item.exported,
                    s.item.container.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("module", "Auth", true, None),
                ("const", "MAX_RETRIES", true, Some("Auth")),
                ("class", "Service", true, Some("Auth")),
                ("method", "build", true, Some("Auth.Service")),
                ("method", "verify_token", true, Some("Auth.Service")),
                ("method", "audit", false, Some("Auth.Service")),
                (
                    "method",
                    "exposed_after_private",
                    true,
                    Some("Auth.Service")
                ),
            ]
        );
        assert_eq!(
            info.symbols[0].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 14).as_deref(),
            Some("Auth.Service.verify_token")
        );
        assert_eq!(info.local_imports, vec!["json", "./token_store"]);
    }
}
