use tree_sitter::Node;

use super::{ParsedSymbol, make_parsed_symbol, node_text};

fn is_rust_public(node: Node<'_>, src: &str) -> bool {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "visibility_modifier" {
            let txt = node_text(ch, src).trim();
            return txt == "pub" || txt.starts_with("pub(");
        }
    }
    false
}

fn impl_target_name(node: Node<'_>, src: &str) -> Option<String> {
    let ty = node.child_by_field_name("type")?;
    let raw = node_text(ty, src).trim();
    let base = raw.split('<').next().unwrap_or(raw).trim();
    if base.is_empty() {
        None
    } else {
        Some(base.to_string())
    }
}

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    extract_items(root, src, None, &mut symbols, &mut imports);
    (symbols, imports)
}

fn extract_items(
    parent: Node<'_>,
    src: &str,
    container: Option<&str>,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let mut cursor = parent.walk();
    for child in parent.named_children(&mut cursor) {
        match child.kind() {
            "function_item" | "function_signature_item" => {
                extract_rust_fn(child, src, container, symbols);
            }
            "trait_item" => extract_rust_trait(child, src, container, symbols, imports),
            "struct_item" | "enum_item" | "type_item" | "const_item" | "static_item" => {
                extract_rust_named(child, src, container, symbols);
            }
            "impl_item" => {
                let target = impl_target_name(child, src);
                if let Some(body) = child.child_by_field_name("body") {
                    extract_items(body, src, target.as_deref(), symbols, imports);
                }
            }
            "mod_item" => extract_rust_mod(child, src, container, symbols, imports),
            "use_declaration" => {
                let raw = node_text(child, src).trim();
                if raw.contains("crate::") || raw.contains("super::") {
                    imports.push(raw.to_string());
                }
            }
            _ => {}
        }
    }
}

fn extract_rust_fn(
    child: Node<'_>,
    src: &str,
    container: Option<&str>,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = child.child_by_field_name("name") else {
        return;
    };
    let kind = if container.is_some() {
        "method"
    } else {
        "function"
    };
    let exported = (container.is_some() && child.kind() == "function_signature_item")
        || is_rust_public(child, src);
    symbols.push(make_parsed_symbol(
        kind,
        name_node,
        child,
        container.map(str::to_string),
        exported,
        src,
    ));
}

fn extract_rust_trait(
    child: Node<'_>,
    src: &str,
    container: Option<&str>,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let Some(name_node) = child.child_by_field_name("name") else {
        return;
    };
    let trait_name = node_text(name_node, src).trim().to_string();
    symbols.push(make_parsed_symbol(
        "trait",
        name_node,
        child,
        container.map(str::to_string),
        is_rust_public(child, src),
        src,
    ));
    if let Some(body) = child.child_by_field_name("body") {
        extract_items(body, src, Some(trait_name.as_str()), symbols, imports);
    }
}

fn extract_rust_named(
    child: Node<'_>,
    src: &str,
    container: Option<&str>,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let kind = match child.kind() {
        "struct_item" => "struct",
        "enum_item" => "enum",
        "type_item" => "type",
        "const_item" => "const",
        _ => "static",
    };
    if let Some(name_node) = child.child_by_field_name("name") {
        symbols.push(make_parsed_symbol(
            kind,
            name_node,
            child,
            container.map(str::to_string),
            is_rust_public(child, src),
            src,
        ));
    }
}

fn extract_rust_mod(
    child: Node<'_>,
    src: &str,
    container: Option<&str>,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let Some(name_node) = child.child_by_field_name("name") else {
        return;
    };
    let mod_name = node_text(name_node, src).trim().to_string();
    if let Some(body) = child.child_by_field_name("body") {
        symbols.push(make_parsed_symbol(
            "mod",
            name_node,
            child,
            container.map(str::to_string),
            is_rust_public(child, src),
            src,
        ));
        extract_items(body, src, Some(mod_name.as_str()), symbols, imports);
    } else {
        imports.push(format!("mod::{mod_name}"));
    }
}

#[cfg(test)]
mod tests {
    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};
    use std::path::Path;

    #[test]
    fn extracts_rust_structs_traits_and_impl_methods() {
        let src = r#"mod helper;

/// Core engine.
pub struct Lens {
    pub count: usize,
}

impl Lens {
    pub fn inspect(&self) -> usize {
        self.count
    }

    fn internal(&self) {}
}
"#;
        let info = analyze_file(Language::Rust, Path::new("lib.rs"), src).unwrap();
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
                ("struct", "Lens", true, None),
                ("method", "inspect", true, Some("Lens")),
                ("method", "internal", false, Some("Lens")),
            ]
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 10).as_deref(),
            Some("Lens.inspect")
        );
        assert_eq!(info.local_imports, vec!["mod::helper"]);
    }
}
