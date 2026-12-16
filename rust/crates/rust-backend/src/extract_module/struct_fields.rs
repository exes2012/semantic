//! AST detection of outside struct-field accesses and visibility promotion for
//! accessed named and tuple struct fields.

use std::collections::{HashMap, HashSet};

use super::parse::{is_valid_ident, strip_comments_and_non_attr_strings};
use super::visibility::{
    classify_existing_visibility, find_node_visibility, push_vis_edit, resolve_target_visibility,
    TargetVisibility,
};

#[derive(Debug, Default, Clone)]
pub(crate) struct StructFieldAccess {
    pub named: HashSet<String>,
    pub tuple_indices: HashSet<usize>,
    pub tuple_all: bool,
}

impl StructFieldAccess {
    pub(crate) fn is_empty(&self) -> bool {
        self.named.is_empty() && self.tuple_indices.is_empty() && !self.tuple_all
    }
}

/// Scans outside caller code slices (with `use` declarations already stripped or ignored) for
/// struct field accesses (`foo.field`, `Struct { field }`, `Struct { field, .. }`, `Struct(...)`,
/// `foo.0`, and macro token-tree field accesses) on `moved_structs`.
///
/// `indirect_structs` lists moved structs reachable via moved functions/types referenced outside
/// (e.g. `let g = make_gain(); g.db` where `Gain` isn't spelled in the caller).
pub(crate) fn detect_accessed_struct_fields(
    caller_sources: &[&str],
    moved_structs: &HashSet<String>,
    indirect_structs: &HashSet<String>,
) -> HashMap<String, StructFieldAccess> {
    let mut by_struct: HashMap<String, StructFieldAccess> = HashMap::new();
    if moved_structs.is_empty() || caller_sources.is_empty() {
        return by_struct;
    }

    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return by_struct;
    }

    for &src in caller_sources {
        let cleaned = strip_comments_and_non_attr_strings(src);
        let mut active_structs: Vec<String> = moved_structs
            .iter()
            .filter(|s| cleaned.contains(s.as_str()) || indirect_structs.contains(*s))
            .cloned()
            .collect();
        active_structs.sort();
        active_structs.dedup();
        if active_structs.is_empty() && !cleaned.contains("impl ") {
            continue;
        }
        let Some(tree) = parser.parse(&cleaned, None) else {
            continue;
        };
        let bytes = cleaned.as_bytes();
        scan_struct_field_access_node(
            tree.root_node(),
            bytes,
            moved_structs,
            &active_structs,
            None,
            &mut by_struct,
        );
    }

    by_struct
}

fn scan_struct_field_access_node(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    moved_structs: &HashSet<String>,
    mentioned_structs: &[String],
    current_impl_struct: Option<&str>,
    out: &mut HashMap<String, StructFieldAccess>,
) {
    let kind = node.kind();
    let next_impl_struct = if kind == "impl_item" {
        node.child_by_field_name("type")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(|s| s.split('<').next().unwrap_or(s).trim().to_string())
            .filter(|s| moved_structs.contains(s))
    } else {
        None
    };
    let active_impl = next_impl_struct.as_deref().or(current_impl_struct);

    match kind {
        "struct_expression" => {
            if let Some(ty_name) = extract_last_path_ident(node.child_by_field_name("name"), bytes)
            {
                if let Some(sname) = resolve_struct_or_self(&ty_name, active_impl, moved_structs) {
                    let entry = out.entry(sname).or_default();
                    if let Some(body) = node.child_by_field_name("body") {
                        collect_struct_expr_fields(body, bytes, &mut entry.named);
                    }
                }
            }
        }
        "struct_pattern" => {
            if let Some(ty_name) = extract_last_path_ident(node.child_by_field_name("type"), bytes)
            {
                if let Some(sname) = resolve_struct_or_self(&ty_name, active_impl, moved_structs) {
                    let entry = out.entry(sname).or_default();
                    collect_struct_pattern_fields(node, bytes, &mut entry.named);
                }
            }
        }
        "tuple_struct_pattern" => {
            if let Some(ty_name) = extract_last_path_ident(node.child_by_field_name("type"), bytes)
            {
                if let Some(sname) = resolve_struct_or_self(&ty_name, active_impl, moved_structs) {
                    out.entry(sname).or_default().tuple_all = true;
                }
            }
        }
        "call_expression" => {
            if let Some(func_node) = node.child_by_field_name("function") {
                if let Some(callee) = extract_last_path_ident(Some(func_node), bytes) {
                    if let Some(sname) =
                        resolve_struct_or_self(&callee, active_impl, moved_structs)
                    {
                        out.entry(sname).or_default().tuple_all = true;
                    }
                }
            }
        }
        "field_expression" => {
            let is_method_call = node.parent().is_some_and(|p| {
                p.kind() == "call_expression"
                    && p.child_by_field_name("function")
                        .is_some_and(|f| f.id() == node.id())
            });
            if !is_method_call {
                if let Some(field_node) = node.child_by_field_name("field") {
                    if let Ok(ftxt) = field_node.utf8_text(bytes) {
                        record_field_token(
                            ftxt.trim(),
                            mentioned_structs,
                            active_impl,
                            out,
                        );
                    }
                }
            }
        }
        "macro_invocation" => {
            if let Ok(txt) = node.utf8_text(bytes) {
                scan_macro_struct_accesses(txt, moved_structs, mentioned_structs, active_impl, out);
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        scan_struct_field_access_node(
            ch,
            bytes,
            moved_structs,
            mentioned_structs,
            active_impl,
            out,
        );
    }
}

fn record_field_token(
    ftxt: &str,
    mentioned_structs: &[String],
    active_impl: Option<&str>,
    out: &mut HashMap<String, StructFieldAccess>,
) {
    if let Ok(idx) = ftxt.parse::<usize>() {
        for s in mentioned_structs {
            out.entry(s.clone()).or_default().tuple_indices.insert(idx);
        }
        if let Some(impl_s) = active_impl {
            out.entry(impl_s.to_string())
                .or_default()
                .tuple_indices
                .insert(idx);
        }
    } else if is_valid_ident(ftxt) {
        for s in mentioned_structs {
            out.entry(s.clone()).or_default().named.insert(ftxt.to_string());
        }
        if let Some(impl_s) = active_impl {
            out.entry(impl_s.to_string())
                .or_default()
                .named
                .insert(ftxt.to_string());
        }
    }
}

fn scan_macro_struct_accesses(
    macro_text: &str,
    moved_structs: &HashSet<String>,
    mentioned_structs: &[String],
    active_impl: Option<&str>,
    out: &mut HashMap<String, StructFieldAccess>,
) {
    let bytes = macro_text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'.' && (i == 0 || bytes[i - 1] != b'.') {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let start = j;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j > start {
                let tok = &macro_text[start..j];
                let mut k = j;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if !(k < bytes.len() && bytes[k] == b'(') {
                    record_field_token(tok, mentioned_structs, active_impl, out);
                }
            }
        }
        i += 1;
    }

    for s in moved_structs {
        if !macro_text.contains(s.as_str()) {
            continue;
        }
        if macro_text.contains(&format!("{s}(")) {
            out.entry(s.clone()).or_default().tuple_all = true;
        }
        for pat in [format!("{s} {{"), format!("{s}{{")] {
            let mut search_from = 0usize;
            while let Some(pos) = macro_text[search_from..].find(&pat) {
                let after_open = search_from + pos + pat.len();
                if let Some(close_rel) = macro_text[after_open..].find('}') {
                    let body = &macro_text[after_open..after_open + close_rel];
                    for part in body.split(',') {
                        let candidate = part.split(':').next().unwrap_or("").trim();
                        if is_valid_ident(candidate) {
                            out.entry(s.clone())
                                .or_default()
                                .named
                                .insert(candidate.to_string());
                        }
                    }
                }
                search_from = after_open;
            }
        }
    }
}

fn resolve_struct_or_self(
    name: &str,
    active_impl: Option<&str>,
    moved_structs: &HashSet<String>,
) -> Option<String> {
    if name == "Self" {
        return active_impl.map(ToString::to_string);
    }
    moved_structs.contains(name).then(|| name.to_string())
}

fn extract_last_path_ident(node_opt: Option<tree_sitter::Node<'_>>, bytes: &[u8]) -> Option<String> {
    let node = node_opt?;
    let txt = node.utf8_text(bytes).ok()?.trim();
    let last = txt.rsplit("::").next().unwrap_or(txt).trim();
    let bare = last.split('<').next().unwrap_or(last).trim();
    (!bare.is_empty()).then(|| bare.to_string())
}

fn collect_struct_expr_fields(
    body: tree_sitter::Node<'_>,
    bytes: &[u8],
    out: &mut HashSet<String>,
) {
    let mut cursor = body.walk();
    for ch in body.children(&mut cursor) {
        match ch.kind() {
            "field_initializer" => {
                if let Some(f) = ch.child_by_field_name("field") {
                    if let Ok(name) = f.utf8_text(bytes) {
                        out.insert(name.trim().to_string());
                    }
                }
            }
            "shorthand_field_initializer" => {
                if let Ok(name) = ch.utf8_text(bytes) {
                    let t = name.trim();
                    if is_valid_ident(t) {
                        out.insert(t.to_string());
                    }
                }
            }
            _ => {}
        }
    }
}

fn collect_struct_pattern_fields(
    pat: tree_sitter::Node<'_>,
    bytes: &[u8],
    out: &mut HashSet<String>,
) {
    let mut cursor = pat.walk();
    for ch in pat.children(&mut cursor) {
        if ch.kind() == "field_pattern" {
            if let Some(name_node) = ch.child_by_field_name("name") {
                if let Ok(name) = name_node.utf8_text(bytes) {
                    out.insert(name.trim().to_string());
                }
            } else {
                let mut fc = ch.walk();
                for sub in ch.children(&mut fc) {
                    if sub.kind() == "shorthand_field_identifier" || sub.kind() == "identifier" {
                        if let Ok(name) = sub.utf8_text(bytes) {
                            out.insert(name.trim().to_string());
                        }
                        break;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_struct_field_edits(
    struct_node: tree_sitter::Node<'_>,
    bytes: &[u8],
    struct_name: &str,
    access: &StructFieldAccess,
    field_min_needed: TargetVisibility,
    explicit: Option<TargetVisibility>,
    edits: &mut Vec<(usize, usize, String)>,
    promoted_entries: &mut Vec<(String, String)>,
    skipped_fields: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let Some(body) = struct_node.child_by_field_name("body") else {
        return;
    };
    match body.kind() {
        "field_declaration_list" => {
            let mut cursor = body.walk();
            for ch in body.children(&mut cursor) {
                if ch.kind() != "field_declaration" {
                    continue;
                }
                let Some(fname) = ch
                    .child_by_field_name("name")
                    .and_then(|n| n.utf8_text(bytes).ok())
                    .map(|s| s.trim().to_string())
                else {
                    continue;
                };
                if !access.named.contains(&fname) {
                    continue;
                }
                apply_field_vis(
                    ch,
                    bytes,
                    &format!("{struct_name}::{fname}"),
                    field_min_needed,
                    explicit,
                    edits,
                    promoted_entries,
                    skipped_fields,
                    warnings,
                );
            }
        }
        "ordered_field_declaration_list" => {
            let mut cursor = body.walk();
            let mut idx = 0usize;
            for ch in body.children(&mut cursor) {
                if ch.kind() != "ordered_field_declaration" {
                    continue;
                }
                if access.tuple_all || access.tuple_indices.contains(&idx) {
                    apply_field_vis(
                        ch,
                        bytes,
                        &format!("{struct_name}::{idx}"),
                        field_min_needed,
                        explicit,
                        edits,
                        promoted_entries,
                        skipped_fields,
                        warnings,
                    );
                }
                idx += 1;
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_field_vis(
    field_node: tree_sitter::Node<'_>,
    bytes: &[u8],
    label: &str,
    field_min_needed: TargetVisibility,
    explicit: Option<TargetVisibility>,
    edits: &mut Vec<(usize, usize, String)>,
    promoted_entries: &mut Vec<(String, String)>,
    skipped_fields: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let existing_fvis = find_node_visibility(field_node, bytes);
    let (target_opt, warn) =
        resolve_target_visibility(&existing_fvis, field_min_needed, explicit, label);
    if let Some(w) = warn {
        warnings.push(w);
    }
    if let Some(new_vis) = target_opt {
        push_vis_edit(field_node, new_vis.as_str(), edits);
        promoted_entries.push((label.to_string(), new_vis.as_str().to_string()));
    } else if explicit == Some(TargetVisibility::Private)
        && classify_existing_visibility(&existing_fvis).is_some_and(|v| field_min_needed > v)
    {
        skipped_fields.push(label.to_string());
    }
}
