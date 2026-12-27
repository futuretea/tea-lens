use tree_sitter::Node;

use super::{ParsedSymbol, make_parsed_symbol, node_text};

fn is_go_exported(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_uppercase())
}

fn receiver_type_name(method: Node<'_>, src: &str) -> Option<String> {
    let recv = method.child_by_field_name("receiver")?;
    let mut cursor = recv.walk();
    for param in recv.named_children(&mut cursor) {
        if let Some(ty) = param.child_by_field_name("type") {
            let text = node_text(ty, src).trim().trim_start_matches('*');
            let base = text.split('[').next().unwrap_or(text).trim();
            if !base.is_empty() {
                return Some(base.to_string());
            }
        }
    }
    None
}

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut cursor = root.walk();

    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "function_declaration" => extract_go_func(child, src, &mut symbols),
            "method_declaration" => extract_go_method(child, src, &mut symbols),
            "type_declaration" => extract_go_types(child, src, &mut symbols),
            "const_declaration" | "var_declaration" => extract_go_values(child, src, &mut symbols),
            "import_declaration" => collect_go_imports(child, src, &mut imports),
            _ => {}
        }
    }
    (symbols, imports)
}

fn extract_go_func(node: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    if let Some(name_node) = node.child_by_field_name("name") {
        let exported = is_go_exported(node_text(name_node, src));
        symbols.push(make_parsed_symbol(
            "function", name_node, node, None, exported, src,
        ));
    }
}

fn extract_go_method(node: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    if let Some(name_node) = node.child_by_field_name("name") {
        let container = receiver_type_name(node, src);
        let exported = is_go_exported(node_text(name_node, src));
        symbols.push(make_parsed_symbol(
            "method", name_node, node, container, exported, src,
        ));
    }
}

fn extract_go_types(node: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    let mut tc = node.walk();
    for spec in node.named_children(&mut tc) {
        if !matches!(spec.kind(), "type_spec" | "type_alias") {
            continue;
        }
        let Some(name_node) = spec.child_by_field_name("name") else {
            continue;
        };
        let ty_node = spec.child_by_field_name("type");
        let kind = match ty_node.map(|t| t.kind()) {
            Some("struct_type") => "struct",
            Some("interface_type") => "interface",
            _ => "type",
        };
        let iface_name = node_text(name_node, src).trim().to_string();
        let exported = is_go_exported(&iface_name);
        symbols.push(make_parsed_symbol(
            kind, name_node, spec, None, exported, src,
        ));
        if let Some(iface) = ty_node.filter(|t| t.kind() == "interface_type") {
            extract_go_interface_methods(iface, &iface_name, src, symbols);
        }
    }
}

fn extract_go_values(node: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    let kind = if node.kind() == "const_declaration" {
        "const"
    } else {
        "var"
    };
    let mut vc = node.walk();
    for spec in node.named_children(&mut vc) {
        if let Some(name_node) = spec.child_by_field_name("name") {
            let exported = is_go_exported(node_text(name_node, src));
            symbols.push(make_parsed_symbol(
                kind, name_node, spec, None, exported, src,
            ));
        }
    }
}

fn extract_go_interface_methods(
    iface: Node<'_>,
    iface_name: &str,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let mut cursor = iface.walk();
    for elem in iface.named_children(&mut cursor) {
        if matches!(elem.kind(), "method_elem" | "method_spec")
            && let Some(name_node) = elem.child_by_field_name("name")
        {
            let exported = is_go_exported(node_text(name_node, src));
            symbols.push(make_parsed_symbol(
                "method",
                name_node,
                elem,
                Some(iface_name.to_string()),
                exported,
                src,
            ));
        }
    }
}

fn collect_go_imports(node: Node<'_>, src: &str, out: &mut Vec<String>) {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "import_spec"
            && let Some(path_node) = cur.child_by_field_name("path")
        {
            let trimmed = node_text(path_node, src)
                .trim()
                .trim_matches('"')
                .trim_matches('`');
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            continue;
        }
        let mut c = cur.walk();
        for ch in cur.named_children(&mut c) {
            stack.push(ch);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};
    use std::path::Path;

    #[test]
    fn extracts_go_outline_and_methods() {
        let src = r#"package demo

import "fmt"

// Server handles traffic.
type Server struct {
    port int
}

// Start runs the server.
func (s *Server) Start() error {
    fmt.Println(s.port)
    return nil
}

func helper() {}
"#;
        let info = analyze_file(Language::Go, Path::new("server.go"), src).unwrap();
        let names: Vec<_> = info
            .symbols
            .iter()
            .map(|s| (&s.item.kind[..], &s.item.name[..], s.item.exported))
            .collect();
        assert_eq!(
            names,
            vec![
                ("struct", "Server", true),
                ("method", "Start", true),
                ("function", "helper", false)
            ]
        );
        assert_eq!(info.symbols[1].item.container.as_deref(), Some("Server"));
        assert_eq!(
            enclosing_symbol_at_line(&info, 12).as_deref(),
            Some("Server.Start")
        );
        assert_eq!(info.local_imports, vec!["fmt"]);
    }
}
