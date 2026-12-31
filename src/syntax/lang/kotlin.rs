use tree_sitter::Node;

use super::{find_child_by_kind, has_direct_token, is_upper_const_ident, join_container};
use crate::syntax::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, &mut symbols, &mut imports);
    (symbols, imports)
}

fn is_kotlin_exported(node: Node<'_>, src: &str) -> bool {
    let Some(mods) = find_child_by_kind(node, "modifiers") else {
        return true;
    };
    let mut cursor = mods.walk();
    for ch in mods.named_children(&mut cursor) {
        if ch.kind() == "visibility_modifier" {
            let vis = node_text(ch, src).trim();
            return !matches!(vis, "private" | "internal");
        }
    }
    true
}

fn has_kotlin_modifier(node: Node<'_>, src: &str, keyword: &str) -> bool {
    let Some(mods) = find_child_by_kind(node, "modifiers") else {
        return false;
    };
    node_text(mods, src)
        .split_whitespace()
        .any(|tok| tok == keyword)
}

fn extract_children(
    parent: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "import" if container.is_none() => extract_import(child, src, imports),
            "class_declaration" => {
                extract_class(child, src, container, container_exported, symbols, imports);
            }
            "object_declaration" => {
                extract_object(child, src, container, container_exported, symbols, imports);
            }
            "companion_object" => {
                extract_companion(child, src, container, container_exported, symbols, imports);
            }
            "function_declaration" => {
                extract_function(child, src, container, container_exported, symbols);
            }
            "property_declaration" => {
                extract_property(child, src, container, container_exported, symbols);
            }
            "type_alias" => {
                extract_type_alias(child, src, container, container_exported, symbols);
            }
            _ => {}
        }
    }
}

fn extract_import(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    if let Some(target) = find_child_by_kind(node, "qualified_identifier")
        .or_else(|| find_child_by_kind(node, "identifier"))
    {
        let raw: String = node_text(target, src)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        if !raw.is_empty() {
            imports.push(raw);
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
    let kind = if has_direct_token(node, "interface") {
        "interface"
    } else if has_kotlin_modifier(node, src, "enum") {
        "enum"
    } else {
        "class"
    };
    let exported = container_exported && is_kotlin_exported(node, src);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
    if let Some(body) = find_child_by_kind(node, "class_body")
        .or_else(|| find_child_by_kind(node, "enum_class_body"))
    {
        let nested = join_container(container, &name);
        extract_children(body, src, Some(&nested), exported, symbols, imports);
    }
}

fn extract_object(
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
    let exported = container_exported && is_kotlin_exported(node, src);
    symbols.push(make_parsed_symbol(
        "object",
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
    if let Some(body) = find_child_by_kind(node, "class_body") {
        let nested = join_container(container, &name);
        extract_children(body, src, Some(&nested), exported, symbols, imports);
    }
}

fn extract_companion(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let exported = container_exported && is_kotlin_exported(node, src);
    let nested = match node.child_by_field_name("name") {
        Some(n) => {
            let name = node_text(n, src).trim();
            if !name.is_empty() {
                symbols.push(make_parsed_symbol(
                    "object",
                    n,
                    node,
                    container.map(str::to_string),
                    exported,
                    src,
                ));
                join_container(container, name)
            } else {
                container.unwrap_or_default().to_string()
            }
        }
        None => container.unwrap_or_default().to_string(),
    };
    if let Some(body) = find_child_by_kind(node, "class_body") {
        let next_container = (!nested.is_empty()).then_some(nested.as_str());
        extract_children(body, src, next_container, exported, symbols, imports);
    }
}

fn extract_function(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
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
    let exported = container_exported && is_kotlin_exported(node, src);
    symbols.push(make_parsed_symbol(
        kind,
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
    symbols: &mut Vec<ParsedSymbol>,
) {
    let is_const = has_kotlin_modifier(node, src, "const");
    let Some(var_decl) = find_child_by_kind(node, "variable_declaration") else {
        return;
    };
    let Some(name_node) = find_child_by_kind(var_decl, "identifier") else {
        return;
    };
    let name = node_text(name_node, src).trim();
    if !(is_const || container.is_none() && is_upper_const_ident(name)) {
        return;
    }
    let exported = container_exported && is_kotlin_exported(node, src);
    symbols.push(make_parsed_symbol(
        "const",
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_type_alias(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node
        .child_by_field_name("type")
        .or_else(|| find_child_by_kind(node, "identifier"))
    else {
        return;
    };
    let exported = container_exported && is_kotlin_exported(node, src);
    symbols.push(make_parsed_symbol(
        "type",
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
    fn extracts_kotlin_classes_interfaces_objects_functions_and_imports() {
        let src = r#"package com.acme

import com.acme.TokenStore

typealias TokenId = String
const val MAX_RETRIES = 3

/** Authenticates API requests. */
class AuthService(private val secret: String) {
    fun verifyToken(token: String): Boolean {
        return token.isNotEmpty()
    }

    private fun audit() {}

    companion object {
        const val DEFAULT_TTL = 60
        fun create(secret: String): AuthService = AuthService(secret)
    }
}

interface Verifier {
    fun check(raw: String): Boolean
}

object TokenRegistry {
    internal fun reset() {}
}
"#;
        let info = analyze_file(Language::Kotlin, Path::new("AuthService.kt"), src).unwrap();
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
                ("class", "AuthService", true, None),
                ("method", "verifyToken", true, Some("AuthService")),
                ("method", "audit", false, Some("AuthService")),
                ("const", "DEFAULT_TTL", true, Some("AuthService")),
                ("method", "create", true, Some("AuthService")),
                ("interface", "Verifier", true, None),
                ("method", "check", true, Some("Verifier")),
                ("object", "TokenRegistry", true, None),
                ("method", "reset", false, Some("TokenRegistry")),
            ]
        );
        assert_eq!(
            info.symbols[2].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 11).as_deref(),
            Some("AuthService.verifyToken")
        );
        assert_eq!(info.local_imports, vec!["com.acme.TokenStore"]);
    }
}
