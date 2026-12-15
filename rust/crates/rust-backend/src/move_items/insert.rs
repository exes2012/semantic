//! Byte-exact insertion of moved blocks, automatic visibility promotion for private items
//! still called by source, and minimal used-only `use` copying/pruning.

use std::collections::{HashMap, HashSet};

use crate::extract_module::{parse_top_level_rust_items, TopItem};

use super::plan::{contains_whole_word_ident, format_mod_path};
use super::refs::{compute_src_prefixes_for_file, strip_moved_imports_and_qualifiers_in_dst};
use super::use_ast::{collect_flat_use_entries_in_snippet, collect_use_declarations, FlatUseEntry};

/// Promotes a private top-level Rust item block (`fn`, `struct`, `enum`, `trait`, `type`,
/// `const`, `static`) to `vis` (e.g. `"pub(super)"` or `"pub(crate)"`) by inserting `"{vis} "`
/// right at the item keyword byte offset, preserving all leading attributes and doc comments
/// byte-for-byte.
pub(super) fn promote_item_visibility(block: &str, vis: &str) -> String {
    let mut parser = tree_sitter::Parser::new();
    let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return block.to_string();
    }
    let Some(tree) = parser.parse(block, None) else {
        return block.to_string();
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if matches!(
            child.kind(),
            "function_item"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "type_item"
                | "const_item"
                | "static_item"
        ) {
            // Skip if item already has a visibility_modifier.
            let mut ic = child.walk();
            if child
                .children(&mut ic)
                .any(|c| c.kind() == "visibility_modifier")
            {
                return block.to_string();
            }
            let pos = child.start_byte();
            let mut out = String::with_capacity(block.len() + vis.len() + 1);
            out.push_str(&block[..pos]);
            out.push_str(vis);
            out.push(' ');
            out.push_str(&block[pos..]);
            return out;
        }
    }
    block.to_string()
}

/// Filters source top-level `use` statements down to ONLY the entries actually referenced by
/// `moved_code`, avoiding `unused_imports` warnings in destination.
///
/// Returns `(formatted_use_lines, copied_binding_names)`.
pub(super) fn extract_needed_use_lines(
    src_content: &str,
    src_top_items: &[TopItem],
    moved_code: &str,
    existing_in_dst: &HashSet<String>,
    dst_prefix_str: &str,
    moved_name_set: &HashSet<String>,
) -> (Vec<String>, HashSet<String>) {
    let mut lines = Vec::new();
    let mut copied_bindings = HashSet::new();
    let mut emitted_dedup = existing_in_dst.clone();

    for it in src_top_items {
        if it.kind != "use" || it.is_cfg_test {
            continue;
        }
        let stmt = src_content[it.full_start_byte..it.end_byte].trim();
        let entries = collect_flat_use_entries_in_snippet(stmt);
        if entries.is_empty() {
            continue;
        }

        let mut needed: Vec<FlatUseEntry> = Vec::new();
        for entry in entries {
            let full = entry.path_segs.join("::");
            if !dst_prefix_str.is_empty()
                && (full == dst_prefix_str || full.starts_with(&format!("{dst_prefix_str}::")))
            {
                continue;
            }
            let leaf = entry.path_segs.last().map(String::as_str).unwrap_or("");
            if !entry.is_wildcard && moved_name_set.contains(leaf) {
                continue;
            }
            let binding = entry.binding_name();
            let is_used = entry.is_wildcard
                || entry.alias.as_deref() == Some("_")
                || (!binding.is_empty() && contains_whole_word_ident(moved_code, &binding));
            if is_used {
                if !entry.is_wildcard && entry.alias.as_deref() != Some("_") {
                    copied_bindings.insert(binding);
                }
                needed.push(entry);
            }
        }

        if needed.is_empty() {
            continue;
        }
        let attrs = leading_attr_lines(stmt);
        for line in format_grouped_use_entries(&attrs, &needed) {
            if emitted_dedup.insert(line.clone()) {
                lines.push(line);
            }
        }
    }

    (lines, copied_bindings)
}

/// Removes private `use` entries from `src_remaining` that were copied to destination AND are
/// no longer referenced anywhere in `src_remaining`'s non-`use` code body (prevents
/// `unused_imports` warnings in the source file too!).
pub(super) fn prune_unused_copied_uses_in_src(
    src_remaining: &str,
    copied_bindings: &HashSet<String>,
    line_ending: &str,
) -> String {
    if copied_bindings.is_empty() {
        return src_remaining.to_string();
    }
    let decls = collect_use_declarations(src_remaining);
    if decls.is_empty() {
        return src_remaining.to_string();
    }

    // Build non-`use` body text to check which copied bindings are still needed in `src_remaining`.
    let mut body = String::with_capacity(src_remaining.len());
    let mut cursor = 0usize;
    for d in &decls {
        if d.full_start > cursor {
            body.push_str(&src_remaining[cursor..d.full_start]);
        }
        cursor = cursor.max(d.end);
    }
    if cursor < src_remaining.len() {
        body.push_str(&src_remaining[cursor..]);
    }

    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for d in &decls {
        // Never prune `pub use` / `pub(crate) use` re-exports!
        if !d.vis_prefix.is_empty() {
            continue;
        }
        let mut kept = Vec::new();
        let mut pruned_any = false;
        for entry in &d.entries {
            let binding = entry.binding_name();
            let should_prune = !entry.is_wildcard
                && entry.alias.as_deref() != Some("_")
                && copied_bindings.contains(&binding)
                && !contains_whole_word_ident(&body, &binding);
            if should_prune {
                pruned_any = true;
            } else {
                kept.push(entry.clone());
            }
        }
        if pruned_any {
            let repl = if kept.is_empty() {
                String::new()
            } else {
                format_grouped_use_entries(&d.attrs_prefix, &kept)
                    .into_iter()
                    .map(|l| format!("{}{l}", d.indent))
                    .collect::<Vec<_>>()
                    .join(line_ending)
            };
            edits.push((d.full_start, d.end, repl));
        }
    }

    if edits.is_empty() {
        return src_remaining.to_string();
    }

    let mut out = String::with_capacity(src_remaining.len());
    let mut pos = 0usize;
    for (s, e, repl) in edits {
        if s > pos {
            out.push_str(&src_remaining[pos..s]);
        }
        if repl.is_empty() {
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
    out
}

/// Builds the updated content for an ALREADY EXISTING destination file.
/// Returns `(dst_updated, copied_binding_names)`.
#[allow(clippy::too_many_arguments)]
pub(super) fn build_existing_destination_content(
    dst_existing: &str,
    src_content: &str,
    src_top_items: &[TopItem],
    moved_blocks: &[String],
    moved_name_set: &HashSet<String>,
    src_mod_segs: Option<&[String]>,
    dst_mod_segs: Option<&[String]>,
    crate_ident: Option<&str>,
    copy_imports: bool,
) -> (String, HashSet<String>) {
    let dst_line_ending = if dst_existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut dst_updated = dst_existing.to_string();
    if let (Some(sm), Some(dm)) = (src_mod_segs, dst_mod_segs) {
        if !moved_name_set.is_empty() {
            let prefixes = compute_src_prefixes_for_file(sm, dm, Some(dm), crate_ident, false);
            for (src_pref, _) in &prefixes {
                dst_updated = strip_moved_imports_and_qualifiers_in_dst(
                    &dst_updated,
                    src_pref,
                    moved_name_set,
                    dst_line_ending,
                );
            }
        }
    }

    let mut copied_bindings = HashSet::new();
    if copy_imports {
        let dst_prefix_str = dst_mod_segs.map(format_mod_path).unwrap_or_default();
        let existing_use_trimmed: HashSet<String> = parse_top_level_rust_items(&dst_updated)
            .into_iter()
            .filter(|it| it.kind == "use")
            .map(|it| dst_updated[it.full_start_byte..it.end_byte].trim().to_string())
            .collect();
        let joined_moved = moved_blocks.join("\n");
        let (new_uses, bindings) = extract_needed_use_lines(
            src_content,
            src_top_items,
            &joined_moved,
            &existing_use_trimmed,
            &dst_prefix_str,
            moved_name_set,
        );
        copied_bindings = bindings;
        if !new_uses.is_empty() {
            dst_updated = insert_use_lines(&dst_updated, &new_uses, dst_line_ending);
        }
    }

    let refs: Vec<&str> = moved_blocks.iter().map(String::as_str).collect();
    (
        insert_blocks_into_existing_file(&dst_updated, &refs, dst_line_ending),
        copied_bindings,
    )
}

/// Builds the content of a brand-new sibling / cross-module `.rs` file copying ONLY used imports.
/// Returns `(dst_content, copied_binding_names)`.
pub(super) fn build_new_destination_content(
    src_content: &str,
    src_top_items: &[TopItem],
    moved_blocks: &[String],
    moved_name_set: &HashSet<String>,
    dst_mod_segs: Option<&[String]>,
    copy_imports: bool,
    line_ending: &str,
) -> (String, HashSet<String>) {
    let mut dst_content = String::new();
    let mut copied_bindings = HashSet::new();
    if copy_imports {
        let dst_prefix_str = dst_mod_segs.map(format_mod_path).unwrap_or_default();
        let joined_moved = moved_blocks.join("\n");
        let (use_lines, bindings) = extract_needed_use_lines(
            src_content,
            src_top_items,
            &joined_moved,
            &HashSet::new(),
            &dst_prefix_str,
            moved_name_set,
        );
        copied_bindings = bindings;
        if !use_lines.is_empty() {
            dst_content.push_str(&use_lines.join(line_ending));
            dst_content.push_str(line_ending);
            dst_content.push_str(line_ending);
        }
    }
    let sep = format!("{line_ending}{line_ending}");
    dst_content.push_str(&moved_blocks.join(&sep));
    dst_content.push_str(line_ending);
    (dst_content, copied_bindings)
}

/// Adds `pub use` re-exports (when `re_export == true`) OR private `use` imports (when
/// remaining source code still references moved symbols) into `src_remaining`.
pub(super) fn add_source_back_imports(
    src_remaining: &str,
    selected: &[&TopItem],
    moved_symbol_names: &[String],
    dst_mod_segs: Option<&[String]>,
    re_export: bool,
    line_ending: &str,
) -> String {
    let Some(dm) = dst_mod_segs else {
        return src_remaining.to_string();
    };
    if moved_symbol_names.is_empty() {
        return src_remaining.to_string();
    }
    let dst_mod_path = format_mod_path(dm);

    if re_export {
        let mut pub_names: Vec<&str> = Vec::new();
        let mut crate_names: Vec<&str> = Vec::new();
        let mut super_names: Vec<&str> = Vec::new();
        for it in selected {
            if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "use") {
                continue;
            }
            if it.visibility == "pub" {
                pub_names.push(&it.name);
            } else if it.visibility.starts_with("pub(crate)") {
                crate_names.push(&it.name);
            } else if it.visibility.starts_with("pub(super)") {
                super_names.push(&it.name);
            }
        }
        let mut lines_to_add = Vec::new();
        if !pub_names.is_empty() {
            lines_to_add.push(format_use_group("pub use", &dst_mod_path, &pub_names));
        }
        if !crate_names.is_empty() {
            lines_to_add.push(format_use_group("pub(crate) use", &dst_mod_path, &crate_names));
        }
        if !super_names.is_empty() {
            lines_to_add.push(format_use_group("pub(super) use", &dst_mod_path, &super_names));
        }
        if !lines_to_add.is_empty() {
            return insert_use_lines(src_remaining, &lines_to_add, line_ending);
        }
        return src_remaining.to_string();
    }

    let still_used: Vec<&str> = moved_symbol_names
        .iter()
        .filter(|name| contains_whole_word_ident(src_remaining, name))
        .map(String::as_str)
        .collect();
    if still_used.is_empty() {
        return src_remaining.to_string();
    }
    let import_line = format_use_group("use", &dst_mod_path, &still_used);
    insert_use_lines(src_remaining, &[import_line], line_ending)
}

pub(super) fn format_use_group(prefix: &str, mod_path: &str, names: &[&str]) -> String {
    if names.len() == 1 {
        format!("{prefix} {mod_path}::{};", names[0])
    } else {
        format!("{prefix} {mod_path}::{{{}}};", names.join(", "))
    }
}

/// Inserts `use_lines` cleanly after the last top-level `use` statement (or after inner `//!` docs).
pub(super) fn insert_use_lines(source: &str, use_lines: &[String], line_ending: &str) -> String {
    if use_lines.is_empty() {
        return source.to_string();
    }
    let items = parse_top_level_rust_items(source);
    let block = use_lines.join(line_ending);
    if let Some(last_use) = items.iter().rev().find(|it| it.kind == "use") {
        let insert_at = last_use.end_byte;
        let mut out = String::with_capacity(source.len() + block.len() + 4);
        out.push_str(&source[..insert_at]);
        out.push_str(line_ending);
        out.push_str(&block);
        out.push_str(&source[insert_at..]);
        return out;
    }

    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//!") || t.starts_with("#![") {
            offset += line.len();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(source.len() + block.len() + 8);
    out.push_str(&source[..offset]);
    out.push_str(&block);
    out.push_str(line_ending);
    out.push_str(line_ending);
    out.push_str(&source[offset..]);
    out
}

/// Inserts moved item blocks byte-for-byte before the first `#[cfg(test)]` top-level block
/// in `dst_existing` (or at the end of the file when no `#[cfg(test)]` block exists).
pub(super) fn insert_blocks_into_existing_file(
    dst_existing: &str,
    blocks: &[&str],
    line_ending: &str,
) -> String {
    let sep = format!("{line_ending}{line_ending}");
    let joined_blocks = blocks.join(&sep);

    let items = parse_top_level_rust_items(dst_existing);
    if let Some(first_test) = items.iter().find(|it| it.is_cfg_test) {
        let before = dst_existing[..first_test.full_start_byte].trim_end();
        let after = &dst_existing[first_test.full_start_byte..];
        let mut out = String::with_capacity(dst_existing.len() + joined_blocks.len() + 8);
        if !before.is_empty() {
            out.push_str(before);
            out.push_str(&sep);
        }
        out.push_str(&joined_blocks);
        out.push_str(&sep);
        out.push_str(after);
        return out;
    }

    let trimmed = dst_existing.trim_end();
    let mut out = String::with_capacity(dst_existing.len() + joined_blocks.len() + 8);
    if !trimmed.is_empty() {
        out.push_str(trimmed);
        out.push_str(&sep);
    }
    out.push_str(&joined_blocks);
    out.push_str(line_ending);
    out
}

fn leading_attr_lines(stmt: &str) -> String {
    let mut attrs = String::new();
    for line in stmt.lines() {
        let t = line.trim();
        if t.starts_with("#[") {
            attrs.push_str(t);
            attrs.push('\n');
        } else {
            break;
        }
    }
    attrs
}

fn format_grouped_use_entries(attrs_prefix: &str, entries: &[FlatUseEntry]) -> Vec<String> {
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
