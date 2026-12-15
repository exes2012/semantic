//! Centralized incoming MCP tool argument normalization.
//!
//! Guards against common LLM serialization quirks observed in production telemetry:
//! 1. `arguments` sent as a JSON-encoded string (`"{\"oldText\":...}"`) instead of an object.
//! 2. `arguments` sent as `null` or `[null]` (when schema lacked nested `properties`).
//! 3. Flat edit fields (`oldText`, `newText`, `code`, `edits`, etc.) passed at top level.
//! 4. Single-colon file+symbol syntax (`path/foo.rs:my_fn`) instead of double-colon (`path/foo.rs::my_fn`).

use serde_json::{Map, Value};

const REFACTOR_ARG_KEYS: &[&str] = &[
    "code",
    "oldText",
    "old_text",
    "newText",
    "new_text",
    "content",
    "position",
    "create",
    "overwrite",
    "namespace",
    "registerMod",
    "pubMod",
    "edits",
    "to",
    "from",
    "rewriteUseFrom",
    "rewriteUseTo",
    "force",
    "autoImport",
    "format",
    "verify",
    "verifyTimeoutSec",
    "newName",
    "declaration",
    "occurrence",
    "lineHint",
    "items",
    "ranges",
    "visibility",
    "copyImports",
    "reExport",
    "updateReferences",
];

const KNOWN_CODE_EXTENSIONS: &[&str] = &[".rs", ".cs", ".ts", ".tsx", ".js", ".jsx", ".html"];

/// Normalizes top-level tool arguments in-place before routing/dedup.
pub fn normalize_tool_arguments(tool_name: &str, params: &mut Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    let tool = tool_name.to_ascii_lowercase();

    // 1. Unwrap stringified JSON `arguments` or sanitize null / `[null]`.
    if let Some(raw_args) = map.get("arguments").cloned() {
        match raw_args {
            Value::String(ref s) => {
                let trimmed = s.trim();
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if parsed.is_object() {
                        map.insert("arguments".to_string(), parsed);
                    } else if parsed.is_array() && tool == "refactor" {
                        let non_null: Vec<Value> = parsed
                            .as_array()
                            .unwrap()
                            .iter()
                            .filter(|v| v.is_object())
                            .cloned()
                            .collect();
                        if !non_null.is_empty() {
                            let mut obj = Map::new();
                            obj.insert("edits".to_string(), Value::Array(non_null));
                            map.insert("arguments".to_string(), Value::Object(obj));
                        } else {
                            map.remove("arguments");
                        }
                    }
                }
            }
            Value::Null => {
                map.remove("arguments");
            }
            Value::Array(arr) => {
                let objs: Vec<Value> = arr.into_iter().filter(|v| v.is_object()).collect();
                if objs.is_empty() {
                    map.remove("arguments");
                } else if tool == "refactor" {
                    let mut obj = Map::new();
                    obj.insert("edits".to_string(), Value::Array(objs));
                    map.insert("arguments".to_string(), Value::Object(obj));
                } else if objs.len() == 1 {
                    map.insert("arguments".to_string(), objs.into_iter().next().unwrap());
                } else {
                    map.remove("arguments");
                }
            }
            _ => {}
        }
    }

    // 2. For `refactor`, promote flat top-level edit keys into `arguments` when absent there.
    if tool == "refactor" {
        let mut to_promote: Vec<(String, Value)> = Vec::new();
        for &key in REFACTOR_ARG_KEYS {
            if let Some(val) = map.get(key) {
                if !val.is_null() {
                    to_promote.push((key.to_string(), val.clone()));
                }
            }
        }
        if !to_promote.is_empty() {
            let args_val = map
                .entry("arguments".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(args_obj) = args_val.as_object_mut() {
                for (k, v) in to_promote {
                    args_obj.entry(k).or_insert(v);
                }
            }
        }
    }

    // 3. Normalize single-colon `path/file.rs:symbol_ident` -> `path/file.rs::symbol_ident`
    //    on `read` and `refactor` targets (never touching numeric line ranges or Windows drives).
    if matches!(tool.as_str(), "read" | "refactor") {
        if let Some(Value::String(t)) = map.get("target") {
            if let Some(fixed) = normalize_single_colon_file_symbol(t) {
                map.insert("target".to_string(), Value::String(fixed));
            }
        }
        if let Some(Value::Array(arr)) = map.get_mut("targets") {
            for item in arr.iter_mut() {
                match item {
                    Value::String(s) => {
                        if let Some(fixed) = normalize_single_colon_file_symbol(s) {
                            *s = fixed;
                        }
                    }
                    Value::Object(obj) => {
                        if let Some(Value::String(s)) = obj.get("target") {
                            if let Some(fixed) = normalize_single_colon_file_symbol(s) {
                                obj.insert("target".to_string(), Value::String(fixed));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Converts `path/file.rs:resolve_track` -> `path/file.rs::resolve_track` when the suffix after
/// the last `:` is a plain identifier (not a line number, `L1-L2`, or line range) and the prefix
/// ends with a recognized source file extension.
pub fn normalize_single_colon_file_symbol(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("::")
        || trimmed.starts_with("rs:")
        || trimmed.starts_with("ts:")
        || trimmed.starts_with("artifact://")
        || trimmed.starts_with("build-log:")
    {
        return None;
    }
    let (lhs, rhs) = trimmed.rsplit_once(':')?;
    if lhs.len() <= 1 || rhs.is_empty() {
        return None;
    }
    let lhs_lower = lhs.to_ascii_lowercase();
    if !KNOWN_CODE_EXTENSIONS
        .iter()
        .any(|ext| lhs_lower.ends_with(ext))
    {
        return None;
    }
    if !is_symbol_identifier(rhs) {
        return None;
    }
    Some(format!("{lhs}::{rhs}"))
}

fn is_symbol_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    // Reject `L12` / `L12-L40` log-line specs.
    if (first == 'L' || first == 'l')
        && s[1..].chars().all(|c| c.is_ascii_digit())
        && s.len() > 1
    {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unwraps_json_stringified_refactor_arguments() {
        let mut p = json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "arguments": "{\"oldText\":\"fn a()\",\"newText\":\"fn b()\"}"
        });
        normalize_tool_arguments("refactor", &mut p);
        assert_eq!(p["arguments"]["oldText"], "fn a()");
        assert_eq!(p["arguments"]["newText"], "fn b()");
    }

    #[test]
    fn sanitizes_null_array_and_promotes_flat_edit_fields() {
        let mut p = json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "arguments": [null],
            "oldText": "let x = 1;",
            "newText": "let x = 2;"
        });
        normalize_tool_arguments("refactor", &mut p);
        assert_eq!(p["arguments"]["oldText"], "let x = 1;");
        assert_eq!(p["arguments"]["newText"], "let x = 2;");
    }

    #[test]
    fn rewrites_single_colon_file_symbol_without_touching_line_ranges() {
        assert_eq!(
            normalize_single_colon_file_symbol("crates/rdaw-app/src/resolve.rs:resolve_track")
                .as_deref(),
            Some("crates/rdaw-app/src/resolve.rs::resolve_track")
        );
        assert_eq!(
            normalize_single_colon_file_symbol("C:/repo/src/lib.rs:resolve_track").as_deref(),
            Some("C:/repo/src/lib.rs::resolve_track")
        );
        assert_eq!(normalize_single_colon_file_symbol("src/lib.rs:10-40"), None);
        assert_eq!(normalize_single_colon_file_symbol("src/lib.rs:42"), None);
        assert_eq!(
            normalize_single_colon_file_symbol("src/lib.rs::resolve_track"),
            None
        );
    }
}
