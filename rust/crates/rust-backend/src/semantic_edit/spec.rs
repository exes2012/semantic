use std::path::PathBuf;

use serde_json::Value;

use crate::backend::get_arg_str;

use super::patch_diag::{parse_line_hint, parse_occurrence_selector, OccurrenceSelector};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum VerifyMode {
    None,
    LspOnly,
    Full,
}

pub(super) struct SemanticEditSpec {
    pub(super) target: String,
    pub(super) old_text: Option<String>,
    pub(super) code: Option<String>,
    pub(super) explicit_pos: Option<String>,
    pub(super) create: bool,
    pub(super) overwrite: bool,
    pub(super) register_mod: bool,
    pub(super) pub_mod: bool,
    pub(super) occurrence: OccurrenceSelector,
    pub(super) line_hint: Option<usize>,
}

pub(super) struct WorkingFile {
    pub(super) full_path: PathBuf,
    pub(super) rel_path: String,
    pub(super) original: String,
    pub(super) current: String,
    pub(super) is_new: bool,
}

pub(super) fn parse_semantic_edit_specs(
    op: &str,
    default_target: &str,
    params: &Value,
) -> Result<Vec<SemanticEditSpec>, String> {
    let default_register_mod = parse_bool_arg(params, "registerMod", true);
    let default_pub_mod = parse_bool_arg(params, "pubMod", true);
    if let Some(edits_arr) = params
        .get("edits")
        .or_else(|| params.get("arguments").and_then(|a| a.get("edits")))
        .and_then(Value::as_array)
    {
        if edits_arr.is_empty() {
            let has_single_payload = get_arg_str(params, "oldText").is_some()
                || get_arg_str(params, "old_text").is_some()
                || get_arg_str(params, "code").is_some()
                || get_arg_str(params, "newText").is_some()
                || get_arg_str(params, "new_text").is_some()
                || get_arg_str(params, "content").is_some();
            if !has_single_payload {
                return Err("arguments.edits must not be empty.".to_string());
            }
        } else {
            let mut specs = Vec::with_capacity(edits_arr.len());
            for (idx, item) in edits_arr.iter().enumerate() {
                if !item.is_object() {
                    return Err(format!("arguments.edits[{idx}] must be an object."));
                }
                let item_target = item
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_target);
                if item_target.is_empty() {
                    return Err(format!(
                        "arguments.edits[{idx}] requires a target (or top-level target)."
                    ));
                }
                let spec = parse_single_edit_spec_with_defaults(
                    op,
                    item_target,
                    item,
                    default_register_mod,
                    default_pub_mod,
                )
                .map_err(|e| format!("arguments.edits[{idx}] ({item_target}): {e}"))?;
                specs.push(spec);
            }
            return Ok(specs);
        }
    }

    if default_target.is_empty() {
        return Err(
            "refactor(operation=\"edit\") requires a target (symbol handle, file::symbol, Type::method, file:start-end, or file path) or arguments.edits."
                .to_string(),
        );
    }
    Ok(vec![parse_single_edit_spec(op, default_target, params)?])
}

pub(super) fn parse_single_edit_spec(
    op: &str,
    target: &str,
    obj: &Value,
) -> Result<SemanticEditSpec, String> {
    parse_single_edit_spec_with_defaults(op, target, obj, true, true)
}

fn parse_single_edit_spec_with_defaults(
    op: &str,
    target: &str,
    obj: &Value,
    default_register_mod: bool,
    default_pub_mod: bool,
) -> Result<SemanticEditSpec, String> {
    let old_text = get_arg_str(obj, "oldText")
        .or_else(|| get_arg_str(obj, "old_text"))
        .map(ToString::to_string);
    let code = get_arg_str(obj, "code")
        .or_else(|| get_arg_str(obj, "newText"))
        .or_else(|| get_arg_str(obj, "new_text"))
        .or_else(|| get_arg_str(obj, "content"))
        .map(ToString::to_string);

    let mut explicit_pos = get_arg_str(obj, "position")
        .or_else(|| get_arg_str(obj, "action"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if explicit_pos.is_none() && op == "add_member" {
        explicit_pos = Some("add_member".to_string());
    }
    let create = parse_bool_arg(obj, "create", false)
        || matches!(explicit_pos.as_deref(), Some("create" | "create_file"))
        || op == "create_file";
    let overwrite = parse_bool_arg(obj, "overwrite", false);
    let register_mod = parse_bool_arg(obj, "registerMod", default_register_mod);
    let pub_mod = parse_bool_arg(obj, "pubMod", default_pub_mod);
    let occurrence = parse_occurrence_selector(obj)?;
    let line_hint = parse_line_hint(obj);

    if old_text.is_none() && code.as_deref().is_none_or(|c| c.trim().is_empty()) {
        return Err(
            "refactor(operation=\"edit\") requires arguments.code (or arguments.oldText + arguments.newText)."
                .to_string(),
        );
    }
    if old_text.is_some() && code.is_none() {
        return Err(
            "refactor(operation=\"edit\") with arguments.oldText requires arguments.newText (or arguments.code)."
                .to_string(),
        );
    }

    Ok(SemanticEditSpec {
        target: target.to_string(),
        old_text,
        code,
        explicit_pos,
        create,
        overwrite,
        register_mod,
        pub_mod,
        occurrence,
        line_hint,
    })
}

pub(super) fn parse_verify_mode(params: &Value) -> VerifyMode {
    let raw = params
        .get("verify")
        .or_else(|| params.get("arguments").and_then(|a| a.get("verify")));
    match raw {
        None => VerifyMode::LspOnly,
        Some(Value::Bool(false)) => VerifyMode::None,
        Some(Value::Bool(true)) => VerifyMode::Full,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "false" | "0" | "no" | "none" | "off" => VerifyMode::None,
            "lsp" | "fast" | "lsp-only" | "semantic" => VerifyMode::LspOnly,
            "cargo" | "full" | "true" | "1" | "yes" => VerifyMode::Full,
            _ => VerifyMode::LspOnly,
        },
        _ => VerifyMode::LspOnly,
    }
}

pub(super) fn is_valid_rust_mod_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn insert_rust_mod_declaration(parent_src: &str, mod_name: &str, is_pub: bool) -> String {
    let needle = format!("mod {mod_name};");
    if parent_src
        .lines()
        .any(|l| l.split("//").next().unwrap_or("").trim().ends_with(&needle))
    {
        return parent_src.to_string();
    }

    let line_ending = if parent_src.contains("\r\n") { "\r\n" } else { "\n" };
    let decl = if is_pub {
        format!("pub mod {mod_name};")
    } else {
        format!("mod {mod_name};")
    };
    let mut lines: Vec<String> = parent_src
        .replace("\r\n", "\n")
        .lines()
        .map(ToString::to_string)
        .collect();

    // Insert alphabetically among existing top-level `mod ...;` declarations, or right after top-level `#!` / `//!`.
    let mod_indices: Vec<(usize, String)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let t = l.trim();
            let rest = t
                .strip_prefix("pub mod ")
                .or_else(|| t.strip_prefix("mod "))?;
            let ident = rest.strip_suffix(';')?.trim();
            if is_valid_rust_mod_ident(ident) {
                Some((i, ident.to_string()))
            } else {
                None
            }
        })
        .collect();

    let insert_idx = if !mod_indices.is_empty() {
        mod_indices
            .iter()
            .find(|(_, existing)| existing.as_str() > mod_name)
            .map(|(i, _)| *i)
            .unwrap_or_else(|| mod_indices.last().map(|(i, _)| *i + 1).unwrap_or(0))
    } else {
        let mut idx = 0usize;
        while idx < lines.len() {
            let t = lines[idx].trim();
            if t.is_empty() || t.starts_with("//!") || t.starts_with("#![") {
                idx += 1;
            } else {
                break;
            }
        }
        idx
    };

    lines.insert(insert_idx, decl);
    let mut out = lines.join(line_ending);
    out.push_str(line_ending);
    out
}

pub(super) struct ResolvedRustEditTarget {
    pub(super) full_path: PathBuf,
    pub(super) rel_path: String,
    pub(super) explicit_range: Option<(usize, usize)>,
    pub(super) span_lines: Option<(usize, usize)>,
    pub(super) kind: Option<String>,
    pub(super) symbol_name: Option<String>,
}

pub(super) fn parse_bool_arg(params: &Value, key: &str, default: bool) -> bool {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        _ => default,
    }
}

pub(super) fn parse_edit_line_range(target: &str) -> Option<(&str, usize, usize)> {
    let colon = target.rfind(':')?;
    if colon <= 1 {
        return None;
    }
    let file_part = &target[..colon];
    let range_part = &target[colon + 1..];
    if let Some((a, b)) = range_part.split_once('-') {
        let s: usize = a.parse().ok()?;
        let e: usize = b.parse().ok()?;
        if s >= 1 && e >= s {
            return Some((file_part, s, e));
        }
    } else if let Ok(line) = range_part.parse::<usize>() {
        if line >= 1 {
            return Some((file_part, line, line));
        }
    }
    None
}
