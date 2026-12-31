use tree_sitter::Node;

use super::{find_child_by_kind, is_upper_const_ident, join_container};
use crate::syntax::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, false, &mut symbols, &mut imports);
    (symbols, imports)
}

fn is_swift_exported(node: Node<'_>, src: &str, in_protocol: bool) -> bool {
    if let Some(mods) = find_child_by_kind(node, "modifiers") {
        let mut cursor = mods.walk();
        for ch in mods.named_children(&mut cursor) {
            if ch.kind() == "visibility_modifier" {
                let vis = node_text(ch, src).trim();
                return matches!(vis, "public" | "open" | "package");
            }
        }
    }
    in_protocol
}

fn is_swift_static_let(node: Node<'_>, src: &str) -> bool {
    let is_let = find_child_by_kind(node, "value_binding_pattern")
        .and_then(|v| v.child_by_field_name("mutability"))
        .is_some_and(|m| node_text(m, src).trim() == "let");
    let is_static = find_child_by_kind(node, "modifiers")
        .is_some_and(|m| node_text(m, src).split_whitespace().any(|t| t == "static"));
    is_let && is_static
}

fn extract_children(
    parent: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_protocol: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "import_declaration" if container.is_none() => extract_import(child, src, imports),
            "class_declaration" => {
                extract_class(child, src, container, container_exported, symbols, imports)
            }
            "protocol_declaration" => {
                extract_protocol(child, src, container, container_exported, symbols, imports)
            }
            "function_declaration" | "protocol_function_declaration" => {
                extract_function(
                    child,
                    src,
                    container,
                    container_exported,
                    in_protocol,
                    symbols,
                );
            }
            "init_declaration" => {
                extract_init(
                    child,
                    src,
                    container,
                    container_exported,
                    in_protocol,
                    symbols,
                );
            }
            "typealias_declaration" | "associatedtype_declaration" => {
                extract_typealias(
                    child,
                    src,
                    container,
                    container_exported,
                    in_protocol,
                    symbols,
                );
            }
            "property_declaration" => {
                extract_property(
                    child,
                    src,
                    container,
                    container_exported,
                    in_protocol,
                    symbols,
                );
            }
            _ => {}
        }
    }
}

fn extract_import(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    if let Some(ident) = find_child_by_kind(node, "identifier") {
        let name: String = node_text(ident, src)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if !name.is_empty() {
            imports.push(name);
        }
    }
}

fn extract_class(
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
    let name = node_text(name_node, src).trim().to_string();
    if name.is_empty() {
        return;
    }
    let decl_kind = node
        .child_by_field_name("declaration_kind")
        .map(|k| node_text(k, src).trim())
        .unwrap_or("class");
    let exported =
        container_exported && (decl_kind == "extension" || is_swift_exported(node, src, false));
    if decl_kind != "extension" {
        let kind = match decl_kind {
            "struct" => "struct",
            "enum" => "enum",
            "actor" => "actor",
            _ => "class",
        };
        symbols.push(make_parsed_symbol(
            kind,
            name_node,
            node,
            container.map(str::to_string),
            exported,
            src,
        ));
    }
    if let Some(body) = node.child_by_field_name("body") {
        let nested = join_container(container, &name);
        extract_children(body, src, Some(&nested), exported, false, symbols, imports);
    }
}

fn extract_protocol(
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
    let name = node_text(name_node, src).trim().to_string();
    if name.is_empty() {
        return;
    }
    let exported = container_exported && is_swift_exported(node, src, false);
    symbols.push(make_parsed_symbol(
        "protocol",
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
    if let Some(body) = node.child_by_field_name("body") {
        let nested = join_container(container, &name);
        extract_children(body, src, Some(&nested), exported, true, symbols, imports);
    }
}

fn extract_function(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_protocol: bool,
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
    let exported = container_exported && is_swift_exported(node, src, in_protocol);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_init(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_protocol: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let exported = container_exported && is_swift_exported(node, src, in_protocol);
    symbols.push(make_parsed_symbol(
        "constructor",
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_typealias(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_protocol: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let exported = container_exported && is_swift_exported(node, src, in_protocol);
    symbols.push(make_parsed_symbol(
        "type",
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_property(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_protocol: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(pat) = node.child_by_field_name("name") else {
        return;
    };
    let name_node = pat.child_by_field_name("bound_identifier").unwrap_or(pat);
    let name = node_text(name_node, src).trim();
    if name.is_empty() {
        return;
    }
    if !(is_swift_static_let(node, src) || container.is_none() && is_upper_const_ident(name)) {
        return;
    }
    let exported = container_exported && is_swift_exported(node, src, in_protocol);
    symbols.push(make_parsed_symbol(
        "const",
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};

    #[test]
    fn extracts_swift_structs_classes_protocols_extensions_and_imports() {
        let src = r#"import Foundation
import TokenStore

public typealias TokenId = String
public let MAX_RETRIES = 3

/// Authenticates API requests.
public struct AuthService {
    public static let defaultTtl = 60

    public init(secret: String) {}

    public func verifyToken(_ token: String) -> Bool {
        return !token.isEmpty
    }

    private func audit() {}
}

public protocol Verifier {
    func check(_ raw: String) -> Bool
}

extension AuthService {
    public func refresh() -> Bool { true }
}
"#;
        let info = analyze_file(Language::Swift, Path::new("AuthService.swift"), src).unwrap();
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
                ("type", "TokenId", true, None),
                ("const", "MAX_RETRIES", true, None),
                ("struct", "AuthService", true, None),
                ("const", "defaultTtl", true, Some("AuthService")),
                ("constructor", "init", true, Some("AuthService")),
                ("method", "verifyToken", true, Some("AuthService")),
                ("method", "audit", false, Some("AuthService")),
                ("protocol", "Verifier", true, None),
                ("method", "check", true, Some("Verifier")),
                ("method", "refresh", true, Some("AuthService")),
            ]
        );
        assert_eq!(
            info.symbols[2].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 14).as_deref(),
            Some("AuthService.verifyToken")
        );
        assert_eq!(info.local_imports, vec!["Foundation", "TokenStore"]);
    }
}
