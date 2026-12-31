use tree_sitter::Node;

use super::{find_child_by_kind, is_upper_const_ident, join_container};
use crate::syntax::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_children(root, src, None, true, &mut symbols, &mut imports);
    (symbols, imports)
}

fn is_scala_exported(node: Node<'_>, src: &str) -> bool {
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if ch.kind() == "access_modifier" && node_text(ch, src).trim().starts_with("private") {
            return false;
        }
        if ch.kind() == "modifiers" {
            let mut mc = ch.walk();
            for m in ch.named_children(&mut mc) {
                if m.kind() == "access_modifier" && node_text(m, src).trim().starts_with("private")
                {
                    return false;
                }
            }
        }
    }
    true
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
            "import_declaration" if container.is_none() => extract_import(child, src, imports),
            "package_clause" => {
                if let Some(body) = child.child_by_field_name("body") {
                    extract_children(body, src, container, container_exported, symbols, imports);
                }
            }
            "class_definition" | "trait_definition" | "object_definition" | "enum_definition"
            | "package_object" => {
                extract_type_decl(child, src, container, container_exported, symbols, imports);
            }
            "function_definition" | "function_declaration" => {
                extract_function(child, src, container, container_exported, symbols);
            }
            "type_definition" => {
                extract_named("type", child, src, container, container_exported, symbols);
            }
            "val_definition" | "val_declaration" => {
                extract_val(child, src, container, container_exported, symbols);
            }
            "given_definition" => {
                extract_named("given", child, src, container, container_exported, symbols);
            }
            "extension_definition" => {
                if let Some(body) = child.child_by_field_name("body") {
                    extract_children(body, src, container, container_exported, symbols, imports);
                }
            }
            _ => {}
        }
    }
}

fn extract_import(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let raw = node_text(node, src).trim();
    let rest = raw.strip_prefix("import").unwrap_or(raw).trim();
    if !rest.is_empty() {
        imports.push(rest.to_string());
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
        "trait_definition" => "trait",
        "object_definition" | "package_object" => "object",
        "enum_definition" => "enum",
        _ => "class",
    };
    let exported = container_exported && is_scala_exported(node, src);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
    if let Some(body) = node
        .child_by_field_name("body")
        .or_else(|| find_child_by_kind(node, "template_body"))
        .or_else(|| find_child_by_kind(node, "enum_body"))
    {
        let nested = join_container(container, &name);
        extract_children(body, src, Some(&nested), exported, symbols, imports);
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
    let exported = container_exported && is_scala_exported(node, src);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_named(
    kind: &str,
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let exported = container_exported && is_scala_exported(node, src);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        node,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_val(
    node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(pat) = node
        .child_by_field_name("pattern")
        .or_else(|| node.child_by_field_name("name"))
    else {
        return;
    };
    if pat.kind() != "identifier" {
        return;
    }
    let name = node_text(pat, src).trim();
    if !is_upper_const_ident(name) {
        return;
    }
    let exported = container_exported && is_scala_exported(node, src);
    symbols.push(make_parsed_symbol(
        "const",
        pat,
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
    fn extracts_scala_classes_traits_objects_defs_and_imports() {
        let src = r#"package com.acme

import com.acme.TokenStore

/** Authenticates API requests. */
class AuthService(secret: String) {
  def verifyToken(token: String): Boolean = {
    token.nonEmpty
  }

  private def audit(): Unit = ()
}

trait Verifier {
  type Result = Boolean
  def check(raw: String): Result
}

object AuthService {
  val MAX_RETRIES = 3
  def apply(secret: String): AuthService = new AuthService(secret)
}
"#;
        let info = analyze_file(Language::Scala, Path::new("AuthService.scala"), src).unwrap();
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
                ("method", "verifyToken", true, Some("AuthService")),
                ("method", "audit", false, Some("AuthService")),
                ("trait", "Verifier", true, None),
                ("type", "Result", true, Some("Verifier")),
                ("method", "check", true, Some("Verifier")),
                ("object", "AuthService", true, None),
                ("const", "MAX_RETRIES", true, Some("AuthService")),
                ("method", "apply", true, Some("AuthService")),
            ]
        );
        assert_eq!(
            info.symbols[0].item.doc.as_deref(),
            Some("Authenticates API requests.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 8).as_deref(),
            Some("AuthService.verifyToken")
        );
        assert_eq!(info.local_imports, vec!["com.acme.TokenStore"]);
    }
}
