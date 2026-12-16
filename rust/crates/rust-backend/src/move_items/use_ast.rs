//! Tree-sitter AST parser and rewriter for Rust `use_declaration` statements.
//!
//! Handles single-line, multi-line, arbitrarily nested `use a::{b::{c, d}, e};`,
//! `as Alias`, `pub`/`pub(crate)`/`pub(super)` visibility, leading `#[...]` attributes,
//! and `use a::*;` glob imports.

use std::collections::{HashMap, HashSet};

use super::plan::contains_whole_word_ident;

/// One flattened import leaf extracted from a Rust `use_declaration` AST node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlatUseEntry {
    pub(crate) path_segs: Vec<String>,
    pub(crate) alias: Option<String>,
    pub(crate) is_wildcard: bool,
}

impl FlatUseEntry {
    pub(crate) fn binding_name(&self) -> String {
        if let Some(ref a) = self.alias {
            return a.clone();
        }
        if self.path_segs.last().is_some_and(|s| s == "self") && self.path_segs.len() >= 2 {
            return self.path_segs[self.path_segs.len() - 2].clone();
        }
        self.path_segs.last().cloned().unwrap_or_default()
    }

    pub(crate) fn format_path(&self) -> String {
        let mut p = if self.is_wildcard {
            if self.path_segs.is_empty() {
                "*".to_string()
            } else {
                format!("{}::*", self.path_segs.join("::"))
            }
        } else if self.path_segs.last().is_some_and(|s| s == "self") && self.path_segs.len() >= 2 {
            self.path_segs[..self.path_segs.len() - 1].join("::")
        } else {
            self.path_segs.join("::")
        };
        if let Some(ref a) = self.alias {
            p.push_str(" as ");
            p.push_str(a);
        }
        p
    }
}

/// Byte span and parsed AST metadata for one `use_declaration` statement.
#[derive(Debug, Clone)]
pub(crate) struct UseDeclSpan {
    pub(crate) full_start: usize,
    pub(crate) end: usize,
    pub(crate) indent: String,
    pub(crate) attrs_prefix: String,
    pub(crate) vis_prefix: String,
    pub(crate) entries: Vec<FlatUseEntry>,
}

/// Parses a single `use` snippet and returns all flattened entries (reused by `conflicts.rs`).
pub(crate) fn collect_flat_use_entries_in_snippet(snippet: &str) -> Vec<FlatUseEntry> {
    let mut parser = tree_sitter::Parser::new();
    let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(snippet, None) else {
        return Vec::new();
    };
    let bytes = snippet.as_bytes();
    let mut out = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "use_declaration" {
            if let Some(arg) = node.child_by_field_name("argument") {
                flatten_use_tree(arg, bytes, &[], &mut out);
            }
            continue;
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            stack.push(ch);
        }
    }
    out
}

/// Collects all `use_declaration` spans in a Rust source file (top-level, inside `mod {}`,
/// and inside functions/impls).
pub(crate) fn collect_use_declarations(source: &str) -> Vec<UseDeclSpan> {
    collect_use_declarations_impl(source, true)
}

/// Collects ONLY top-level `use_declaration` spans in a Rust source file (excluding nested
/// `mod tests {}` or function bodies).
pub(crate) fn collect_top_level_use_declarations(source: &str) -> Vec<UseDeclSpan> {
    collect_use_declarations_impl(source, false)
}

fn collect_use_declarations_impl(source: &str, recurse: bool) -> Vec<UseDeclSpan> {
    let mut parser = tree_sitter::Parser::new();
    let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let bytes = source.as_bytes();
    let mut result = Vec::new();
    collect_use_decls_in_container(tree.root_node(), source, bytes, recurse, &mut result);
    result.sort_by_key(|d| d.full_start);
    result
}

/// Rewrites one `UseDeclSpan` if any entry matches `(src_segs, moved)` or a glob `src_segs::*`
/// covers symbols referenced in `body_without_uses`. Returns `None` if untouched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rewrite_use_declaration(
    decl: &UseDeclSpan,
    src_segs: &[String],
    dst_segs: &[String],
    moved: &HashSet<String>,
    body_without_uses: &str,
    line_ending: &str,
    drop_moved_in_dst: bool,
) -> Option<String> {
    let mut kept: Vec<FlatUseEntry> = Vec::new();
    let mut moved_out: Vec<FlatUseEntry> = Vec::new();
    let mut changed = false;

    for entry in &decl.entries {
        if entry.is_wildcard {
            kept.push(entry.clone());
            if !drop_moved_in_dst && entry.path_segs == src_segs && !dst_segs.is_empty() {
                let is_pub_glob = decl.vis_prefix.starts_with("pub");
                let mut needed: Vec<String> = moved
                    .iter()
                    .filter(|sym| is_pub_glob || contains_whole_word_ident(body_without_uses, sym))
                    .cloned()
                    .collect();
                needed.sort();
                if !needed.is_empty() {
                    changed = true;
                    for sym in needed {
                        let mut segs = dst_segs.to_vec();
                        segs.push(sym);
                        moved_out.push(FlatUseEntry {
                            path_segs: segs,
                            alias: None,
                            is_wildcard: false,
                        });
                    }
                }
            }
            continue;
        }

        let matches_moved = entry.path_segs.len() > src_segs.len()
            && entry.path_segs[..src_segs.len()] == *src_segs
            && moved.contains(&entry.path_segs[src_segs.len()]);

        if matches_moved {
            changed = true;
            if !drop_moved_in_dst {
                let mut new_segs = dst_segs.to_vec();
                new_segs.extend_from_slice(&entry.path_segs[src_segs.len()..]);
                moved_out.push(FlatUseEntry {
                    path_segs: new_segs,
                    alias: entry.alias.clone(),
                    is_wildcard: false,
                });
            }
        } else {
            kept.push(entry.clone());
        }
    }

    if !changed {
        return None;
    }

    let mut lines: Vec<String> = Vec::new();
    emit_grouped_use_lines(decl, &kept, &mut lines);
    emit_grouped_use_lines(decl, &moved_out, &mut lines);
    Some(lines.join(line_ending))
}

fn emit_grouped_use_lines(
    decl: &UseDeclSpan,
    entries: &[FlatUseEntry],
    target_lines: &mut Vec<String>,
) {
    if entries.is_empty() {
        return;
    }
    let mut order: Vec<Vec<String>> = Vec::new();
    let mut by_prefix: HashMap<Vec<String>, Vec<&FlatUseEntry>> = HashMap::new();
    for e in entries {
        let pref = if e.is_wildcard || e.path_segs.len() <= 1 {
            Vec::new()
        } else {
            e.path_segs[..e.path_segs.len() - 1].to_vec()
        };
        if !by_prefix.contains_key(&pref) {
            order.push(pref.clone());
        }
        by_prefix.entry(pref).or_default().push(e);
    }
    for pref in order {
        let group = &by_prefix[&pref];
        if group.len() == 1 || pref.is_empty() {
            for e in group {
                target_lines.push(format!(
                    "{}{}{}use {};",
                    decl.attrs_prefix,
                    decl.indent,
                    decl.vis_prefix,
                    e.format_path()
                ));
            }
        } else {
            let leaves: Vec<String> = group
                .iter()
                .map(|e| {
                    let last = e.path_segs.last().cloned().unwrap_or_default();
                    match &e.alias {
                        Some(a) => format!("{last} as {a}"),
                        None => last,
                    }
                })
                .collect();
            target_lines.push(format!(
                "{}{}{}use {}::{{{}}};",
                decl.attrs_prefix,
                decl.indent,
                decl.vis_prefix,
                pref.join("::"),
                leaves.join(", ")
            ));
        }
    }
}

fn collect_use_decls_in_container(
    container: tree_sitter::Node<'_>,
    source: &str,
    bytes: &[u8],
    recurse: bool,
    out: &mut Vec<UseDeclSpan>,
) {
    let mut cursor = container.walk();
    let children: Vec<tree_sitter::Node<'_>> = container.children(&mut cursor).collect();
    let mut pending_attrs: Vec<tree_sitter::Node<'_>> = Vec::new();

    for node in children {
        let kind = node.kind();
        if kind == "attribute_item" {
            pending_attrs.push(node);
            continue;
        }
        if kind == "line_comment" || kind == "block_comment" {
            continue;
        }
        if kind == "use_declaration" {
            let decl_start = node.start_byte();
            let line_start = line_start_offset(source, decl_start);
            let indent = source[line_start..decl_start].to_string();

            let (full_start, attrs_prefix) = if let Some(first_attr) = pending_attrs.first() {
                let attr_line_start = line_start_offset(source, first_attr.start_byte());
                (attr_line_start, source[attr_line_start..line_start].to_string())
            } else {
                (line_start, String::new())
            };
            pending_attrs.clear();

            let mut vis_prefix = String::new();
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() == "visibility_modifier" {
                    if let Ok(v) = ch.utf8_text(bytes) {
                        vis_prefix = format!("{} ", v.trim());
                    }
                    break;
                }
            }

            let mut entries = Vec::new();
            if let Some(arg) = node.child_by_field_name("argument") {
                flatten_use_tree(arg, bytes, &[], &mut entries);
            }

            out.push(UseDeclSpan {
                full_start,
                end: node.end_byte(),
                indent,
                attrs_prefix,
                vis_prefix,
                entries,
            });
            continue;
        }

        pending_attrs.clear();
        if recurse && matches!(kind, "mod_item" | "function_item" | "impl_item") {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if matches!(ch.kind(), "declaration_list" | "block") {
                    collect_use_decls_in_container(ch, source, bytes, recurse, out);
                }
            }
        }
    }
}

fn flatten_use_tree(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    prefix: &[String],
    out: &mut Vec<FlatUseEntry>,
) {
    match node.kind() {
        "identifier" | "self" | "super" | "crate" | "metavariable" => {
            if let Ok(txt) = node.utf8_text(bytes) {
                let mut segs = prefix.to_vec();
                segs.push(txt.trim().to_string());
                out.push(FlatUseEntry {
                    path_segs: segs,
                    alias: None,
                    is_wildcard: false,
                });
            }
        }
        "scoped_identifier" => {
            let mut segs = prefix.to_vec();
            collect_path_segments(node, bytes, &mut segs);
            if !segs.is_empty() {
                out.push(FlatUseEntry {
                    path_segs: segs,
                    alias: None,
                    is_wildcard: false,
                });
            }
        }
        "use_as_clause" => {
            let mut segs = prefix.to_vec();
            if let Some(path_node) = node.child_by_field_name("path") {
                collect_path_segments(path_node, bytes, &mut segs);
            }
            let alias = node
                .child_by_field_name("alias")
                .and_then(|a| a.utf8_text(bytes).ok())
                .map(|s| s.trim().to_string());
            if !segs.is_empty() {
                out.push(FlatUseEntry {
                    path_segs: segs,
                    alias,
                    is_wildcard: false,
                });
            }
        }
        "use_wildcard" => {
            let mut segs = prefix.to_vec();
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if matches!(
                    ch.kind(),
                    "scoped_identifier" | "identifier" | "self" | "super" | "crate"
                ) {
                    collect_path_segments(ch, bytes, &mut segs);
                }
            }
            out.push(FlatUseEntry {
                path_segs: segs,
                alias: None,
                is_wildcard: true,
            });
        }
        "scoped_use_list" => {
            let mut segs = prefix.to_vec();
            if let Some(path_node) = node.child_by_field_name("path") {
                collect_path_segments(path_node, bytes, &mut segs);
            }
            if let Some(list_node) = node.child_by_field_name("list") {
                flatten_use_tree(list_node, bytes, &segs, out);
            }
        }
        "use_list" => {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.is_named() {
                    flatten_use_tree(ch, bytes, prefix, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_path_segments(node: tree_sitter::Node<'_>, bytes: &[u8], out: &mut Vec<String>) {
    match node.kind() {
        "scoped_identifier" => {
            if let Some(p) = node.child_by_field_name("path") {
                collect_path_segments(p, bytes, out);
            }
            if let Some(n) = node.child_by_field_name("name") {
                collect_path_segments(n, bytes, out);
            }
        }
        "identifier" | "self" | "super" | "crate" => {
            if let Ok(txt) = node.utf8_text(bytes) {
                let t = txt.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
        }
        _ => {
            if let Ok(txt) = node.utf8_text(bytes) {
                for seg in txt.split("::") {
                    let t = seg.trim();
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                }
            }
        }
    }
}

fn line_start_offset(source: &str, byte_offset: usize) -> usize {
    source[..byte_offset]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0)
}
