//! Precise import extraction, path relocation (`super`/`self`/local `mod`),
//! and unused `use` pruning shared by `extract_module` and `move_items`.

use std::collections::{HashMap, HashSet};

use crate::move_items::plan::format_mod_path;
use crate::move_items::use_ast::{
    collect_flat_use_entries_in_snippet, collect_top_level_use_declarations, FlatUseEntry,
    UseDeclSpan,
};

use super::parse::{
    collapse_excess_blank_lines, contains_code_ident, strip_comments_and_non_attr_strings,
};
use super::TopItem;

pub(crate) struct ImportPlanResult {
    pub use_lines: Vec<String>,
    pub used_by_moved_bindings: HashSet<String>,
    pub fallback_reason: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn extract_needed_imports(
    src_content: &str,
    src_has_parse_error: bool,
    src_top_items: &[TopItem],
    remaining_items: &[&TopItem],
    selected: &[&TopItem],
    moved_blocks: &[String],
    moved_name_set: &HashSet<String>,
    src_mod_segs: Option<&[String]>,
    dst_mod_segs: Option<&[String]>,
    dst_stem: Option<&str>,
    is_child_extract: bool,
    existing_in_dst: &HashSet<String>,
    line_ending: &str,
) -> ImportPlanResult {
    let mut prod_parts = Vec::new();
    let mut test_parts = Vec::new();
    let mut moved_mods = HashSet::new();
    for (it, blk) in selected.iter().zip(moved_blocks.iter()) {
        if it.kind == "mod" && !it.is_cfg_test {
            moved_mods.insert(it.name.clone());
        }
        if it.is_cfg_test {
            test_parts.push(blk.as_str());
        } else {
            prod_parts.push(blk.as_str());
        }
    }
    let prod_joined = prod_parts.join("\n");
    let test_joined = test_parts.join("\n");
    let prod_cleaned = strip_comments_and_non_attr_strings(&prod_joined);
    let test_cleaned = strip_comments_and_non_attr_strings(&test_joined);
    let has_test_moved = !test_parts.is_empty();

    let src_cleaned_full = strip_comments_and_non_attr_strings(src_content);
    let has_include_macro = src_cleaned_full.contains("include!(");

    if is_child_extract {
        if src_has_parse_error {
            return ImportPlanResult {
                use_lines: vec!["use super::*;".to_string()],
                used_by_moved_bindings: HashSet::new(),
                fallback_reason: Some(
                    "source file has syntax parse errors; kept `use super::*;` fallback"
                        .to_string(),
                ),
            };
        }
        if has_include_macro {
            return ImportPlanResult {
                use_lines: vec!["use super::*;".to_string()],
                used_by_moved_bindings: HashSet::new(),
                fallback_reason: Some(
                    "source file uses `include!(...)`; kept `use super::*;` fallback".to_string(),
                ),
            };
        }
    }

    let src_local_mods: HashSet<String> = src_top_items
        .iter()
        .filter(|it| it.kind == "mod" && !it.is_cfg_test)
        .map(|it| it.name.clone())
        .collect();
    let dst_prefix_str = dst_mod_segs.map(format_mod_path).unwrap_or_default();

    let mut use_lines = Vec::new();
    let mut copied_bindings = HashSet::new();
    let mut used_by_moved_bindings = HashSet::new();
    let mut emitted_dedup = existing_in_dst.clone();

    for it in src_top_items {
        if it.kind != "use" {
            continue;
        }
        if it.is_cfg_test && !has_test_moved {
            continue;
        }
        let stmt = src_content[it.full_start_byte..it.end_byte].trim();
        let entries = collect_flat_use_entries_in_snippet(stmt);
        if entries.is_empty() {
            continue;
        }

        let mut prod_needed: Vec<FlatUseEntry> = Vec::new();
        let mut test_only_needed: Vec<FlatUseEntry> = Vec::new();

        for entry in entries {
            let binding = entry.binding_name();
            let is_wildcard_or_anon = entry.is_wildcard || entry.alias.as_deref() == Some("_");

            let (used_in_prod, used_in_test) = if is_wildcard_or_anon {
                (!it.is_cfg_test && !prod_parts.is_empty(), has_test_moved)
            } else if binding.is_empty() {
                (false, false)
            } else {
                let p = !it.is_cfg_test && contains_code_ident(&prod_cleaned, &binding);
                let t = has_test_moved && contains_code_ident(&test_cleaned, &binding);
                (p, t)
            };

            if !used_in_prod && !used_in_test {
                continue;
            }
            if !is_wildcard_or_anon {
                used_by_moved_bindings.insert(binding.clone());
            }

            let leaf = entry.path_segs.last().map(String::as_str).unwrap_or("");
            if !entry.is_wildcard && moved_name_set.contains(leaf) {
                continue;
            }
            let full = entry.path_segs.join("::");
            if !dst_prefix_str.is_empty()
                && (full == dst_prefix_str || full.starts_with(&format!("{dst_prefix_str}::")))
            {
                continue;
            }

            let Some(relocated) = relocate_use_entry(
                &entry,
                src_mod_segs,
                dst_mod_segs,
                dst_stem,
                is_child_extract,
                &src_local_mods,
                &moved_mods,
            ) else {
                continue;
            };

            if !is_wildcard_or_anon {
                copied_bindings.insert(binding);
            }
            if used_in_prod {
                prod_needed.push(relocated);
            } else {
                test_only_needed.push(relocated);
            }
        }

        let attrs = leading_attr_lines(stmt, line_ending);
        for line in format_grouped_use_entries(&attrs, &prod_needed) {
            if emitted_dedup.insert(line.clone()) {
                use_lines.push(line);
            }
        }
        if !test_only_needed.is_empty() {
            let test_attrs = if attrs.contains("#[cfg") {
                attrs
            } else {
                format!("#[cfg(test)]{line_ending}{attrs}")
            };
            for line in format_grouped_use_entries(&test_attrs, &test_only_needed) {
                if emitted_dedup.insert(line.clone()) {
                    use_lines.push(line);
                }
            }
        }
    }

    // Import remaining items from source when moved code references them directly.
    let mut super_prod: Vec<FlatUseEntry> = Vec::new();
    let mut super_test: Vec<FlatUseEntry> = Vec::new();
    let macro_referenced_names = collect_macro_body_ident_hints(
        src_content,
        remaining_items,
        &prod_cleaned,
        &test_cleaned,
    );

    for rem in remaining_items {
        if rem.is_cfg_test || matches!(rem.kind.as_str(), "use" | "impl" | "macro_rules") {
            continue;
        }
        if dst_stem.is_some_and(|s| s == rem.name) {
            continue;
        }
        if copied_bindings.contains(&rem.name) {
            continue;
        }
        // In non-child moves, only import items that are visible outside source.
        if !is_child_extract && rem.visibility.is_empty() {
            continue;
        }
        let in_prod = contains_code_ident(&prod_cleaned, &rem.name)
            || macro_referenced_names.0.contains(&rem.name);
        let in_test = has_test_moved
            && (contains_code_ident(&test_cleaned, &rem.name)
                || macro_referenced_names.1.contains(&rem.name));
        if !in_prod && !in_test {
            continue;
        }

        let mut path_segs = if is_child_extract {
            vec!["super".to_string()]
        } else if let Some(sm) = src_mod_segs {
            if sm.is_empty() {
                vec!["crate".to_string()]
            } else {
                let mut segs = vec!["crate".to_string()];
                segs.extend_from_slice(sm);
                segs
            }
        } else {
            continue;
        };
        path_segs.push(rem.name.clone());
        let entry = FlatUseEntry {
            path_segs,
            alias: None,
            is_wildcard: false,
        };
        if in_prod {
            super_prod.push(entry);
        } else {
            super_test.push(entry);
        }
        copied_bindings.insert(rem.name.clone());
    }

    for line in format_grouped_use_entries("", &super_prod) {
        if emitted_dedup.insert(line.clone()) {
            use_lines.push(line);
        }
    }
    if !super_test.is_empty() {
        let cfg = format!("#[cfg(test)]{line_ending}");
        for line in format_grouped_use_entries(&cfg, &super_test) {
            if emitted_dedup.insert(line.clone()) {
                use_lines.push(line);
            }
        }
    }

    ImportPlanResult {
        use_lines,
        used_by_moved_bindings,
        fallback_reason: None,
    }
}

fn collect_macro_body_ident_hints(
    src_content: &str,
    remaining_items: &[&TopItem],
    prod_cleaned: &str,
    test_cleaned: &str,
) -> (HashSet<String>, HashSet<String>) {
    let mut prod_hits = HashSet::new();
    let mut test_hits = HashSet::new();
    for m in remaining_items {
        if m.kind != "macro_rules" {
            continue;
        }
        let call = format!("{}!", m.name);
        let in_prod = prod_cleaned.contains(&call);
        let in_test = test_cleaned.contains(&call);
        if !in_prod && !in_test {
            continue;
        }
        let macro_body =
            strip_comments_and_non_attr_strings(&src_content[m.full_start_byte..m.end_byte]);
        for other in remaining_items {
            if other.is_cfg_test
                || matches!(other.kind.as_str(), "use" | "impl" | "macro_rules")
            {
                continue;
            }
            if contains_code_ident(&macro_body, &other.name) {
                if in_prod {
                    prod_hits.insert(other.name.clone());
                } else if in_test {
                    test_hits.insert(other.name.clone());
                }
            }
        }
    }
    (prod_hits, test_hits)
}

fn relocate_use_entry(
    entry: &FlatUseEntry,
    src_mod_segs: Option<&[String]>,
    dst_mod_segs: Option<&[String]>,
    dst_stem: Option<&str>,
    is_child_extract: bool,
    src_local_mods: &HashSet<String>,
    moved_mods: &HashSet<String>,
) -> Option<FlatUseEntry> {
    let Some(first) = entry.path_segs.first().map(String::as_str) else {
        return Some(entry.clone());
    };

    let mut new_segs = entry.path_segs.clone();

    match first {
        "self" => {
            if new_segs.len() >= 2 {
                let second = &new_segs[1];
                if moved_mods.contains(second) {
                    new_segs = new_segs[1..].to_vec();
                } else if is_child_extract && dst_stem.is_some_and(|ds| ds == second) {
                    if entry.is_wildcard || new_segs.len() <= 2 {
                        return None;
                    }
                    new_segs = new_segs[2..].to_vec();
                } else if is_child_extract {
                    new_segs[0] = "super".to_string();
                } else if let Some(sm) = src_mod_segs {
                    let mut segs = vec!["crate".to_string()];
                    segs.extend_from_slice(sm);
                    segs.extend_from_slice(&new_segs[1..]);
                    new_segs = segs;
                }
            }
        }
        "super" => {
            let k = new_segs.iter().take_while(|s| *s == "super").count();
            if let (Some(sm), Some(dm)) = (src_mod_segs, dst_mod_segs) {
                if sm.len() >= k {
                    let mut abs: Vec<String> = sm[..sm.len() - k].to_vec();
                    abs.extend_from_slice(&new_segs[k..]);
                    if abs.len() >= dm.len() && abs[..dm.len()] == *dm {
                        let rest = &abs[dm.len()..];
                        if rest.is_empty() || (!entry.is_wildcard && rest.len() == 1) {
                            return None;
                        }
                        new_segs = rest.to_vec();
                    } else if is_child_extract
                        && dm.len() == sm.len() + 1
                        && dm[..sm.len()] == *sm
                    {
                        new_segs.insert(0, "super".to_string());
                    } else if !sm.is_empty()
                        && dm.len() == sm.len()
                        && sm[..sm.len() - 1] == dm[..dm.len() - 1]
                    {
                        // Sibling move under exact same parent: `super::...` still resolves identically.
                    } else {
                        let mut segs = vec!["crate".to_string()];
                        segs.extend(abs);
                        new_segs = segs;
                    }
                }
            } else if is_child_extract {
                new_segs.insert(0, "super".to_string());
            }
        }
        other if src_local_mods.contains(other) => {
            if moved_mods.contains(other) {
                // Moved submodule lives inside `dst` now.
            } else if is_child_extract && dst_stem.is_some_and(|ds| ds == other) {
                if entry.is_wildcard || new_segs.len() <= 1 {
                    return None;
                }
                new_segs = new_segs[1..].to_vec();
            } else if is_child_extract {
                new_segs.insert(0, "super".to_string());
            } else if let Some(sm) = src_mod_segs {
                let same_parent = !sm.is_empty()
                    && dst_mod_segs.is_some_and(|dm| {
                        dm.len() == sm.len() && sm[..sm.len() - 1] == dm[..dm.len() - 1]
                    });
                if same_parent {
                    new_segs.insert(0, "super".to_string());
                } else {
                    let mut segs = vec!["crate".to_string()];
                    segs.extend_from_slice(sm);
                    segs.extend(new_segs);
                    new_segs = segs;
                }
            }
        }
        _ => {}
    }

    Some(FlatUseEntry {
        path_segs: new_segs,
        alias: entry.alias.clone(),
        is_wildcard: entry.is_wildcard,
    })
}

/// Removes top-level non-public `use` entries from `src_remaining` that were used by moved
/// items and are no longer referenced anywhere in `src_remaining`'s non-`use` code body.
///
/// Preserves `pub use` / `pub(crate) use` / `pub(super) use` re-exports, wildcards, `as _`,
/// `#[allow(unused...)]`, and unrelated `#[cfg]`-gated imports.
///
/// Returns `(pruned_source, removed_import_paths)`.
pub(crate) fn prune_unused_uses_in_src(
    src_remaining: &str,
    used_by_moved_bindings: &HashSet<String>,
    line_ending: &str,
) -> (String, Vec<String>) {
    if used_by_moved_bindings.is_empty() {
        return (src_remaining.to_string(), Vec::new());
    }
    let decls = collect_top_level_use_declarations(src_remaining);
    if decls.is_empty() {
        return (src_remaining.to_string(), Vec::new());
    }

    // Include `pub use` / `pub(...) use` statements in `body` so private `use` bindings
    // re-exported via `pub use Alias;` stay alive.
    let mut body = String::with_capacity(src_remaining.len());
    let mut cursor = 0usize;
    for d in &decls {
        if d.full_start > cursor {
            body.push_str(&src_remaining[cursor..d.full_start]);
        }
        if !d.vis_prefix.is_empty() {
            body.push_str(&src_remaining[d.full_start..d.end]);
        }
        cursor = cursor.max(d.end);
    }
    if cursor < src_remaining.len() {
        body.push_str(&src_remaining[cursor..]);
    }
    let body_clean = strip_comments_and_non_attr_strings(&body);

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    let mut removed_imports: Vec<String> = Vec::new();
    for d in &decls {
        if !d.vis_prefix.is_empty() {
            continue;
        }
        if d.attrs_prefix.contains("#[allow(unused") {
            continue;
        }
        let mut kept = Vec::new();
        let mut pruned_any = false;
        for entry in &d.entries {
            let binding = entry.binding_name();
            let should_prune = !entry.is_wildcard
                && entry.alias.as_deref() != Some("_")
                && used_by_moved_bindings.contains(&binding)
                && !contains_code_ident(&body_clean, &binding);
            if should_prune {
                pruned_any = true;
                removed_imports.push(entry.format_path());
            } else {
                kept.push(entry.clone());
            }
        }
        if pruned_any {
            let repl = if kept.is_empty() {
                String::new()
            } else {
                format_indented_use_entries(d, &kept, line_ending)
            };
            edits.push((d.full_start, d.end, repl));
        }
    }

    if edits.is_empty() {
        return (src_remaining.to_string(), Vec::new());
    }

    let mut out = String::with_capacity(src_remaining.len());
    let mut pos = 0usize;
    let mut removed_at_top = false;
    for (idx, (s, e, repl)) in edits.into_iter().enumerate() {
        if s > pos {
            out.push_str(&src_remaining[pos..s]);
        }
        if repl.is_empty() {
            if idx == 0 && out.trim().is_empty() {
                removed_at_top = true;
            }
            let mut next = e;
            if src_remaining[next..].starts_with("\r\n") {
                next += 2;
            } else if src_remaining[next..].starts_with('\n') {
                next += 1;
            }
            pos = next;
        } else {
            out.push_str(&repl);
            pos = e;
        }
    }
    if pos < src_remaining.len() {
        out.push_str(&src_remaining[pos..]);
    }

    if removed_at_top {
        out = out.trim_start_matches(['\r', '\n']).to_string();
    }
    out = collapse_excess_blank_lines(&out, line_ending);
    (out, removed_imports)
}

fn format_indented_use_entries(
    decl: &UseDeclSpan,
    entries: &[FlatUseEntry],
    line_ending: &str,
) -> String {
    let mut lines: Vec<String> = Vec::new();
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
                lines.push(format!(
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
            lines.push(format!(
                "{}{}{}use {}::{{{}}};",
                decl.attrs_prefix,
                decl.indent,
                decl.vis_prefix,
                pref.join("::"),
                leaves.join(", ")
            ));
        }
    }
    lines.join(line_ending)
}

fn leading_attr_lines(stmt: &str, line_ending: &str) -> String {
    let mut attrs = String::new();
    for line in stmt.lines() {
        let t = line.trim();
        if t.starts_with("#[") {
            attrs.push_str(t);
            attrs.push_str(line_ending);
        } else {
            break;
        }
    }
    attrs
}

pub(crate) fn format_grouped_use_entries(
    attrs_prefix: &str,
    entries: &[FlatUseEntry],
) -> Vec<String> {
    if entries.is_empty() {
        return Vec::new();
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
    let mut out = Vec::new();
    for pref in order {
        let group = &by_prefix[&pref];
        if group.len() == 1 || pref.is_empty() {
            for e in group {
                out.push(format!("{attrs_prefix}use {};", e.format_path()));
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
            out.push(format!(
                "{attrs_prefix}use {}::{{{}}};",
                pref.join("::"),
                leaves.join(", ")
            ));
        }
    }
    out
}

/// Computes `use <dst_prefix>::...;` back-import lines for remaining code in `src_stripped`,
/// distinguishing prod vs `#[cfg(test)]`-only references so `--lib` never gets `unused_imports`.
pub(crate) fn compute_src_back_import_lines(
    src_stripped: &str,
    selected: &[&TopItem],
    dst_mod_prefix: &str,
    re_export: bool,
    already_exported_names: &HashSet<String>,
    line_ending: &str,
) -> Vec<String> {
    let mut prod_parts = Vec::new();
    let mut test_parts = Vec::new();
    let stripped_items = super::parse::parse_top_level_rust_items(src_stripped);
    for it in &stripped_items {
        if it.kind == "use" {
            continue;
        }
        let slice = &src_stripped[it.full_start_byte..it.end_byte];
        if it.is_cfg_test {
            test_parts.push(slice);
        } else {
            prod_parts.push(slice);
        }
    }
    let prod_cleaned = strip_comments_and_non_attr_strings(&prod_parts.join("\n"));
    let test_cleaned = strip_comments_and_non_attr_strings(&test_parts.join("\n"));

    let mut prod_needed: Vec<&str> = Vec::new();
    let mut test_needed: Vec<&str> = Vec::new();

    for it in selected {
        if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "use" | "macro_rules") {
            continue;
        }
        if re_export && already_exported_names.contains(&it.name) {
            continue;
        }
        let used_prod = contains_code_ident(&prod_cleaned, &it.name);
        let used_test = !used_prod && contains_code_ident(&test_cleaned, &it.name);
        if used_prod {
            prod_needed.push(&it.name);
        } else if used_test {
            test_needed.push(&it.name);
        }
    }

    let mut lines = Vec::new();
    if !prod_needed.is_empty() {
        lines.push(format_use_stmt("use", dst_mod_prefix, &prod_needed));
    }
    if !test_needed.is_empty() {
        lines.push(format!(
            "#[cfg(test)]{line_ending}{}",
            format_use_stmt("use", dst_mod_prefix, &test_needed)
        ));
    }
    lines
}

pub(crate) fn format_use_stmt(prefix: &str, mod_path: &str, names: &[&str]) -> String {
    if names.len() == 1 {
        format!("{prefix} {mod_path}::{};", names[0])
    } else {
        format!("{prefix} {mod_path}::{{{}}};", names.join(", "))
    }
}
