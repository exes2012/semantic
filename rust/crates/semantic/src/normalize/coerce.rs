//! Coercion of string-encoded scalars (`"12"` -> `12`, `"true"` -> `true`, `"2"` -> `2`)
//! into canonical JSON types before hub and backend dispatch.

use serde_json::{Map, Value};

const INT_KEYS: &[&str] = &[
    "depth",
    "budget",
    "limit",
    "offset",
    "lineHint",
    "line_hint",
    "verifyTimeoutSec",
    "startLine",
    "start_line",
    "endLine",
    "end_line",
    "contextLines",
    "maxLines",
    "maxPerFile",
    "jobs",
    "timeoutSec",
    "softTimeoutSec",
];

const BOOL_KEYS: &[&str] = &[
    "excludeTests",
    "exclude_tests",
    "dedup",
    "force",
    "create",
    "overwrite",
    "registerMod",
    "pubMod",
    "autoImport",
    "copyImports",
    "reExport",
    "updateReferences",
    "wholeWord",
    "ignoreCase",
    "allFeatures",
    "noDefaultFeatures",
    "release",
    "tests",
    "workspaceMembers",
    "noRun",
    "doc",
    "noFailFast",
    "noRestore",
    "noBuild",
    "allTargets",
    "denyWarnings",
    "strict",
    "lib",
    "fmt",
    "clear",
];

/// Coerces string-encoded integers, booleans, `occurrence`, `verify`, and stringified
/// `search.queries` items across top-level params, `arguments`, `edits[i]`, `questions[i]`,
/// and object `targets[i]`.
pub(super) fn coerce_tool_scalar_types(tool: &str, map: &mut Map<String, Value>) {
    coerce_object_scalars(tool, map, false);

    if let Some(Value::Object(args)) = map.get_mut("arguments") {
        coerce_object_scalars(tool, args, true);
        if tool == "refactor" {
            if let Some(Value::Array(edits)) = args.get_mut("edits") {
                for item in edits.iter_mut() {
                    if let Some(obj) = item.as_object_mut() {
                        coerce_object_scalars(tool, obj, true);
                    }
                }
            }
        }
    }

    if tool == "refactor" {
        if let Some(Value::Array(edits)) = map.get_mut("edits") {
            for item in edits.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    coerce_object_scalars(tool, obj, true);
                }
            }
        }
    }

    if tool == "read" {
        if let Some(Value::Array(questions)) = map.get_mut("questions") {
            for item in questions.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    coerce_object_scalars(tool, obj, true);
                }
            }
        }
        if let Some(Value::Array(targets)) = map.get_mut("targets") {
            for item in targets.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    coerce_object_scalars(tool, obj, true);
                }
            }
        }
    }

    if tool == "search" {
        normalize_search_queries(map);
        if let Some(Value::Object(args)) = map.get_mut("arguments") {
            normalize_search_queries(args);
        }
    }
}

fn coerce_object_scalars(tool: &str, obj: &mut Map<String, Value>, is_nested: bool) {
    for &key in INT_KEYS {
        if let Some(val) = obj.get_mut(key) {
            coerce_int_value(val);
        }
    }
    for &key in BOOL_KEYS {
        if let Some(val) = obj.get_mut(key) {
            coerce_bool_value(val);
        }
    }
    // Top-level `format` is `"compact"|"json"|"text"`, while `refactor` `arguments.format` is boolean.
    if tool == "refactor" && is_nested {
        if let Some(val) = obj.get_mut("format") {
            coerce_bool_value(val);
        }
    }
    if tool == "refactor" {
        if let Some(val) = obj.get_mut("occurrence") {
            coerce_occurrence_value(val);
        }
    }
    if let Some(val) = obj.get_mut("verify") {
        coerce_verify_value(tool, val);
    }
}

fn coerce_int_value(val: &mut Value) {
    let Some(raw) = val.as_str() else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(u) = trimmed.parse::<u64>() {
        *val = Value::Number(u.into());
    } else if let Ok(i) = trimmed.parse::<i64>() {
        *val = Value::Number(i.into());
    }
}

fn coerce_bool_value(val: &mut Value) {
    let Some(raw) = val.as_str() else {
        return;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => *val = Value::Bool(true),
        "false" | "0" | "no" | "none" | "off" => *val = Value::Bool(false),
        _ => {}
    }
}

fn coerce_occurrence_value(val: &mut Value) {
    let Some(raw) = val.as_str() else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("all") {
        *val = Value::String("all".to_string());
    } else if let Ok(u) = trimmed.parse::<u64>() {
        *val = Value::Number(u.into());
    } else if let Ok(i) = trimmed.parse::<i64>() {
        *val = Value::Number(i.into());
    }
}

fn coerce_verify_value(tool: &str, val: &mut Value) {
    if tool == "refactor" {
        let Some(raw) = val.as_str() else {
            return;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => *val = Value::Bool(true),
            "false" | "0" | "no" | "none" | "off" => *val = Value::Bool(false),
            "lsp" | "lsp-only" | "fast" => *val = Value::String("lsp".to_string()),
            "cargo" | "full" => *val = Value::String("cargo".to_string()),
            "semantic" => *val = Value::String("semantic".to_string()),
            _ => {}
        }
    } else if tool == "read" {
        coerce_bool_value(val);
    }
}

fn normalize_search_queries(map: &mut Map<String, Value>) {
    if let Some(Value::String(raw)) = map.get("queries").cloned() {
        if let Ok(v @ Value::Array(_)) = serde_json::from_str::<Value>(raw.trim()) {
            map.insert("queries".to_string(), v);
        }
    }
    let Some(Value::Array(arr)) = map.get_mut("queries") else {
        return;
    };
    for item in arr.iter_mut() {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let trimmed = raw.trim();
        if !(trimmed.starts_with('{') && trimmed.ends_with('}')) {
            continue;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let valid_keys = !obj.is_empty()
            && obj
                .keys()
                .all(|k| matches!(k.as_str(), "query" | "target" | "kind" | "scope"));
        let has_query = obj
            .get("query")
            .or_else(|| obj.get("target"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if valid_keys && has_query {
            *item = Value::Object(obj);
        }
    }
}
