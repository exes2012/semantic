//! Lexical scope stack, declaration collection, `use` binding expansion,
//! and tree-sitter pattern binding extraction for `rust_scope_walk`.

use std::collections::HashMap;

use tree_sitter::Node;

use crate::move_items::use_ast::FlatUseEntry;

use super::crate_def_index::CrateDefIndex;

/// Scoped identifier stack with O(1) lookup and lexical rollback checkpoints.
pub(super) struct ScopeStack {
    names: Vec<String>,
    counts: HashMap<String, usize>,
}

impl ScopeStack {
    pub(super) fn new() -> Self {
        Self {
            names: Vec::new(),
            counts: HashMap::new(),
        }
    }

    pub(super) fn checkpoint(&self) -> usize {
        self.names.len()
    }

    pub(super) fn push(&mut self, name: &str) {
        if name.is_empty() || name == "_" {
            return;
        }
        let owned = name.to_string();
        *self.counts.entry(owned.clone()).or_insert(0) += 1;
        self.names.push(owned);
    }

    pub(super) fn rollback(&mut self, checkpoint: usize) {
        while self.names.len() > checkpoint {
            if let Some(name) = self.names.pop() {
                if let Some(cnt) = self.counts.get_mut(&name) {
                    if *cnt <= 1 {
                        self.counts.remove(&name);
                    } else {
                        *cnt -= 1;
                    }
                }
            }
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.counts.contains_key(name)
    }
}

pub(super) fn collect_top_level_decls(root: Node<'_>, bytes: &[u8], scope: &mut ScopeStack) {
    let mut c = root.walk();
    for ch in root.children(&mut c) {
        if ch.kind() == "foreign_mod_item" {
            if let Some(body) = ch.child_by_field_name("body") {
                let mut fc = body.walk();
                for inner in body.children(&mut fc) {
                    push_decl_node_name(inner, bytes, scope);
                }
            }
        } else {
            push_decl_node_name(ch, bytes, scope);
        }
    }
}

pub(super) fn push_decl_node_name(node: Node<'_>, bytes: &[u8], scope: &mut ScopeStack) {
    match node.kind() {
        "struct_item" | "enum_item" | "union_item" | "trait_item" | "type_item"
        | "function_item" | "const_item" | "static_item" | "mod_item" | "macro_definition" => {
            if let Some(n) = node.child_by_field_name("name") {
                if let Ok(txt) = n.utf8_text(bytes) {
                    scope.push(txt.trim());
                }
            }
        }
        "extern_crate_declaration" => {
            if let Some(n) = node
                .child_by_field_name("alias")
                .or_else(|| node.child_by_field_name("name"))
            {
                if let Ok(txt) = n.utf8_text(bytes) {
                    scope.push(txt.trim());
                }
            }
        }
        _ => {}
    }
}

pub(super) fn push_use_entries(
    entries: &[FlatUseEntry],
    current_mod: &[String],
    index: &CrateDefIndex,
    scope: &mut ScopeStack,
) {
    for entry in entries {
        if entry.is_wildcard {
            if let Some(target_mod) = index.resolve_glob_module_segs(entry, current_mod) {
                for name in index.module_defs(&target_mod) {
                    scope.push(name);
                }
            }
        } else {
            scope.push(&entry.binding_name());
        }
    }
}

pub(super) fn extract_rust_pattern_bindings(
    node: Node<'_>,
    bytes: &[u8],
    is_match_arm: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        match cur.kind() {
            "identifier" | "shorthand_field_identifier" | "implicit_parameter" => {
                if let Ok(txt) = cur.utf8_text(bytes) {
                    let s = txt.trim();
                    let skip_upper = is_match_arm && s.starts_with(|c: char| c.is_ascii_uppercase());
                    if !s.is_empty() && s != "_" && !skip_upper {
                        out.push(s.to_string());
                    }
                }
            }
            "scoped_identifier"
            | "scoped_type_identifier"
            | "type_identifier"
            | "field_identifier"
            | "literal_pattern"
            | "range_pattern" => {}
            "struct_pattern" | "tuple_struct_pattern" => {
                let ty_id = cur.child_by_field_name("type").map(|n| n.id());
                let mut c = cur.walk();
                for ch in cur.children(&mut c) {
                    if Some(ch.id()) != ty_id {
                        stack.push(ch);
                    }
                }
            }
            "field_pattern" => {
                if let Some(pat) = cur.child_by_field_name("pattern") {
                    stack.push(pat);
                } else {
                    let mut c = cur.walk();
                    for ch in cur.children(&mut c) {
                        if ch.kind() == "shorthand_field_identifier" {
                            stack.push(ch);
                        }
                    }
                }
            }
            "match_pattern" => {
                let cond_id = cur.child_by_field_name("condition").map(|n| n.id());
                let mut c = cur.walk();
                for ch in cur.children(&mut c) {
                    if Some(ch.id()) != cond_id {
                        stack.push(ch);
                    }
                }
            }
            _ => {
                let mut c = cur.walk();
                for ch in cur.children(&mut c) {
                    stack.push(ch);
                }
            }
        }
    }
    out
}
