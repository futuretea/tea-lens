use tree_sitter::Node;

use super::{find_child_by_kind, has_direct_token, is_upper_const_ident};
use crate::protocol::OutlineItem;
use crate::syntax::{ParsedSymbol, format_compact_signature, leading_doc_line, node_text};
use crate::workspace::{line_text_1based, utf8_byte_to_utf16_col};

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        match child.kind() {
            "function_declaration" => extract_fn_decl(child, src, &mut symbols),
            "variable_declaration" => {
                if let Some(assign) = find_child_by_kind(child, "assignment_statement") {
                    extract_assignment(assign, child, true, src, &mut symbols, &mut imports);
                }
            }
            "assignment_statement" => {
                extract_assignment(child, child, false, src, &mut symbols, &mut imports);
            }
            "function_call" => collect_require_import(child, src, &mut imports),
            _ => {}
        }
    }
    (symbols, imports)
}

fn split_lua_name<'a>(node: Node<'a>, src: &str) -> (Option<String>, Node<'a>) {
    match node.kind() {
        "dot_index_expression" => {
            let table = node
                .child_by_field_name("table")
                .map(|t| node_text(t, src).trim().to_string())
                .filter(|s| !s.is_empty());
            let field = node.child_by_field_name("field").unwrap_or(node);
            (table, field)
        }
        "method_index_expression" => {
            let table = node
                .child_by_field_name("table")
                .map(|t| node_text(t, src).trim().to_string())
                .filter(|s| !s.is_empty());
            let method = node.child_by_field_name("method").unwrap_or(node);
            (table, method)
        }
        _ => (None, node),
    }
}

fn extract_fn_decl(node: Node<'_>, src: &str, symbols: &mut Vec<ParsedSymbol>) {
    let Some(name_expr) = node.child_by_field_name("name") else {
        return;
    };
    let is_local = has_direct_token(node, "local");
    let (container, leaf) = split_lua_name(name_expr, src);
    let kind = if container.is_some() {
        "method"
    } else {
        "function"
    };
    symbols.push(make_lua_symbol(kind, leaf, node, container, !is_local, src));
}

fn extract_assignment(
    assign: Node<'_>,
    decl_node: Node<'_>,
    is_local: bool,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
    imports: &mut Vec<String>,
) {
    let Some(var_list) = find_child_by_kind(assign, "variable_list") else {
        return;
    };
    let Some(expr_list) = find_child_by_kind(assign, "expression_list") else {
        return;
    };
    let vars: Vec<Node<'_>> = (0..var_list.named_child_count())
        .filter_map(|i| var_list.named_child(i))
        .filter(|n| n.kind() != "comment")
        .collect();
    let exprs: Vec<Node<'_>> = (0..expr_list.named_child_count())
        .filter_map(|i| expr_list.named_child(i))
        .filter(|n| n.kind() != "comment")
        .collect();

    for expr in &exprs {
        if expr.kind() == "function_call" {
            collect_require_import(*expr, src, imports);
        }
    }

    for (lhs, rhs) in vars.into_iter().zip(exprs) {
        match rhs.kind() {
            "function_definition" => {
                let (container, leaf) = split_lua_name(lhs, src);
                let kind = if container.is_some() {
                    "method"
                } else {
                    "function"
                };
                let exported = !is_local || container.is_some();
                symbols.push(make_lua_symbol(
                    kind, leaf, decl_node, container, exported, src,
                ));
            }
            "table_constructor" => {
                let table_name = node_text(lhs, src).trim().to_string();
                extract_table_fields(rhs, &table_name, src, symbols);
            }
            _ => {
                let (container, leaf) = split_lua_name(lhs, src);
                let name = node_text(leaf, src).trim();
                if is_upper_const_ident(name) {
                    let exported = !is_local || container.is_some();
                    symbols.push(make_lua_symbol(
                        "const", leaf, decl_node, container, exported, src,
                    ));
                }
            }
        }
    }
}

fn extract_table_fields(
    table: Node<'_>,
    table_name: &str,
    src: &str,
    symbols: &mut Vec<ParsedSymbol>,
) {
    let mut cursor = table.walk();
    for ch in table.named_children(&mut cursor) {
        if ch.kind() != "field" {
            continue;
        }
        let Some(val) = ch.child_by_field_name("value") else {
            continue;
        };
        let Some(name_node) = ch.child_by_field_name("name") else {
            continue;
        };
        if val.kind() == "function_definition" {
            symbols.push(make_lua_symbol(
                "method",
                name_node,
                ch,
                Some(table_name.to_string()),
                true,
                src,
            ));
        }
    }
}

fn collect_require_import(call: Node<'_>, src: &str, imports: &mut Vec<String>) {
    let Some(callee) = call.child_by_field_name("name") else {
        return;
    };
    let callee_name = node_text(callee, src).trim();
    let Some(args_node) = call.child_by_field_name("arguments") else {
        return;
    };
    let args: Vec<Node<'_>> = if args_node.kind() == "string" {
        vec![args_node]
    } else {
        (0..args_node.named_child_count())
            .filter_map(|i| args_node.named_child(i))
            .filter(|n| n.kind() != "comment")
            .collect()
    };
    let spec_node = match callee_name {
        "require" => args.first().copied(),
        "pcall"
            if args
                .first()
                .is_some_and(|a| node_text(*a, src).trim() == "require") =>
        {
            args.get(1).copied()
        }
        _ => None,
    };
    if let Some(node) = spec_node
        && node.kind() == "string"
        && let Some(content) = node.child_by_field_name("content")
    {
        let mod_name = node_text(content, src).trim();
        if !mod_name.is_empty() {
            imports.push(mod_name.to_string());
        }
    }
}

fn make_lua_symbol(
    kind: &str,
    name_node: Node<'_>,
    decl_node: Node<'_>,
    container: Option<String>,
    exported: bool,
    src: &str,
) -> ParsedSymbol {
    let name = node_text(name_node, src).trim().to_string();
    let start_pos = name_node.start_position();
    let line1 = (start_pos.row + 1) as u32;
    let line_text = line_text_1based(src, line1).unwrap_or("");
    let col_utf16 = utf8_byte_to_utf16_col(line_text, start_pos.column);
    let head = node_text(decl_node, src).lines().next().unwrap_or("");
    ParsedSymbol {
        item: OutlineItem {
            kind: kind.to_string(),
            name,
            container,
            exported,
            signature: format_compact_signature(head),
            start_line: (decl_node.start_position().row + 1) as u32,
            end_line: (decl_node.end_position().row + 1) as u32,
            doc: leading_doc_line(decl_node, src),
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
    fn extracts_lua_functions_module_methods_constants_and_requires() {
        let src = r#"local store = require("auth.store")
local ok, util = pcall(require, "auth.util")

local M = {}
M.MAX_RETRIES = 3

--- Verify a bearer token.
function M.verify_token(token)
  return token ~= nil and #token > 0
end

function M:refresh(token)
  return self.verify_token(token)
end

local function helper(x)
  return x
end

return M
"#;
        let info = analyze_file(Language::Lua, Path::new("auth.lua"), src).unwrap();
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
                ("const", "MAX_RETRIES", true, Some("M")),
                ("method", "verify_token", true, Some("M")),
                ("method", "refresh", true, Some("M")),
                ("function", "helper", false, None),
            ]
        );
        assert_eq!(
            info.symbols[1].item.doc.as_deref(),
            Some("Verify a bearer token.")
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 9).as_deref(),
            Some("M.verify_token")
        );
        assert_eq!(info.local_imports, vec!["auth.store", "auth.util"]);
    }
}
