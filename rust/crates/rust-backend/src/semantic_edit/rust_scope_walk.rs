//! Tree-sitter Rust scope & changed-line identifier collector for syntax-index auto-import.

use std::collections::HashSet;

use tree_sitter::Node;

use crate::move_items::use_ast::{
    collect_flat_use_entries_in_snippet, collect_top_level_use_declarations,
};

use super::crate_def_index::CrateDefIndex;
use super::rust_scope_bindings::{
    collect_top_level_decls, extract_rust_pattern_bindings, push_decl_node_name, push_use_entries,
    ScopeStack,
};

/// Collects ordered, deduplicated identifier references appearing on `changed_lines` (1-based)
/// that are NOT declared in the file, NOT imported by its `use` items (including globs/aliases),
/// NOT in `prelude`, and NOT local bindings/parameters/generics of enclosing items.
pub(super) fn collect_unresolved_changed_line_idents(
    source: &str,
    changed_lines: &HashSet<usize>,
    current_mod: &[String],
    index: &CrateDefIndex,
    prelude: &[&str],
) -> Vec<String> {
    if changed_lines.is_empty() {
        return Vec::new();
    }
    let mut parser = tree_sitter::Parser::new();
    let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let root = tree.root_node();
    let bytes = source.as_bytes();

    let mut scope = ScopeStack::new();
    for &p in prelude {
        scope.push(p);
    }
    collect_top_level_decls(root, bytes, &mut scope);
    for span in collect_top_level_use_declarations(source) {
        push_use_entries(&span.entries, current_mod, index, &mut scope);
    }

    let mut collector = IdentCollector {
        bytes,
        source,
        changed_lines,
        current_mod,
        index,
        scope,
        ordered: Vec::new(),
        seen: HashSet::new(),
    };
    collector.visit_container_children(root);
    collector.ordered
}

struct IdentCollector<'a> {
    bytes: &'a [u8],
    source: &'a str,
    changed_lines: &'a HashSet<usize>,
    current_mod: &'a [String],
    index: &'a CrateDefIndex,
    scope: ScopeStack,
    ordered: Vec<String>,
    seen: HashSet<String>,
}

impl<'a> IdentCollector<'a> {
    fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.bytes).unwrap_or("")
    }

    fn overlaps_changed(&self, node: Node<'_>) -> bool {
        let start = node.start_position().row + 1;
        let end = node.end_position().row + 1;
        (start..=end).any(|l| self.changed_lines.contains(&l))
    }

    fn line_changed(&self, node: Node<'_>) -> bool {
        self.changed_lines.contains(&(node.start_position().row + 1))
    }

    fn record_if_unresolved(&mut self, node: Node<'_>) {
        if !self.line_changed(node) {
            return;
        }
        let ident = self.node_text(node).trim();
        if ident.is_empty() || ident == "_" || self.scope.contains(ident) {
            return;
        }
        if self.seen.insert(ident.to_string()) {
            self.ordered.push(ident.to_string());
        }
    }

    fn visit_container_children(&mut self, container: Node<'_>) {
        let mut c = container.walk();
        for ch in container.children(&mut c) {
            if ch.is_named() {
                self.visit_node(ch);
            }
        }
    }

    fn visit_node(&mut self, node: Node<'_>) {
        match node.kind() {
            "use_declaration"
            | "attribute_item"
            | "inner_attribute_item"
            | "extern_crate_declaration"
            | "line_comment"
            | "block_comment"
            | "string_literal"
            | "raw_string_literal"
            | "char_literal"
            | "lifetime"
            | "label" => {}

            // Nested inline `mod foo { ... }` blocks are out of scope for file-level imports.
            "mod_item" => {}

            "function_item" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let cp = self.scope.checkpoint();
                if let Some(tp) = node.child_by_field_name("type_parameters") {
                    self.push_type_parameters(tp);
                    self.visit_node(tp);
                }
                if let Some(params) = node.child_by_field_name("parameters") {
                    self.visit_fn_parameters(params);
                }
                if let Some(ret) = node.child_by_field_name("return_type") {
                    self.visit_node(ret);
                }
                if let Some(wc) = find_child_of_kind(node, "where_clause") {
                    self.visit_node(wc);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_node(body);
                }
                self.scope.rollback(cp);
            }

            "impl_item" | "trait_item" | "struct_item" | "enum_item" | "union_item"
            | "type_item" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let cp = self.scope.checkpoint();
                if let Some(tp) = node.child_by_field_name("type_parameters") {
                    self.push_type_parameters(tp);
                    self.visit_node(tp);
                }
                match node.kind() {
                    "impl_item" | "trait_item" => {
                        if let Some(tr) = node.child_by_field_name("trait") {
                            self.visit_node(tr);
                        }
                        if let Some(ty) = node.child_by_field_name("type") {
                            self.visit_node(ty);
                        }
                        if let Some(bounds) = node.child_by_field_name("bounds") {
                            self.visit_node(bounds);
                        }
                        if let Some(wc) = find_child_of_kind(node, "where_clause") {
                            self.visit_node(wc);
                        }
                        if let Some(body) = node.child_by_field_name("body") {
                            self.visit_container_children(body);
                        }
                    }
                    "struct_item" | "union_item" => {
                        if let Some(wc) = find_child_of_kind(node, "where_clause") {
                            self.visit_node(wc);
                        }
                        if let Some(body) = node.child_by_field_name("body") {
                            self.visit_struct_or_enum_body(body);
                        }
                    }
                    "enum_item" => {
                        if let Some(wc) = find_child_of_kind(node, "where_clause") {
                            self.visit_node(wc);
                        }
                        if let Some(body) = node.child_by_field_name("body") {
                            self.visit_enum_body(body);
                        }
                    }
                    _ => {
                        if let Some(wc) = find_child_of_kind(node, "where_clause") {
                            self.visit_node(wc);
                        }
                        if let Some(ty) = node.child_by_field_name("type") {
                            self.visit_node(ty);
                        }
                    }
                }
                self.scope.rollback(cp);
            }

            "block" | "async_block" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let cp = self.scope.checkpoint();
                self.push_block_local_items(node);
                self.visit_container_children(node);
                self.scope.rollback(cp);
            }

            "let_declaration" => {
                if self.overlaps_changed(node) {
                    if let Some(ty) = node.child_by_field_name("type") {
                        self.visit_node(ty);
                    }
                    if let Some(val) = node.child_by_field_name("value") {
                        self.visit_node(val);
                    }
                    if let Some(pat) = node.child_by_field_name("pattern") {
                        self.visit_pattern_type_refs(pat, false);
                    }
                    if let Some(alt) = node.child_by_field_name("alternative") {
                        self.visit_node(alt);
                    }
                }
                if let Some(pat) = node.child_by_field_name("pattern") {
                    for ident in extract_rust_pattern_bindings(pat, self.bytes, false) {
                        self.scope.push(&ident);
                    }
                }
            }

            "for_expression" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_node(val);
                }
                let cp = self.scope.checkpoint();
                if let Some(pat) = node.child_by_field_name("pattern") {
                    if self.overlaps_changed(pat) {
                        self.visit_pattern_type_refs(pat, false);
                    }
                    for ident in extract_rust_pattern_bindings(pat, self.bytes, false) {
                        self.scope.push(&ident);
                    }
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_node(body);
                }
                self.scope.rollback(cp);
            }

            "if_expression" | "while_expression" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let cp = self.scope.checkpoint();
                if let Some(cond) = node.child_by_field_name("condition") {
                    self.visit_condition_and_bind(cond);
                }
                if let Some(body) = node
                    .child_by_field_name("consequence")
                    .or_else(|| node.child_by_field_name("body"))
                {
                    self.visit_node(body);
                }
                self.scope.rollback(cp);
                if let Some(alt) = node.child_by_field_name("alternative") {
                    self.visit_node(alt);
                }
            }

            "match_expression" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_node(val);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_container_children(body);
                }
            }

            "match_arm" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let cp = self.scope.checkpoint();
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.visit_pattern_type_refs(pat, true);
                    for ident in extract_rust_pattern_bindings(pat, self.bytes, true) {
                        self.scope.push(&ident);
                    }
                    if let Some(guard) = pat.child_by_field_name("condition") {
                        self.visit_node(guard);
                    }
                }
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_node(val);
                }
                self.scope.rollback(cp);
            }

            "closure_expression" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let cp = self.scope.checkpoint();
                if let Some(params) = node.child_by_field_name("parameters") {
                    self.visit_closure_parameters(params);
                }
                if let Some(ret) = node.child_by_field_name("return_type") {
                    self.visit_node(ret);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_node(body);
                }
                self.scope.rollback(cp);
            }

            "field_expression" => {
                if self.overlaps_changed(node) {
                    if let Some(val) = node.child_by_field_name("value") {
                        self.visit_node(val);
                    }
                }
            }

            "struct_expression" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                if let Some(name) = node.child_by_field_name("name") {
                    self.visit_node(name);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    let mut c = body.walk();
                    for ch in body.children(&mut c) {
                        match ch.kind() {
                            "field_initializer" => {
                                if let Some(val) = ch.child_by_field_name("value") {
                                    self.visit_node(val);
                                }
                            }
                            "shorthand_field_initializer" | "base_field_initializer" => {
                                self.visit_node(ch);
                            }
                            _ => {}
                        }
                    }
                }
            }

            "scoped_identifier" | "scoped_type_identifier" => {
                if self.overlaps_changed(node) {
                    self.visit_scoped_path(node);
                }
            }

            "macro_invocation" => {
                if !self.overlaps_changed(node) {
                    return;
                }
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "token_tree" && self.overlaps_changed(ch) {
                        self.visit_token_tree(ch);
                    }
                }
            }

            "type_identifier" | "identifier" => {
                self.record_if_unresolved(node);
            }

            _ => {
                if self.overlaps_changed(node) {
                    self.visit_container_children(node);
                }
            }
        }
    }

    fn visit_fn_parameters(&mut self, params: Node<'_>) {
        let check = self.overlaps_changed(params);
        let mut c = params.walk();
        for ch in params.children(&mut c) {
            if ch.kind() == "parameter" {
                if check {
                    if let Some(ty) = ch.child_by_field_name("type") {
                        self.visit_node(ty);
                    }
                    if let Some(pat) = ch.child_by_field_name("pattern") {
                        self.visit_pattern_type_refs(pat, false);
                    }
                }
                if let Some(pat) = ch.child_by_field_name("pattern") {
                    for ident in extract_rust_pattern_bindings(pat, self.bytes, false) {
                        self.scope.push(&ident);
                    }
                }
            }
        }
    }

    fn visit_closure_parameters(&mut self, params: Node<'_>) {
        let mut c = params.walk();
        for ch in params.children(&mut c) {
            if ch.kind() == "parameter" {
                if let Some(ty) = ch.child_by_field_name("type") {
                    self.visit_node(ty);
                }
                if let Some(pat) = ch.child_by_field_name("pattern") {
                    self.visit_pattern_type_refs(pat, false);
                    for ident in extract_rust_pattern_bindings(pat, self.bytes, false) {
                        self.scope.push(&ident);
                    }
                }
            } else if ch.is_named() {
                for ident in extract_rust_pattern_bindings(ch, self.bytes, false) {
                    self.scope.push(&ident);
                }
            }
        }
    }

    fn visit_condition_and_bind(&mut self, cond: Node<'_>) {
        match cond.kind() {
            "let_condition" => {
                if self.overlaps_changed(cond) {
                    if let Some(val) = cond.child_by_field_name("value") {
                        self.visit_node(val);
                    }
                    if let Some(pat) = cond.child_by_field_name("pattern") {
                        self.visit_pattern_type_refs(pat, false);
                    }
                }
                if let Some(pat) = cond.child_by_field_name("pattern") {
                    for ident in extract_rust_pattern_bindings(pat, self.bytes, false) {
                        self.scope.push(&ident);
                    }
                }
            }
            "let_chain" => {
                let mut c = cond.walk();
                for ch in cond.children(&mut c) {
                    if ch.is_named() {
                        self.visit_condition_and_bind(ch);
                    }
                }
            }
            _ => {
                if self.overlaps_changed(cond) {
                    self.visit_node(cond);
                }
            }
        }
    }

    fn visit_struct_or_enum_body(&mut self, body: Node<'_>) {
        let mut c = body.walk();
        for ch in body.children(&mut c) {
            match ch.kind() {
                "field_declaration" => {
                    if self.overlaps_changed(ch) {
                        if let Some(ty) = ch.child_by_field_name("type") {
                            self.visit_node(ty);
                        }
                    }
                }
                "ordered_field_declaration_list" => {
                    self.visit_struct_or_enum_body(ch);
                }
                _ if ch.is_named()
                    && ch.kind() != "field_identifier"
                    && self.overlaps_changed(ch) =>
                {
                    self.visit_node(ch);
                }
                _ => {}
            }
        }
    }

    fn visit_enum_body(&mut self, body: Node<'_>) {
        let mut c = body.walk();
        for ch in body.children(&mut c) {
            if ch.kind() == "enum_variant" && self.overlaps_changed(ch) {
                if let Some(vbody) = ch.child_by_field_name("body") {
                    self.visit_struct_or_enum_body(vbody);
                }
                if let Some(val) = ch.child_by_field_name("value") {
                    self.visit_node(val);
                }
            }
        }
    }

    fn visit_scoped_path(&mut self, mut node: Node<'_>) {
        loop {
            if let Some(ta) = node.child_by_field_name("type_arguments") {
                self.visit_node(ta);
            }
            let Some(path) = node.child_by_field_name("path") else {
                break;
            };
            if matches!(path.kind(), "scoped_identifier" | "scoped_type_identifier") {
                node = path;
                continue;
            }
            match path.kind() {
                "identifier" | "type_identifier" => self.record_if_unresolved(path),
                "crate" | "self" | "super" | "metavariable" => {}
                _ => self.visit_node(path),
            }
            return;
        }
    }

    fn visit_pattern_type_refs(&mut self, node: Node<'_>, allow_upper_bare_ident: bool) {
        if !self.overlaps_changed(node) {
            return;
        }
        match node.kind() {
            "scoped_identifier" | "scoped_type_identifier" => self.visit_scoped_path(node),
            "type_identifier" => self.record_if_unresolved(node),
            "identifier" if allow_upper_bare_ident => {
                if self
                    .node_text(node)
                    .trim()
                    .starts_with(|c: char| c.is_ascii_uppercase())
                {
                    self.record_if_unresolved(node);
                }
            }
            "struct_pattern" | "tuple_struct_pattern" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    self.visit_node(ty);
                }
                let ty_id = node.child_by_field_name("type").map(|n| n.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.is_named() && Some(ch.id()) != ty_id {
                        self.visit_pattern_type_refs(ch, allow_upper_bare_ident);
                    }
                }
            }
            "field_pattern" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.visit_pattern_type_refs(pat, allow_upper_bare_ident);
                }
            }
            "match_pattern" => {
                let cond_id = node.child_by_field_name("condition").map(|n| n.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.is_named() && Some(ch.id()) != cond_id {
                        self.visit_pattern_type_refs(ch, allow_upper_bare_ident);
                    }
                }
            }
            _ => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.is_named() {
                        self.visit_pattern_type_refs(ch, allow_upper_bare_ident);
                    }
                }
            }
        }
    }

    fn visit_token_tree(&mut self, tt: Node<'_>) {
        let mut c = tt.walk();
        let children: Vec<Node<'_>> = tt.children(&mut c).collect();
        let mut prev_punct: Option<&str> = None;

        for (idx, &ch) in children.iter().enumerate() {
            match ch.kind() {
                "line_comment" | "block_comment" | "string_literal" | "raw_string_literal"
                | "char_literal" | "lifetime" => {
                    prev_punct = None;
                }
                "token_tree" => {
                    if self.overlaps_changed(ch) {
                        self.visit_token_tree(ch);
                    }
                    prev_punct = None;
                }
                "identifier" | "type_identifier" => {
                    let preceded_by_member_or_path =
                        matches!(prev_punct, Some(".") | Some("::"));
                    let next_tok = children.get(idx + 1).map(|n| self.node_text(*n).trim());
                    let followed_by_colon_or_bang_or_eq =
                        matches!(next_tok, Some(":") | Some("!") | Some("="));
                    if !preceded_by_member_or_path && !followed_by_colon_or_bang_or_eq {
                        self.record_if_unresolved(ch);
                    }
                    prev_punct = None;
                }
                _ => {
                    let txt = self.node_text(ch).trim();
                    prev_punct = (!txt.is_empty()).then_some(txt);
                }
            }
        }
    }

    fn push_type_parameters(&mut self, tp: Node<'_>) {
        let mut c = tp.walk();
        for ch in tp.children(&mut c) {
            let name_node = match ch.kind() {
                "type_parameter" | "const_parameter" => ch.child_by_field_name("name"),
                "constrained_type_parameter" => ch.child_by_field_name("left"),
                _ => None,
            };
            if let Some(n) = name_node {
                self.scope.push(self.node_text(n).trim());
            } else if ch.kind() == "type_identifier" {
                self.scope.push(self.node_text(ch).trim());
            }
        }
    }

    fn push_block_local_items(&mut self, block: Node<'_>) {
        let mut c = block.walk();
        for ch in block.children(&mut c) {
            match ch.kind() {
                "use_declaration" => {
                    if let Ok(raw) = ch.utf8_text(self.bytes) {
                        let entries = collect_flat_use_entries_in_snippet(raw);
                        push_use_entries(&entries, self.current_mod, self.index, &mut self.scope);
                    }
                }
                _ => push_decl_node_name(ch, self.bytes, &mut self.scope),
            }
        }
        let _ = self.source;
    }
}

fn find_child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut c = node.walk();
    let found = node.children(&mut c).find(|ch| ch.kind() == kind);
    found
}
