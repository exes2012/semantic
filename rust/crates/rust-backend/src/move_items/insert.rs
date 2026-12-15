//! Byte-exact insertion of moved blocks and deduplicated `use` statements into source/destination files.

use std::collections::HashSet;

use crate::extract_module::{parse_top_level_rust_items, TopItem};

use super::plan::{contains_whole_word_ident, format_mod_path};
use super::refs::{compute_src_prefixes_for_file, strip_moved_imports_and_qualifiers_in_dst};

/// Builds the updated content for an ALREADY EXISTING destination file:
/// 1. Strips stale self-imports from `src_mod` and unqualifies direct calls to moved symbols;
/// 2. Copies non-duplicate `use` statements from source when `copy_imports` is enabled;
/// 3. Inserts moved blocks byte-for-byte before the first `#[cfg(test)]` block (or at EOF).
#[allow(clippy::too_many_arguments)]
pub(super) fn build_existing_destination_content(
    dst_existing: &str,
    src_content: &str,
    src_top_items: &[TopItem],
    extracted_blocks: &[&str],
    moved_name_set: &HashSet<String>,
    src_mod_segs: Option<&[String]>,
    dst_mod_segs: Option<&[String]>,
    crate_ident: Option<&str>,
    copy_imports: bool,
) -> String {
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

    if copy_imports {
        let dst_prefix_str = dst_mod_segs.map(format_mod_path).unwrap_or_default();
        let existing_use_trimmed: HashSet<String> = parse_top_level_rust_items(&dst_updated)
            .into_iter()
            .filter(|it| it.kind == "use")
            .map(|it| dst_updated[it.full_start_byte..it.end_byte].trim().to_string())
            .collect();
        let mut new_uses: Vec<String> = Vec::new();
        for it in src_top_items {
            if it.kind != "use" {
                continue;
            }
            let stmt = src_content[it.full_start_byte..it.end_byte].trim();
            if existing_use_trimmed.contains(stmt) {
                continue;
            }
            if !dst_prefix_str.is_empty() && stmt.contains(&dst_prefix_str) {
                continue;
            }
            if moved_name_set
                .iter()
                .any(|n| stmt.ends_with(&format!("::{n};")))
            {
                continue;
            }
            new_uses.push(stmt.to_string());
        }
        if !new_uses.is_empty() {
            dst_updated = insert_use_lines(&dst_updated, &new_uses, dst_line_ending);
        }
    }

    insert_blocks_into_existing_file(&dst_updated, extracted_blocks, dst_line_ending)
}

/// Builds the content of a brand-new sibling / cross-module `.rs` file.
pub(super) fn build_new_destination_content(
    src_content: &str,
    src_top_items: &[TopItem],
    extracted_blocks: &[&str],
    copy_imports: bool,
    line_ending: &str,
) -> String {
    let mut dst_content = String::new();
    if copy_imports {
        let use_stmts: Vec<&str> = src_top_items
            .iter()
            .filter(|it| it.kind == "use")
            .map(|it| &src_content[it.full_start_byte..it.end_byte])
            .collect();
        if !use_stmts.is_empty() {
            dst_content.push_str(&use_stmts.join(line_ending));
            dst_content.push_str(line_ending);
            dst_content.push_str(line_ending);
        }
    }
    let sep = format!("{line_ending}{line_ending}");
    dst_content.push_str(&extracted_blocks.join(&sep));
    dst_content.push_str(line_ending);
    dst_content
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
