use tree_sitter::Node;

use super::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, false, &mut symbols, &mut imports);
    (symbols, imports)
}

fn modifiers_text<'a>(node: Node<'_>, src: &'a str) -> Option<&'a str> {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "modifiers" {
            return Some(node_text(ch, src));
        }
    }
    None
}

fn is_java_exported(node: Node<'_>, src: &str, in_interface: bool) -> bool {
    let Some(mods) = modifiers_text(node, src) else {
        return in_interface;
    };
    let tokens: Vec<&str> = mods.split_whitespace().collect();
    if in_interface {
        return !tokens.contains(&"private");
    }
    tokens.contains(&"public") || tokens.contains(&"protected")
}

fn is_static_final(node: Node<'_>, src: &str) -> bool {
    let Some(mods) = modifiers_text(node, src) else {
        return false;
    };
    let tokens: Vec<&str> = mods.split_whitespace().collect();
    tokens.contains(&"static") && tokens.contains(&"final")
}

fn extract_children(
    parent: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_interface: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "import_declaration" if container.is_none() => {
                extract_import(child, src, imports);
            }
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => {
                extract_type_decl(
                    child,
                    src,
                    container,
                    container_exported,
                    in_interface,
                    symbols,
                    imports,
                );
            }
            "method_declaration" => {
                extract_method(
                    "method",
                    child,
                    src,
                    container,
                    container_exported,
                    in_interface,
                    symbols,
                );
            }
            "constructor_declaration" | "compact_constructor_declaration" => {
                extract_method(
                    "constructor",
                    child,
                    src,
                    container,
                    container_exported,
                    in_interface,
                    symbols,
                );
            }
            "field_declaration" | "constant_declaration" => {
                extract_const_field(
                    child,
                    src,
                    container,
                    container_exported,
                    in_interface,
                    symbols,
                );
            }
            "enum_body_declarations" => {
                extract_children(
                    child,
                    src,
                    container,
                    container_exported,
                    false,
                    symbols,
                    imports,
                );
            }
            _ => {}
        }
    }
}

fn extract_import(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let raw = node_text(node, src).trim().trim_end_matches(';').trim();
    let stripped = raw
        .strip_prefix("import")
        .unwrap_or(raw)
        .trim()
        .strip_prefix("static")
        .map(str::trim)
        .unwrap_or_else(|| raw.strip_prefix("import").unwrap_or(raw).trim());
    if !stripped.is_empty() {
        imports.push(stripped.to_string());
    }
}

fn extract_type_decl(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_interface: bool,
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
    let kind = match node.kind() {
        "interface_declaration" => "interface",
        "enum_declaration" => "enum",
        "record_declaration" => "record",
        "annotation_type_declaration" => "annotation",
        _ => "class",
    };
    let exported = container_exported && is_java_exported(node, src, in_interface);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
    if let Some(body) = node.child_by_field_name("body") {
        let nested = match container {
            Some(parent) => format!("{parent}.{name}"),
            None => name,
        };
        let child_in_interface = matches!(
            node.kind(),
            "interface_declaration" | "annotation_type_declaration"
        );
        extract_children(
            body,
            src,
            Some(&nested),
            exported,
            child_in_interface,
            symbols,
            imports,
        );
    }
}

fn extract_method(
    kind: &str,
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_interface: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let exported = container_exported && is_java_exported(node, src, in_interface);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_const_field(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    in_interface: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    if !in_interface && !is_static_final(node, src) {
        return;
    }
    let exported = container_exported && is_java_exported(node, src, in_interface);
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if ch.kind() == "variable_declarator"
            && let Some(name_node) = ch.child_by_field_name("name")
        {
            symbols.push(make_parsed_symbol(
                "const",
                name_node,
                node,
                container.map(str::to_string),
                exported,
                src,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};

    #[test]
    fn extracts_java_classes_interfaces_records_methods_and_imports() {
        let src = r#"package com.acme;

import com.acme.TokenStore;

/** Authenticates API requests. */
public class AuthService {
    public static final int MAX_RETRIES = 3;
    private String secret;

    public AuthService(String secret) {
        this.secret = secret;
    }

    public boolean verifyToken(String token) {
        return token != null && !token.isEmpty();
    }

    private void audit() {}

    public interface Verifier {
        boolean check(String raw);
    }
}
"#;
        let info = analyze_file(Language::Java, Path::new("AuthService.java"), src).unwrap();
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
                ("class", "AuthService", true, None),
                ("const", "MAX_RETRIES", true, Some("AuthService")),
                ("constructor", "AuthService", true, Some("AuthService")),
                ("method", "verifyToken", true, Some("AuthService")),
                ("method", "audit", false, Some("AuthService")),
                ("interface", "Verifier", true, Some("AuthService")),
                ("method", "check", true, Some("AuthService.Verifier")),
            ]
        );
        assert_eq!(
            info.symbols[0].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 15).as_deref(),
            Some("AuthService.verifyToken")
        );
        assert_eq!(info.local_imports, vec!["com.acme.TokenStore"]);
    }
}
