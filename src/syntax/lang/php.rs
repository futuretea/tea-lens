use tree_sitter::Node;

use super::{find_child_by_kind, join_container};
use crate::syntax::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, &mut symbols, &mut imports);
    (symbols, imports)
}

fn is_php_member_exported(node: Node<'_>, src: &str) -> bool {
    let Some(vis) = find_child_by_kind(node, "visibility_modifier") else {
        return true;
    };
    !node_text(vis, src).trim().eq_ignore_ascii_case("private")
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
            "namespace_definition" => {
                if let Some(body) = child.child_by_field_name("body") {
                    extract_children(body, src, container, container_exported, symbols, imports);
                }
            }
            "namespace_use_declaration" => extract_use_decl(child, src, imports),
            "expression_statement" => extract_include_stmt(child, src, imports),
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
                extract_type_decl(child, src, container, container_exported, symbols, imports);
            }
            "function_definition" | "method_declaration" => {
                extract_function(child, src, container, container_exported, symbols);
            }
            "const_declaration" => {
                extract_const(child, src, container, container_exported, symbols);
            }
            _ => {}
        }
    }
}

fn extract_use_decl(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let prefix = find_child_by_kind(node, "namespace_name")
        .map(|n| node_text(n, src).trim().trim_matches('\\').to_string())
        .unwrap_or_default();
    let target_parent = node.child_by_field_name("body").unwrap_or(node);
    let mut cursor = target_parent.walk();
    for clause in target_parent.named_children(&mut cursor) {
        if clause.kind() != "namespace_use_clause" {
            continue;
        }
        let Some(name_node) = find_child_by_kind(clause, "qualified_name")
            .or_else(|| find_child_by_kind(clause, "name"))
        else {
            continue;
        };
        let part = node_text(name_node, src).trim().trim_start_matches('\\');
        let fqn = if prefix.is_empty() {
            part.to_string()
        } else {
            format!("{prefix}\\{part}")
        };
        if !fqn.is_empty() {
            imports.push(fqn);
        }
    }
}

fn extract_include_stmt(expr_stmt: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let Some(expr) = expr_stmt.named_child(0) else {
        return;
    };
    if !matches!(
        expr.kind(),
        "require_expression"
            | "require_once_expression"
            | "include_expression"
            | "include_once_expression"
    ) {
        return;
    }
    if let Some(arg) = expr.named_child(0) {
        let raw = node_text(arg, src)
            .trim()
            .trim_matches(['\'', '"', '(', ')']);
        if !raw.is_empty() {
            imports.push(raw.to_string());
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
    let name = node_text(name_node, src).trim().to_string();
    if name.is_empty() {
        return;
    }
    let kind = match node.kind() {
        "interface_declaration" => "interface",
        "trait_declaration" => "trait",
        "enum_declaration" => "enum",
        _ => "class",
    };
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        container_exported,
        src,
    ));
    if let Some(body) = node.child_by_field_name("body") {
        let nested = join_container(container, &name);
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
    let exported = container_exported && is_php_member_exported(node, src);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_const(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let exported = container_exported && is_php_member_exported(node, src);
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if ch.kind() == "const_element"
            && let Some(name_node) = find_child_by_kind(ch, "name")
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
    fn extracts_php_classes_interfaces_traits_methods_and_imports() {
        let src = r#"<?php
namespace App\Auth;

use App\Storage\TokenStore;
require_once './helpers.php';

/** Authenticates API requests. */
class AuthService {
    public const MAX_RETRIES = 3;

    public function verifyToken(string $token): bool {
        return $token !== '';
    }

    private function audit(): void {}
}

interface Verifier {
    public function check(string $raw): bool;
}

function create_service(): AuthService {
    return new AuthService();
}
"#;
        let info = analyze_file(Language::Php, Path::new("AuthService.php"), src).unwrap();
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
                ("method", "verifyToken", true, Some("AuthService")),
                ("method", "audit", false, Some("AuthService")),
                ("interface", "Verifier", true, None),
                ("method", "check", true, Some("Verifier")),
                ("function", "create_service", true, None),
            ]
        );
        assert_eq!(
            info.symbols[0].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 12).as_deref(),
            Some("AuthService.verifyToken")
        );
        assert_eq!(
            info.local_imports,
            vec!["App\\Storage\\TokenStore", "./helpers.php"]
        );
    }
}
