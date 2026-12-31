use tree_sitter::Node;

use super::{find_child_by_kind, join_container};
use crate::syntax::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, false, &mut symbols, &mut imports);
    (symbols, imports)
}

fn has_cs_modifier(node: Node<'_>, src: &str, keyword: &str) -> bool {
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if ch.kind() == "modifier" && node_text(ch, src).trim() == keyword {
            return true;
        }
    }
    false
}

fn is_cs_exported(node: Node<'_>, src: &str, in_interface: bool) -> bool {
    if in_interface {
        return !has_cs_modifier(node, src, "private");
    }
    has_cs_modifier(node, src, "public") || has_cs_modifier(node, src, "protected")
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
            "using_directive" => extract_using(child, src, imports),
            "namespace_declaration" => {
                if let Some(body) = child.child_by_field_name("body") {
                    extract_children(
                        body,
                        src,
                        container,
                        container_exported,
                        false,
                        symbols,
                        imports,
                    );
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "struct_declaration"
            | "record_declaration"
            | "enum_declaration" => {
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
            "delegate_declaration"
            | "method_declaration"
            | "constructor_declaration"
            | "property_declaration" => {
                let kind = match child.kind() {
                    "delegate_declaration" => "delegate",
                    "constructor_declaration" => "constructor",
                    "property_declaration" => "property",
                    _ => "method",
                };
                extract_named_decl(
                    kind,
                    child,
                    src,
                    container,
                    container_exported,
                    in_interface,
                    symbols,
                );
            }
            "field_declaration" => {
                extract_const_field(
                    child,
                    src,
                    container,
                    container_exported,
                    in_interface,
                    symbols,
                );
            }
            _ => {}
        }
    }
}

fn extract_using(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if matches!(ch.kind(), "qualified_name" | "identifier" | "generic_name") {
            let target = node_text(ch, src)
                .trim()
                .strip_prefix("global::")
                .unwrap_or_else(|| node_text(ch, src).trim());
            if !target.is_empty() {
                imports.push(target.to_string());
                return;
            }
        }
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
        "struct_declaration" => "struct",
        "record_declaration" => "record",
        "enum_declaration" => "enum",
        _ => "class",
    };
    let exported = container_exported && is_cs_exported(node, src, in_interface);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
    if let Some(body) = node.child_by_field_name("body") {
        let nested = join_container(container, &name);
        let child_in_iface = node.kind() == "interface_declaration";
        extract_children(
            body,
            src,
            Some(&nested),
            exported,
            child_in_iface,
            symbols,
            imports,
        );
    }
}

fn extract_named_decl(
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
    let exported = container_exported && is_cs_exported(node, src, in_interface);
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
    let is_const = has_cs_modifier(node, src, "const")
        || (has_cs_modifier(node, src, "static") && has_cs_modifier(node, src, "readonly"));
    if !is_const {
        return;
    }
    let Some(var_decl) = find_child_by_kind(node, "variable_declaration") else {
        return;
    };
    let exported = container_exported && is_cs_exported(node, src, in_interface);
    let mut cursor = var_decl.walk();
    for ch in var_decl.named_children(&mut cursor) {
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
    fn extracts_csharp_classes_interfaces_records_methods_and_usings() {
        let src = r#"using System;
using Acme.Storage;

namespace Acme.Auth;

/// Authenticates API requests.
public class AuthService {
    public const int MaxRetries = 3;
    private readonly string _secret;

    public AuthService(string secret) {
        _secret = secret;
    }

    public bool VerifyToken(string token) {
        return !string.IsNullOrEmpty(token);
    }

    private void Audit() {}
}

public interface IVerifier {
    bool Check(string raw);
}

public record TokenInfo(string Id);
"#;
        let info = analyze_file(Language::CSharp, Path::new("AuthService.cs"), src).unwrap();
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
                ("const", "MaxRetries", true, Some("AuthService")),
                ("constructor", "AuthService", true, Some("AuthService")),
                ("method", "VerifyToken", true, Some("AuthService")),
                ("method", "Audit", false, Some("AuthService")),
                ("interface", "IVerifier", true, None),
                ("method", "Check", true, Some("IVerifier")),
                ("record", "TokenInfo", true, None),
            ]
        );
        assert_eq!(
            info.symbols[0].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 16).as_deref(),
            Some("AuthService.VerifyToken")
        );
        assert_eq!(info.local_imports, vec!["System", "Acme.Storage"]);
    }
}
