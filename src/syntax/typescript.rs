use tree_sitter::Node;

use super::{ParsedSymbol, make_parsed_symbol, node_text};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut cursor = root.walk();

    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "export_statement" => {
                extract_export_statement(child, src, &mut symbols, &mut imports);
            }
            "import_statement" => {
                extract_import_source(child, src, &mut imports);
            }
            _ => {
                extract_declaration(child, src, false, &mut symbols);
            }
        }
    }
    (symbols, imports)
}

fn extract_import_source(node: Node<'_>, src: &str, imports: &mut Vec<String>) {
    if let Some(source) = node.child_by_field_name("source") {
        let raw = node_text(source, src)
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        if raw.starts_with('.') {
            imports.push(raw.to_string());
        }
    }
}

fn extract_export_statement(
    node: Node<'_>,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    extract_import_source(node, src, imports);
    if let Some(decl) = node.child_by_field_name("declaration") {
        extract_declaration(decl, src, true, symbols);
        return;
    }
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        extract_declaration(ch, src, true, symbols);
    }
}

fn extract_declaration(node: Node<'_>, src: &str, exported: bool, symbols: &mut Vec<ParsedSymbol>) {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => {
            push_named_decl("function", node, exported, src, symbols);
        }
        "class_declaration" | "abstract_class_declaration" => {
            extract_container_decl("class", node, exported, src, symbols);
        }
        "interface_declaration" => {
            extract_container_decl("interface", node, exported, src, symbols);
        }
        "type_alias_declaration" => push_named_decl("type", node, exported, src, symbols),
        "enum_declaration" => push_named_decl("enum", node, exported, src, symbols),
        "lexical_declaration" | "variable_declaration" => {
            extract_var_decls(node, exported, src, symbols);
        }
        _ => {}
    }
}

fn push_named_decl(
    kind: &str,
    node: Node<'_>,
    exported: bool,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
) {
    if let Some(name_node) = node.child_by_field_name("name") {
        symbols.push(make_parsed_symbol(
            kind, name_node, node, None, exported, src,
        ));
    }
}

fn extract_container_decl(
    kind: &str,
    node: Node<'_>,
    exported: bool,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let Some(name_node) = node.child_by_field_name("name") else {
        return;
    };
    let name = node_text(name_node, src).trim().to_string();
    symbols.push(make_parsed_symbol(
        kind, name_node, node, None, exported, src,
    ));
    if let Some(body) = node.child_by_field_name("body") {
        extract_class_members(body, &name, exported, src, symbols);
    }
}

fn extract_var_decls(node: Node<'_>, exported: bool, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if ch.kind() == "variable_declarator"
            && let Some(name_node) = ch.child_by_field_name("name")
            && name_node.kind() == "identifier"
        {
            let is_fn = ch
                .child_by_field_name("value")
                .is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression"));
            let kind = if is_fn { "function" } else { "const" };
            if exported || is_fn {
                symbols.push(make_parsed_symbol(kind, name_node, ch, None, exported, src));
            }
        }
    }
}

fn extract_class_members(
    body: Node<'_>,
    class_name: &str,
    class_exported: bool,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let mut cursor = body.walk();
    for member in body.named_children(&mut cursor) {
        if matches!(member.kind(), "method_definition" | "method_signature")
            && let Some(name_node) = member.child_by_field_name("name")
        {
            let text = node_text(member, src).trim_start();
            let is_private =
                text.starts_with("private ") || node_text(name_node, src).starts_with('#');
            symbols.push(make_parsed_symbol(
                "method",
                name_node,
                member,
                Some(class_name.to_string()),
                class_exported && !is_private,
                src,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};
    use std::path::Path;

    #[test]
    fn extracts_ts_outline_imports_and_methods() {
        let src = r#"import { foo } from "./foo.js";

export interface Runner {
  run(): Promise<void>;
}

export class Engine {
  private secret() {}
  async execute(x: number): Promise<number> {
    return x + 1;
  }
}

export const makeEngine = () => new Engine();
"#;
        let info = analyze_file(Language::TypeScript, Path::new("engine.ts"), src).unwrap();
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
                ("interface", "Runner", true, None),
                ("method", "run", true, Some("Runner")),
                ("class", "Engine", true, None),
                ("method", "secret", false, Some("Engine")),
                ("method", "execute", true, Some("Engine")),
                ("function", "makeEngine", true, None),
            ]
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 10).as_deref(),
            Some("Engine.execute")
        );
        assert_eq!(info.local_imports, vec!["./foo.js"]);
    }
}
