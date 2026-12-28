use tree_sitter::Node;

use super::{ParsedSymbol, make_parsed_symbol, node_text};

struct ExtractCtx<'a> {
    src: &'a str,
    symbols: Vec<ParsedSymbol>,
    imports: Vec<String>,
}

#[derive(Clone, Copy)]
struct Scope<'a> {
    container: Option<&'a str>,
    container_exported: bool,
    member_public: bool,
}

impl Scope<'_> {
    fn exported(self) -> bool {
        self.container_exported && self.member_public
    }
}

pub fn extract(root: Node<'_>, src: &str) -> (Vec<ParsedSymbol>, Vec<String>) {
    let mut ctx = ExtractCtx {
        src,
        symbols: Vec::new(),
        imports: Vec::new(),
    };
    ctx.extract_items(root, None, true, true);
    (ctx.symbols, ctx.imports)
}

fn has_static_storage(node: Node<'_>, src: &str) -> bool {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "storage_class_specifier" && node_text(ch, src).trim() == "static" {
            return true;
        }
    }
    false
}

fn extract_declarator_name<'a>(node: Node<'a>, src: &str) -> Option<(Option<String>, Node<'a>)> {
    match node.kind() {
        "identifier" | "field_identifier" | "destructor_name" | "type_identifier"
        | "operator_name" => Some((None, node)),
        "qualified_identifier" => {
            let name = node.child_by_field_name("name")?;
            let scope = node
                .child_by_field_name("scope")
                .map(|s| node_text(s, src).trim().replace("::", "."))
                .filter(|s| !s.is_empty());
            let (nested_scope, leaf) = extract_declarator_name(name, src)?;
            let combined = match (scope, nested_scope) {
                (Some(a), Some(b)) => Some(format!("{a}.{b}")),
                (Some(a), None) => Some(a),
                (None, b) => b,
            };
            Some((combined, leaf))
        }
        "pointer_declarator"
        | "reference_declarator"
        | "parenthesized_declarator"
        | "function_declarator"
        | "array_declarator"
        | "attributed_declarator"
        | "init_declarator" => {
            if let Some(inner) = node.child_by_field_name("declarator") {
                return extract_declarator_name(inner, src);
            }
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if let Some(found) = extract_declarator_name(ch, src) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn contains_function_declarator(node: Node<'_>) -> bool {
    if node.kind() == "function_declarator" {
        return true;
    }
    if matches!(
        node.kind(),
        "pointer_declarator"
            | "reference_declarator"
            | "parenthesized_declarator"
            | "attributed_declarator"
    ) {
        if let Some(inner) = node.child_by_field_name("declarator") {
            return contains_function_declarator(inner);
        }
        let mut cursor = node.walk();
        for ch in node.named_children(&mut cursor) {
            if contains_function_declarator(ch) {
                return true;
            }
        }
    }
    false
}

fn join_container(base: Option<&str>, extra: Option<String>) -> Option<String> {
    match (base, extra) {
        (Some(a), Some(b)) => Some(format!("{a}.{b}")),
        (Some(a), None) => Some(a.to_string()),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

impl<'a> ExtractCtx<'a> {
    fn extract_items(
        &mut self,
        parent: Node<'_>,
        container: Option<&str>,
        container_exported: bool,
        default_public: bool,
    ) {
        let mut member_public = default_public;
        let mut cursor = parent.walk();
        for child in parent.named_children(&mut cursor) {
            if child.kind() == "access_specifier" {
                let txt = node_text(child, self.src).trim();
                member_public = txt.starts_with("public") || txt.starts_with("protected");
                continue;
            }
            let scope = Scope {
                container,
                container_exported,
                member_public,
            };
            self.extract_single_item(child, child, scope);
        }
    }

    fn extract_single_item(&mut self, node: Node<'_>, decl_node: Node<'_>, scope: Scope<'_>) {
        match node.kind() {
            "preproc_include" => self.extract_include(node),
            "preproc_def" | "preproc_function_def" => self.extract_macro(node, scope.container),
            "function_definition" => self.extract_function_def(node, decl_node, scope),
            "declaration" | "field_declaration" => {
                self.extract_decl_or_proto(node, decl_node, scope)
            }
            "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier" => {
                self.extract_type_specifier(node, decl_node, scope.container, scope.exported());
            }
            "type_definition" => {
                self.extract_typedef(node, decl_node, scope.container, scope.exported());
            }
            "alias_declaration" => {
                self.extract_using_alias(node, decl_node, scope.container, scope.exported());
            }
            "namespace_definition" => self.extract_namespace(node, scope),
            "template_declaration" => self.extract_template_decl(node, decl_node, scope),
            "linkage_specification" => self.extract_linkage_spec(node, decl_node, scope),
            "preproc_ifdef" | "preproc_if" | "preproc_else" | "preproc_elif" => {
                self.extract_items(
                    node,
                    scope.container,
                    scope.container_exported,
                    scope.member_public,
                );
            }
            _ => {}
        }
    }

    fn extract_template_decl(&mut self, node: Node<'_>, decl_node: Node<'_>, scope: Scope<'_>) {
        let mut cursor = node.walk();
        for ch in node.named_children(&mut cursor) {
            if ch.kind() != "template_parameter_list" {
                self.extract_single_item(ch, decl_node, scope);
            }
        }
    }

    fn extract_linkage_spec(&mut self, node: Node<'_>, decl_node: Node<'_>, scope: Scope<'_>) {
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        if body.kind() == "declaration_list" {
            self.extract_items(
                body,
                scope.container,
                scope.container_exported,
                scope.member_public,
            );
        } else {
            self.extract_single_item(body, decl_node, scope);
        }
    }

    fn extract_include(&mut self, node: Node<'_>) {
        if let Some(path_node) = node.child_by_field_name("path") {
            let raw = node_text(path_node, self.src).trim();
            if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
                && !inner.is_empty()
            {
                self.imports.push(inner.to_string());
            }
        }
    }

    fn extract_macro(&mut self, node: Node<'_>, container: Option<&str>) {
        if let Some(name_node) = node.child_by_field_name("name") {
            let name = node_text(name_node, self.src).trim();
            if !name.is_empty() {
                self.symbols.push(make_parsed_symbol(
                    "macro",
                    name_node,
                    node,
                    container.map(str::to_string),
                    !name.starts_with('_'),
                    self.src,
                ));
            }
        }
    }

    fn extract_function_def(&mut self, node: Node<'_>, decl_node: Node<'_>, scope: Scope<'_>) {
        let Some(declarator) = node.child_by_field_name("declarator") else {
            return;
        };
        let Some((qual_scope, name_node)) = extract_declarator_name(declarator, self.src) else {
            return;
        };
        let full_container = join_container(scope.container, qual_scope);
        let kind = if full_container.is_some() {
            "method"
        } else {
            "function"
        };
        let exported = if scope.container.is_some() {
            scope.exported()
        } else {
            !has_static_storage(node, self.src)
        };
        self.symbols.push(make_parsed_symbol(
            kind,
            name_node,
            decl_node,
            full_container,
            exported,
            self.src,
        ));
    }

    fn extract_decl_or_proto(&mut self, node: Node<'_>, decl_node: Node<'_>, scope: Scope<'_>) {
        if let Some(ty) = node.child_by_field_name("type")
            && matches!(
                ty.kind(),
                "class_specifier" | "struct_specifier" | "union_specifier" | "enum_specifier"
            )
            && ty.child_by_field_name("body").is_some()
        {
            self.extract_type_specifier(ty, decl_node, scope.container, scope.exported());
        }

        let mut cursor = node.walk();
        for declarator in node.children_by_field_name("declarator", &mut cursor) {
            if !contains_function_declarator(declarator) {
                continue;
            }
            let Some((qual_scope, name_node)) = extract_declarator_name(declarator, self.src)
            else {
                continue;
            };
            let full_container = join_container(scope.container, qual_scope);
            let kind = if full_container.is_some() {
                "method"
            } else {
                "function"
            };
            let exported = if scope.container.is_some() {
                scope.exported()
            } else {
                !has_static_storage(node, self.src)
            };
            self.symbols.push(make_parsed_symbol(
                kind,
                name_node,
                decl_node,
                full_container,
                exported,
                self.src,
            ));
        }
    }

    fn extract_type_specifier(
        &mut self,
        node: Node<'_>,
        decl_node: Node<'_>,
        container: Option<&str>,
        exported: bool,
    ) {
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        let Some(name_node) = node.child_by_field_name("name") else {
            return;
        };
        let name = node_text(name_node, self.src).trim().to_string();
        if name.is_empty() {
            return;
        }
        let kind = match node.kind() {
            "class_specifier" => "class",
            "struct_specifier" => "struct",
            "union_specifier" => "union",
            _ => "enum",
        };
        self.symbols.push(make_parsed_symbol(
            kind,
            name_node,
            decl_node,
            container.map(str::to_string),
            exported,
            self.src,
        ));
        if matches!(node.kind(), "class_specifier" | "struct_specifier") {
            let nested = join_container(container, Some(name));
            let default_public = node.kind() != "class_specifier";
            self.extract_items(body, nested.as_deref(), exported, default_public);
        }
    }

    fn extract_typedef(
        &mut self,
        node: Node<'_>,
        decl_node: Node<'_>,
        container: Option<&str>,
        exported: bool,
    ) {
        if let Some(ty) = node.child_by_field_name("type")
            && matches!(
                ty.kind(),
                "struct_specifier" | "union_specifier" | "enum_specifier"
            )
            && ty.child_by_field_name("body").is_some()
        {
            self.extract_type_specifier(ty, decl_node, container, exported);
        }
        if let Some(declarator) = node.child_by_field_name("declarator")
            && let Some((_, name_node)) = extract_declarator_name(declarator, self.src)
        {
            self.symbols.push(make_parsed_symbol(
                "type",
                name_node,
                decl_node,
                container.map(str::to_string),
                exported,
                self.src,
            ));
        }
    }

    fn extract_using_alias(
        &mut self,
        node: Node<'_>,
        decl_node: Node<'_>,
        container: Option<&str>,
        exported: bool,
    ) {
        if let Some(name_node) = node.child_by_field_name("name") {
            self.symbols.push(make_parsed_symbol(
                "type",
                name_node,
                decl_node,
                container.map(str::to_string),
                exported,
                self.src,
            ));
        }
    }

    fn extract_namespace(&mut self, node: Node<'_>, scope: Scope<'_>) {
        let ns_name = node
            .child_by_field_name("name")
            .map(|n| node_text(n, self.src).trim().replace("::", "."))
            .filter(|s| !s.is_empty());
        let nested = join_container(scope.container, ns_name);
        if let Some(body) = node.child_by_field_name("body") {
            self.extract_items(body, nested.as_deref(), scope.container_exported, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::protocol::Language;
    use crate::syntax::{analyze_file, enclosing_symbol_at_line};

    #[test]
    fn extracts_c_structs_typedefs_macros_functions_and_includes() {
        let src = r#"#include <stdint.h>
#include "auth.h"

#define MAX_TOKENS 64

typedef struct Token {
    int len;
} Token;

static int helper(int x) {
    return x + 1;
}

/* Verify token length. */
int verify_token(const Token *t) {
    return helper(t->len);
}
"#;
        let info = analyze_file(Language::C, Path::new("auth.c"), src).unwrap();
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
                ("macro", "MAX_TOKENS", true, None),
                ("struct", "Token", true, None),
                ("type", "Token", true, None),
                ("function", "helper", false, None),
                ("function", "verify_token", true, None),
            ]
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 16).as_deref(),
            Some("verify_token")
        );
        assert_eq!(info.local_imports, vec!["auth.h"]);
    }

    #[test]
    fn extracts_cpp_namespaces_classes_access_and_qualified_methods() {
        let src = r#"#include "service.hpp"

namespace acme {

using TokenId = int;

class AuthService {
  int secret();
public:
  bool verify(const char *tok) const;
};

bool AuthService::verify(const char *tok) const {
  return tok != nullptr;
}

}
"#;
        let info = analyze_file(Language::Cpp, Path::new("service.cpp"), src).unwrap();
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
                ("type", "TokenId", true, Some("acme")),
                ("class", "AuthService", true, Some("acme")),
                ("method", "secret", false, Some("acme.AuthService")),
                ("method", "verify", true, Some("acme.AuthService")),
                ("method", "verify", true, Some("acme.AuthService")),
            ]
        );
        assert_eq!(
            enclosing_symbol_at_line(&info, 14).as_deref(),
            Some("acme.AuthService.verify")
        );
        assert_eq!(info.local_imports, vec!["service.hpp"]);
    }

    #[test]
    fn extracts_symbols_inside_include_guarded_headers() {
        let src = r#"#ifndef ACME_AUTH_H
#define ACME_AUTH_H

#include "types.h"

struct Session {
    int id;
};

#ifdef ENABLE_STRICT
int verify_strict(const struct Session *s);
#else
int verify_relaxed(const struct Session *s);
#endif

#endif
"#;
        let info = analyze_file(Language::Cpp, Path::new("auth.h"), src).unwrap();
        let names: Vec<_> = info
            .symbols
            .iter()
            .map(|s| (&s.item.kind[..], &s.item.name[..]))
            .collect();
        assert!(names.contains(&("struct", "Session")));
        assert!(names.contains(&("function", "verify_strict")));
        assert!(names.contains(&("function", "verify_relaxed")));
        assert_eq!(info.local_imports, vec!["types.h"]);
    }
}
