//! Child `mod` declaration, macro ordering, re-export/back-import placement,
//! and compact response summary helpers for `extract_module`.

use crate::move_items::use_ast::collect_top_level_use_declarations;
use crate::semantic_edit::insert_rust_mod_declaration;

use super::parse::parse_top_level_rust_items;

pub(crate) fn format_change_summary_note(
    promoted: &[(String, String)],
    removed_imports: &[String],
    skipped_fields: &[String],
    import_fallback: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if !promoted.is_empty() {
        let items: Vec<String> = promoted
            .iter()
            .map(|(n, v)| format!("{n} -> {v}"))
            .collect();
        parts.push(format!("Visibility changed: {}.", items.join(", ")));
    }
    if !removed_imports.is_empty() {
        parts.push(format!(
            "Removed unused import(s): {}.",
            removed_imports.join(", ")
        ));
    }
    if !skipped_fields.is_empty() {
        parts.push(format!(
            "Skipped struct field(s): {}.",
            skipped_fields.join(", ")
        ));
    }
    if let Some(reason) = import_fallback {
        parts.push(format!("Import fallback (`use super::*;`): {reason}."));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {}", parts.join(" "))
    }
}

pub(crate) fn strip_top_level_uses(source: &str) -> String {
    let decls = collect_top_level_use_declarations(source);
    if decls.is_empty() {
        return source.to_string();
    }
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0usize;
    for d in decls {
        if d.full_start > cursor {
            out.push_str(&source[cursor..d.full_start]);
        }
        cursor = cursor.max(d.end);
    }
    if cursor < source.len() {
        out.push_str(&source[cursor..]);
    }
    out
}

pub(super) fn insert_lines_after_uses(
    source: &str,
    lines_to_add: &[String],
    line_ending: &str,
) -> String {
    if lines_to_add.is_empty() {
        return source.to_string();
    }
    let items = parse_top_level_rust_items(source);
    let block = lines_to_add.join(line_ending);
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

pub(super) fn register_child_mod_and_reexports(
    src_remaining: &str,
    mod_name: &str,
    is_pub: bool,
    extracted_has_macro: bool,
    extracted_uses_parent_macro: bool,
    reexport_lines: &[String],
    line_ending: &str,
) -> String {
    let mut updated = if extracted_has_macro {
        insert_macro_use_mod_decl(src_remaining, mod_name, is_pub)
    } else if extracted_uses_parent_macro {
        insert_mod_after_last_macro(src_remaining, mod_name, is_pub, line_ending)
    } else {
        insert_rust_mod_declaration(src_remaining, mod_name, is_pub)
    };

    if !reexport_lines.is_empty() {
        let needle = format!("mod {mod_name};");
        let lines: Vec<String> = updated
            .replace("\r\n", "\n")
            .lines()
            .map(ToString::to_string)
            .collect();
        let mut out_lines = Vec::with_capacity(lines.len() + reexport_lines.len());
        let mut inserted = false;
        for l in lines {
            let is_target = !inserted && l.trim().ends_with(&needle);
            out_lines.push(l);
            if is_target {
                for r in reexport_lines {
                    out_lines.push(r.clone());
                }
                inserted = true;
            }
        }
        if !inserted {
            for r in reexport_lines {
                out_lines.push(r.clone());
            }
        }
        updated = out_lines.join(line_ending);
        updated.push_str(line_ending);
    }
    updated
}

pub(super) fn insert_macro_use_mod_decl(
    parent_src: &str,
    mod_name: &str,
    is_pub: bool,
) -> String {
    let base = insert_rust_mod_declaration(parent_src, mod_name, is_pub);
    let decl = if is_pub {
        format!("pub mod {mod_name};")
    } else {
        format!("mod {mod_name};")
    };
    let line_ending = if parent_src.contains("\r\n") { "\r\n" } else { "\n" };
    let replacement = format!("#[macro_use]{line_ending}{decl}");
    if base.contains(&replacement) {
        base
    } else {
        base.replacen(&decl, &replacement, 1)
    }
}

fn insert_mod_after_last_macro(
    parent_src: &str,
    mod_name: &str,
    is_pub: bool,
    line_ending: &str,
) -> String {
    let decl = if is_pub {
        format!("pub mod {mod_name};")
    } else {
        format!("mod {mod_name};")
    };
    let items = parse_top_level_rust_items(parent_src);
    let last_macro_end = items
        .iter()
        .filter(|it| it.kind == "macro_rules")
        .map(|it| it.end_byte)
        .max();
    let Some(pos) = last_macro_end else {
        return insert_rust_mod_declaration(parent_src, mod_name, is_pub);
    };
    let mut out = String::with_capacity(parent_src.len() + decl.len() + 8);
    out.push_str(&parent_src[..pos]);
    out.push_str(line_ending);
    out.push_str(line_ending);
    out.push_str(&decl);
    out.push_str(&parent_src[pos..]);
    out
}

pub(super) fn format_reexport(prefix: &str, mod_name: &str, names: &[&str]) -> String {
    if names.len() == 1 {
        format!("{prefix} {mod_name}::{};", names[0])
    } else {
        format!("{prefix} {mod_name}::{{{}}};", names.join(", "))
    }
}
