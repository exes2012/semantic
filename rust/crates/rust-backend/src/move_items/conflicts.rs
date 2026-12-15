//! AST & import name conflict checks in the destination file before `move_items` writes.

use crate::extract_module::{is_valid_ident, TopItem};

use super::plan::format_mod_path;
use super::use_ast::collect_flat_use_entries_in_snippet;

/// Checks whether moving `selected` into `dst_existing` would create a duplicate symbol
/// declaration, conflicting `use` import (from an unrelated module), or duplicate trait `impl`.
pub(super) fn check_destination_conflicts(
    dst_existing: &str,
    dst_items: &[TopItem],
    selected: &[&TopItem],
    src_content: &str,
    src_mod_segs: Option<&[String]>,
    dst_rel: &str,
) -> Vec<String> {
    let mut conflicts = Vec::new();
    let src_mod_str = src_mod_segs.map(format_mod_path);
    let src_leaf = src_mod_segs.and_then(|s| s.last()).cloned();

    // Collect existing imported binding names in `dst` from UNRELATED modules (imports from
    // `src_mod` are stale self-imports stripped automatically rather than conflicts).
    let mut unrelated_imports: Vec<(String, usize, String)> = Vec::new();
    for ex in dst_items {
        if ex.kind != "use" {
            continue;
        }
        let stmt = dst_existing[ex.full_start_byte..ex.end_byte].trim();
        let flat = collect_flat_use_entries_in_snippet(stmt);
        for entry in flat {
            if entry.is_wildcard {
                continue;
            }
            let full_path = entry.path_segs.join("::");
            let is_from_src = src_mod_str
                .as_ref()
                .is_some_and(|sm| full_path.starts_with(&format!("{sm}::")))
                || src_leaf
                    .as_ref()
                    .is_some_and(|leaf| full_path.starts_with(&format!("super::{leaf}::")));
            if is_from_src {
                continue;
            }
            let binding = entry.binding_name();
            if is_valid_ident(&binding) {
                unrelated_imports.push((binding, ex.start_line, single_line_preview(stmt)));
            }
        }
    }

    for sel in selected {
        if sel.kind == "use" {
            continue;
        }
        if sel.kind == "impl" {
            let sel_hdr = first_signature_line(&src_content[sel.full_start_byte..sel.end_byte]);
            if sel_hdr.contains(" for ") {
                for ex in dst_items {
                    if ex.kind == "impl" && ex.is_cfg_test == sel.is_cfg_test {
                        let ex_hdr =
                            first_signature_line(&dst_existing[ex.full_start_byte..ex.end_byte]);
                        if ex_hdr == sel_hdr {
                            conflicts.push(format!(
                                "duplicate trait impl `{sel_hdr}` already exists in '{dst_rel}' at line {}",
                                ex.start_line
                            ));
                        }
                    }
                }
            }
            continue;
        }

        // Direct declaration collision
        for ex in dst_items {
            if matches!(ex.kind.as_str(), "use" | "impl") {
                continue;
            }
            if ex.is_cfg_test == sel.is_cfg_test && ex.name == sel.name {
                conflicts.push(format!(
                    "{} `{}` already defined in '{dst_rel}' at line {} (existing {})",
                    sel.kind, sel.name, ex.start_line, ex.kind
                ));
            }
        }

        // Unrelated `use` import collision (would trigger rustc E0255)
        if !sel.is_cfg_test {
            for (imp_name, imp_line, imp_stmt) in &unrelated_imports {
                if imp_name == &sel.name {
                    conflicts.push(format!(
                        "`{}` conflicts with existing import `{imp_stmt}` in '{dst_rel}' at line {imp_line}",
                        sel.name
                    ));
                }
            }
        }
    }

    conflicts
}

fn first_signature_line(block: &str) -> String {
    for line in block.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with('#') {
            continue;
        }
        return t
            .split('{')
            .next()
            .unwrap_or(t)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

fn single_line_preview(stmt: &str) -> String {
    stmt.split_whitespace().collect::<Vec<_>>().join(" ")
}
