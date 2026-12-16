//! Tree-sitter parsing, selection, relation classification, and comment-safe
//! identifier scanning for `extract_module` and `move_items`.

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::move_items::plan::is_ident_byte;

use super::{ExtractRelation, TopItem};

pub(crate) fn parse_top_level_rust_items(source: &str) -> Vec<TopItem> {
    parse_top_level_rust_items_with_status(source).0
}

pub(crate) fn parse_top_level_rust_items_with_status(source: &str) -> (Vec<TopItem>, bool) {
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return (Vec::new(), true);
    }
    let Some(tree) = parser.parse(source, None) else {
        return (Vec::new(), true);
    };
    let root = tree.root_node();
    let has_error = root.has_error();
    let bytes = source.as_bytes();
    let mut cursor = root.walk();
    let children: Vec<tree_sitter::Node<'_>> = root.children(&mut cursor).collect();

    let mut out = Vec::new();
    let mut pending_trivia_start: Option<usize> = None;
    let mut prev_trivia_end: Option<usize> = None;
    let mut pending_cfg_test = false;

    for child in children {
        let kind = child.kind();
        // Keep file-level inner attributes `#![...]` and inner docs `//!` / `/*!` out of item trivia.
        if kind == "inner_attribute_item" {
            pending_trivia_start = None;
            prev_trivia_end = None;
            pending_cfg_test = false;
            continue;
        }
        if kind == "line_comment" || kind == "block_comment" {
            let txt = child.utf8_text(bytes).unwrap_or("");
            if txt.starts_with("//!") || txt.starts_with("/*!") {
                pending_trivia_start = None;
                prev_trivia_end = None;
                pending_cfg_test = false;
                continue;
            }
            if let Some(prev_end) = prev_trivia_end {
                if has_blank_line_between(&source[prev_end..child.start_byte()]) {
                    pending_trivia_start = Some(child.start_byte());
                    pending_cfg_test = false;
                }
            } else {
                pending_trivia_start = Some(child.start_byte());
            }
            prev_trivia_end = Some(child.end_byte());
            continue;
        }
        if kind == "attribute_item" {
            let txt = child.utf8_text(bytes).unwrap_or("");
            let compact: String = txt.chars().filter(|c| !c.is_whitespace()).collect();
            let is_ct = compact.contains("cfg(test)")
                || compact.contains("cfg(all(test,")
                || compact.contains(",test))");
            if let Some(prev_end) = prev_trivia_end {
                if has_blank_line_between(&source[prev_end..child.start_byte()]) {
                    pending_trivia_start = Some(child.start_byte());
                    pending_cfg_test = is_ct;
                } else {
                    pending_cfg_test |= is_ct;
                }
            } else {
                pending_trivia_start = Some(child.start_byte());
                pending_cfg_test = is_ct;
            }
            prev_trivia_end = Some(child.end_byte());
            continue;
        }

        let trivia_start = match (pending_trivia_start.take(), prev_trivia_end.take()) {
            (Some(ts), Some(pe)) if !has_blank_line_between(&source[pe..child.start_byte()]) => ts,
            _ => {
                pending_cfg_test = false;
                child.start_byte()
            }
        };
        let is_cfg_test = std::mem::take(&mut pending_cfg_test);

        let Some((norm_kind, name, impl_target_type)) = extract_item_identity(child, bytes) else {
            continue;
        };
        let visibility = extract_visibility(child, bytes);
        let start_line = byte_to_line_1based(source, trivia_start);
        let end_line = child.end_position().row + 1;
        out.push(TopItem {
            kind: norm_kind,
            name,
            impl_target_type,
            visibility,
            is_cfg_test,
            full_start_byte: trivia_start,
            end_byte: child.end_byte(),
            start_line,
            end_line,
        });
    }
    (out, has_error)
}

fn extract_item_identity(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
) -> Option<(String, String, Option<String>)> {
    let kind = node.kind();
    let norm = match kind {
        "function_item" => "fn",
        "struct_item" => "struct",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "impl_item" => "impl",
        "const_item" => "const",
        "static_item" => "static",
        "type_item" => "type",
        "mod_item" => "mod",
        "macro_definition" => "macro_rules",
        "use_declaration" => "use",
        _ => return None,
    };

    if norm == "use" {
        let raw = node.utf8_text(bytes).unwrap_or("").trim().to_string();
        return Some(("use".to_string(), raw, None));
    }
    if norm == "impl" {
        let ty = node
            .child_by_field_name("type")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(|s| s.split('<').next().unwrap_or(s).trim().to_string());
        let tr = node
            .child_by_field_name("trait")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(|s| s.trim().to_string());
        let name = match (tr, ty.as_deref()) {
            (Some(t), Some(target)) => format!("impl {t} for {target}"),
            (None, Some(target)) => format!("impl {target}"),
            _ => "impl".to_string(),
        };
        return Some(("impl".to_string(), name, ty));
    }

    let name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(bytes).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    Some((norm.to_string(), name, None))
}

fn extract_visibility(node: tree_sitter::Node<'_>, bytes: &[u8]) -> String {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "visibility_modifier" {
            return ch.utf8_text(bytes).unwrap_or("").trim().to_string();
        }
    }
    String::new()
}

pub(crate) fn select_items(
    items: &[TopItem],
    wanted_names: &[String],
    wanted_ranges: &[(usize, usize)],
) -> Result<Vec<usize>, String> {
    let mut selected = Vec::new();
    let mut missing_names = Vec::new();

    for name in wanted_names {
        let q = name.trim();
        let q_lower = q.to_ascii_lowercase();
        let mut matched_any = false;
        for (idx, it) in items.iter().enumerate() {
            if it.kind == "use" {
                continue;
            }
            let exact = it.name == q || it.name.to_ascii_lowercase() == q_lower;
            let impl_match = it.kind == "impl"
                && q_lower.starts_with("impl ")
                && it.name.to_ascii_lowercase() == q_lower;
            if exact || impl_match {
                if !selected.contains(&idx) {
                    selected.push(idx);
                }
                matched_any = true;
            }
        }
        if !matched_any {
            missing_names.push(q.to_string());
        }
    }

    for &(rs, re) in wanted_ranges {
        for (idx, it) in items.iter().enumerate() {
            if it.kind == "use" {
                continue;
            }
            if it.end_line >= rs && it.start_line <= re && !selected.contains(&idx) {
                selected.push(idx);
            }
        }
    }

    if !missing_names.is_empty() {
        return Err(format!(
            "extract_module could not find item(s): {}.",
            missing_names.join(", ")
        ));
    }
    selected.sort_unstable();
    Ok(selected)
}

pub(crate) fn classify_relation(src_path: &Path, dst_path: &Path) -> ExtractRelation {
    let src_parent = src_path.parent();
    let dst_parent = dst_path.parent();
    let src_stem = src_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

    if matches!(src_stem, "mod" | "lib" | "main") {
        if src_parent == dst_parent {
            return ExtractRelation::DirectChild;
        }
    } else if let Some(sp) = src_parent {
        let auto_dir = sp.join(src_stem);
        if dst_parent == Some(auto_dir.as_path()) {
            return ExtractRelation::AutoSplitChild;
        }
    }
    ExtractRelation::Sibling
}

pub(crate) fn find_parent_mod_file(dst_path: &Path) -> Option<PathBuf> {
    let dir = dst_path.parent()?;
    for candidate in ["mod.rs", "lib.rs", "main.rs"] {
        let p = dir.join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    let dir_as_rs = dir.with_extension("rs");
    if dir_as_rs.is_file() {
        return Some(dir_as_rs);
    }
    None
}

pub(crate) fn remove_byte_spans(source: &str, selected: &[&TopItem], line_ending: &str) -> String {
    let mut ranges: Vec<(usize, usize)> = selected
        .iter()
        .map(|it| (it.full_start_byte, it.end_byte))
        .collect();
    ranges.sort_by_key(|&(s, _)| s);

    let mut out = String::with_capacity(source.len());
    let mut cursor = 0usize;
    let bytes = source.as_bytes();
    for (s, mut e) in ranges {
        if s < cursor {
            continue;
        }
        // Consume trailing newline right after removed block so we don't leave triple blank lines.
        if e < bytes.len() && bytes[e] == b'\r' && e + 1 < bytes.len() && bytes[e + 1] == b'\n' {
            e += 2;
        } else if e < bytes.len() && bytes[e] == b'\n' {
            e += 1;
        }
        out.push_str(&source[cursor..s]);
        cursor = e;
    }
    out.push_str(&source[cursor..]);
    collapse_excess_blank_lines(&out, line_ending)
}

pub(crate) fn collapse_excess_blank_lines(source: &str, line_ending: &str) -> String {
    let mut out = source.to_string();
    let triple = format!("{line_ending}{line_ending}{line_ending}");
    let double = format!("{line_ending}{line_ending}");
    while out.contains(&triple) {
        out = out.replace(&triple, &double);
    }
    let trimmed_end = out.trim_end();
    if trimmed_end.is_empty() {
        String::new()
    } else {
        format!("{trimmed_end}{line_ending}")
    }
}

/// Blanks comments and non-attribute string/char literals with spaces so identifier scans
/// ignore doc comments and string literals while preserving attribute strings (e.g. serde paths).
pub(crate) fn strip_comments_and_non_attr_strings(source: &str) -> String {
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return source.to_string();
    }
    let Some(tree) = parser.parse(source, None) else {
        return source.to_string();
    };

    let mut blank_spans: Vec<(usize, usize)> = Vec::new();
    let mut stack = vec![(tree.root_node(), false)];
    while let Some((node, in_attr)) = stack.pop() {
        let kind = node.kind();
        if matches!(kind, "line_comment" | "block_comment") {
            blank_spans.push((node.start_byte(), node.end_byte()));
            continue;
        }
        let next_in_attr = in_attr || matches!(kind, "attribute_item" | "inner_attribute_item");
        if !next_in_attr
            && matches!(kind, "string_literal" | "raw_string_literal" | "char_literal")
        {
            blank_spans.push((node.start_byte(), node.end_byte()));
            continue;
        }
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            stack.push((ch, next_in_attr));
        }
    }

    if blank_spans.is_empty() {
        return source.to_string();
    }
    blank_spans.sort_by_key(|&(s, _)| s);

    let mut out = String::with_capacity(source.len());
    let mut cursor = 0usize;
    for (s, e) in blank_spans {
        if s < cursor {
            continue;
        }
        out.push_str(&source[cursor..s]);
        out.push(' ');
        cursor = e;
    }
    out.push_str(&source[cursor..]);
    out
}

/// Checks if `ident` appears as a whole word in comment/string-stripped `cleaned_source`,
/// ignoring member accesses like `foo.ident` (while still matching `..ident` range expressions).
pub(crate) fn contains_code_ident(cleaned_source: &str, ident: &str) -> bool {
    if ident.is_empty() || !cleaned_source.contains(ident) {
        return false;
    }
    let bytes = cleaned_source.as_bytes();
    let wlen = ident.len();
    let mut start = 0usize;
    while let Some(pos) = cleaned_source[start..].find(ident) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = abs + wlen >= bytes.len() || !is_ident_byte(bytes[abs + wlen]);
        if left_ok && right_ok && !preceded_by_member_dot(bytes, abs) {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn preceded_by_member_dot(bytes: &[u8], abs: usize) -> bool {
    let mut i = abs;
    while i > 0 && bytes[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    if i > 0 && bytes[i - 1] == b'.' {
        return i < 2 || bytes[i - 2] != b'.';
    }
    false
}

fn has_blank_line_between(gap: &str) -> bool {
    gap.bytes().filter(|&b| b == b'\n').count() >= 2
}

fn byte_to_line_1based(source: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(source.len());
    source[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

pub(crate) fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn parse_bool_opt(params: &Value, key: &str) -> Option<bool> {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn parse_str_list(params: &Value, keys: &[&str]) -> Vec<String> {
    for &key in keys {
        let raw = params
            .get(key)
            .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
        if let Some(Value::Array(arr)) = raw {
            let list: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            if !list.is_empty() {
                return list;
            }
        }
    }
    Vec::new()
}

pub(crate) fn parse_line_ranges(params: &Value) -> Result<Vec<(usize, usize)>, String> {
    let raw_list = parse_str_list(params, &["ranges"]);
    let mut out = Vec::new();
    for spec in raw_list {
        let clean = spec.trim().trim_start_matches(['L', 'l']);
        if let Some((a, b)) = clean.split_once('-') {
            let s: usize = a
                .trim()
                .trim_start_matches(['L', 'l'])
                .parse()
                .map_err(|_| format!("Invalid range '{spec}' in arguments.ranges."))?;
            let e: usize = b
                .trim()
                .trim_start_matches(['L', 'l'])
                .parse()
                .map_err(|_| format!("Invalid range '{spec}' in arguments.ranges."))?;
            if s == 0 || e < s {
                return Err(format!("Invalid range '{spec}': start must be >= 1 and <= end."));
            }
            out.push((s, e));
        } else {
            let s: usize = clean
                .parse()
                .map_err(|_| format!("Invalid range '{spec}' in arguments.ranges."))?;
            if s == 0 {
                return Err(format!("Invalid range '{spec}': line must be >= 1."));
            }
            out.push((s, s));
        }
    }
    Ok(out)
}
