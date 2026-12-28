use tree_sitter::Node;

use crate::error::sanitize_inline;
use crate::protocol::OutlineItem;
use crate::workspace::{line_text_1based, utf8_byte_to_utf16_col};

use super::{ParsedSymbol, format_compact_signature, leading_doc_line, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_block(root, src, None, true, &mut symbols, &mut imports);
    (symbols, imports)
}

fn is_python_exported(name: &str) -> bool {
    !name.starts_with('_') || (name.starts_with("__") && name.ends_with("__") && name.len() > 4)
}

fn is_constant_ident(name: &str) -> bool {
    let trimmed = name.trim_start_matches('_');
    !trimmed.is_empty()
        && trimmed.chars().any(|c| c.is_ascii_uppercase())
        && trimmed
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn extract_block(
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
            "decorated_definition" => {
                if let Some(def) = child.child_by_field_name("definition") {
                    extract_def_node(
                        def,
                        child,
                        src,
                        container,
                        container_exported,
                        symbols,
                        imports,
                    );
                }
            }
            "function_definition" | "class_definition" => {
                extract_def_node(
                    child,
                    child,
                    src,
                    container,
                    container_exported,
                    symbols,
                    imports,
                );
            }
            "type_alias_statement" if container.is_none() => {
                extract_type_alias(child, src, symbols);
            }
            "expression_statement" if container.is_none() => {
                extract_module_const(child, src, symbols);
            }
            "import_statement" if container.is_none() => {
                extract_import_statement(child, src, imports);
            }
            "import_from_statement" if container.is_none() => {
                extract_import_from_statement(child, src, imports);
            }
            _ => {}
        }
    }
}

fn extract_def_node(
    def_node: Node<'_>,
    decl_node: Node<'_>,
    src: &str,
    container: Option<&str>,
    container_exported: bool,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let Some(name_node) = def_node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, src).trim().to_string();
    if name.is_empty() {
        return;
    }
    let exported = container_exported && is_python_exported(&name);
    let body = def_node.child_by_field_name("body");
    let sig_raw = body
        .and_then(|b| src.get(def_node.start_byte()..b.start_byte()))
        .unwrap_or_else(|| node_text(def_node, src));
    let signature = format_compact_signature(sig_raw);
    let doc = body
        .and_then(|b| extract_python_docstring(b, src))
        .or_else(|| leading_doc_line(decl_node, src));

    match def_node.kind() {
        "function_definition" => {
            let kind = if container.is_some() {
                "method"
            } else {
                "function"
            };
            symbols.push(build_python_symbol(
                kind,
                name_node,
                decl_node,
                container.map(str::to_string),
                exported,
                signature,
                doc,
                src,
            ));
        }
        "class_definition" => {
            symbols.push(build_python_symbol(
                "class",
                name_node,
                decl_node,
                container.map(str::to_string),
                exported,
                signature,
                doc,
                src,
            ));
            if let Some(body_node) = body {
                let nested_container = match container {
                    Some(parent) => format!("{parent}.{name}"),
                    None => name,
                };
                extract_block(
                    body_node,
                    src,
                    Some(&nested_container),
                    exported,
                    symbols,
                    imports,
                );
            }
        }
        _ => {}
    }
}

fn extract_type_alias(node: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    let Some(left) = node
        .child_by_field_name("left")
        .or_else(|| node.named_child(0))
    else {
        return;
    };
    let Some(name_node) = find_first_identifier(left) else {
        return;
    };
    let name = node_text(name_node, src).trim();
    if name.is_empty() {
        return;
    }
    symbols.push(build_python_symbol(
        "type",
        name_node,
        node,
        None,
        is_python_exported(name),
        format_compact_signature(node_text(node, src)),
        leading_doc_line(node, src),
        src,
    ));
}

fn find_first_identifier(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() == "identifier" {
        return Some(node);
    }
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if let Some(id) = find_first_identifier(ch) {
            return Some(id);
        }
    }
    None
}

fn extract_module_const(expr_stmt: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    let Some(assign) = expr_stmt.named_child(0) else {
        return;
    };
    if assign.kind() != "assignment" {
        return;
    }
    let Some(left) = assign.child_by_field_name("left") else {
        return;
    };
    if left.kind() != "identifier" {
        return;
    }
    let name = node_text(left, src).trim();
    if !is_constant_ident(name) {
        return;
    }
    symbols.push(build_python_symbol(
        "const",
        left,
        assign,
        None,
        is_python_exported(name),
        format_compact_signature(node_text(assign, src)),
        leading_doc_line(expr_stmt, src),
        src,
    ));
}

fn extract_import_statement(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        match child.kind() {
            "dotted_name" => {
                let txt = node_text(child, src).trim();
                if !txt.is_empty() {
                    imports.push(txt.to_string());
                }
            }
            "aliased_import" => {
                if let Some(name) = child.child_by_field_name("name") {
                    let txt = node_text(name, src).trim();
                    if !txt.is_empty() {
                        imports.push(txt.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_import_from_statement(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let mut module_name = String::new();
    if let Some(mod_node) = node.child_by_field_name("module_name") {
        let raw = node_text(mod_node, src).trim();
        if !raw.is_empty() {
            module_name = raw.to_string();
            if raw.chars().any(|c| c != '.') {
                imports.push(raw.to_string());
            }
        }
    }
    // For bare relative imports like `from . import auth, helpers`, capture imported module names too.
    if !module_name.is_empty() && module_name.chars().all(|c| c == '.') {
        let mut cursor = node.walk();
        for child in node.children_by_field_name("name", &mut cursor) {
            let target = if child.kind() == "aliased_import" {
                child.child_by_field_name("name").unwrap_or(child)
            } else {
                child
            };
            let txt = node_text(target, src).trim();
            if !txt.is_empty() {
                imports.push(format!("{module_name}{txt}"));
            }
        }
    }
}

fn extract_python_docstring(body: Node<'_>, src: &str) -> Option<String> {
    let first = body.named_child(0)?;
    if first.kind() != "expression_statement" {
        return None;
    }
    let expr = first.named_child(0)?;
    if expr.kind() != "string" {
        return None;
    }
    let raw = node_text(expr, src).trim();
    let without_prefix = raw.trim_start_matches(['r', 'R', 'u', 'U', 'f', 'F', 'b', 'B']);
    let inner = without_prefix
        .strip_prefix("\"\"\"")
        .and_then(|s| s.strip_suffix("\"\"\""))
        .or_else(|| {
            without_prefix
                .strip_prefix("'''")
                .and_then(|s| s.strip_suffix("'''"))
        })
        .or_else(|| {
            without_prefix
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
        })
        .or_else(|| {
            without_prefix
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
        })?;
    for line in inner.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return Some(sanitize_inline(trimmed));
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn build_python_symbol(
    kind: &str,
    name_node: Node<'_>,
    decl_node: Node<'_>,
    container: Option<String>,
    exported: bool,
    signature: String,
    doc: Option<String>,
    src: &str,
) -> ParsedSymbol {
    let name = node_text(name_node, src).trim().to_string();
    let start_pos = name_node.start_position();
    let line1 = (start_pos.row + 1) as u32;
    let line_text = line_text_1based(src, line1).unwrap_or("");
    let col_utf16 = utf8_byte_to_utf16_col(line_text, start_pos.column);
    ParsedSymbol {
        item: OutlineItem {
            kind: kind.to_string(),
            name,
            container,
            exported,
            signature,
            start_line: (decl_node.start_position().row + 1) as u32,
            end_line: (decl_node.end_position().row + 1) as u32,
            doc,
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
    fn extracts_python_classes_methods_decorators_docstrings_and_imports() {
        let src = r#"import os
from . import auth
from app.models import User as AppUser

MAX_RETRIES: int = 3
_INTERNAL_FLAG = True
type UserId = int

class AuthService:
    """Authenticates incoming requests."""

    def __init__(self, secret: str) -> None:
        self.secret = secret

    @staticmethod
    async def verify_token(token: str) -> bool:
        """Validate a bearer token."""
        return bool(token)

    def _sign(self, payload: str) -> str:
        return payload

# Fallback helper comment.
def _helper(x: int) -> int:
    return x + 1
"#;
        let info = analyze_file(Language::Python, Path::new("service.py"), src).unwrap();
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
                ("const", "MAX_RETRIES", true, None),
                ("const", "_INTERNAL_FLAG", false, None),
                ("type", "UserId", true, None),
                ("class", "AuthService", true, None),
                ("method", "__init__", true, Some("AuthService")),
                ("method", "verify_token", true, Some("AuthService")),
                ("method", "_sign", false, Some("AuthService")),
                ("function", "_helper", false, None),
            ]
        );
        let auth_cls = info
            .symbols
            .iter()
            .find(|s| s.item.name == "AuthService")
            .unwrap();
        assert_eq!(
            auth_cls.item.doc.as_deref(),
            Some("Authenticates incoming requests.")
        );
        assert_eq!(auth_cls.item.signature, "class AuthService:");

        let verify = info
            .symbols
            .iter()
            .find(|s| s.item.name == "verify_token")
            .unwrap();
        assert_eq!(
            verify.item.signature,
            "async def verify_token(token: str) -> bool:"
        );
        assert_eq!(verify.item.doc.as_deref(), Some("Validate a bearer token."));
        assert_eq!(
            enclosing_symbol_at_line(&info, 18).as_deref(),
            Some("AuthService.verify_token")
        );
        assert_eq!(info.local_imports, vec!["os", ".auth", "app.models"]);
    }
}
