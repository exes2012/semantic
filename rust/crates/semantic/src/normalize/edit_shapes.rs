//! Refactor-edit shape normalization, dropped-payload detection, and per-backend edit
//! argument capability validation.

use serde_json::{json, Map, Value};

use crate::types::AgentResult;

pub const RUST_EDIT_ARGS: &[&str] = &[
    "target",
    "oldText",
    "old_text",
    "newText",
    "new_text",
    "code",
    "content",
    "position",
    "action",
    "create",
    "overwrite",
    "registerMod",
    "pubMod",
    "occurrence",
    "lineHint",
    "line_hint",
    "edits",
    "autoImport",
    "format",
    "verify",
    "verifyTimeoutSec",
];

pub const TS_EDIT_ARGS: &[&str] = &[
    "target",
    "oldText",
    "old_text",
    "newText",
    "new_text",
    "code",
    "content",
    "position",
    "action",
    "create",
    "overwrite",
    "occurrence",
    "lineHint",
    "line_hint",
    "edits",
    "autoImport",
    "verify",
];

pub const CSHARP_EDIT_ARGS: &[&str] = &[
    "target",
    "oldText",
    "old_text",
    "newText",
    "new_text",
    "code",
    "content",
    "position",
    "action",
    "create",
    "overwrite",
    "namespace",
    "edits",
    "autoImport",
    "format",
];

const FLAT_EDIT_PAYLOAD_KEYS: &[&str] = &[
    "oldText", "old_text", "newText", "new_text", "code", "content",
];

/// Selector arguments that change which occurrence/line is edited and must fail loudly
/// when the target backend does not implement them.
pub const CSHARP_REJECTED_EDIT_ARGS: &[&str] = &["occurrence", "lineHint", "line_hint"];

/// Cross-backend or wrapper arguments that must never emit an "Ignored" hint when passed.
const NEVER_HINT_EDIT_ARGS: &[&str] = &[
    "verify",
    "verifyTimeoutSec",
    "autoImport",
    "format",
    "workspace",
    "root",
    "mode",
    "path",
    "file",
    "target",
    "operation",
];

/// Returns the supported `refactor(operation="edit")` argument keys for `backend`
/// (`"rust"`, `"typescript"`, or `"csharp"`).
pub fn supported_edit_args_for_backend(backend: &str) -> &'static [&'static str] {
    match backend {
        "rust" => RUST_EDIT_ARGS,
        "typescript" => TS_EDIT_ARGS,
        "csharp" => CSHARP_EDIT_ARGS,
        _ => &[],
    }
}

/// Returns the `refactor(operation="edit")` selector argument keys rejected with
/// `UNSUPPORTED_ARGUMENT` for `backend`.
pub fn rejected_edit_args_for_backend(backend: &str) -> &'static [&'static str] {
    match backend {
        "csharp" => CSHARP_REJECTED_EDIT_ARGS,
        _ => &[],
    }
}

/// Exposes the per-backend `refactor(operation="edit")` supported and rejected argument tables
/// for `workspace(action="capabilities")`.
pub fn capabilities_backends_json() -> Value {
    json!({
        "rust": {
            "refactorEditArguments": RUST_EDIT_ARGS,
            "rejectedRefactorEditArguments": rejected_edit_args_for_backend("rust"),
        },
        "typescript": {
            "refactorEditArguments": TS_EDIT_ARGS,
            "rejectedRefactorEditArguments": rejected_edit_args_for_backend("typescript"),
        },
        "csharp": {
            "refactorEditArguments": CSHARP_EDIT_ARGS,
            "rejectedRefactorEditArguments": rejected_edit_args_for_backend("csharp"),
        },
    })
}

/// Returns true when a `refactor` call represents an `edit`-family operation
/// (explicit `edit`/`apply_patch`/`patch`/`add_member`/`insert`/`replace`/`create_file`,
/// or omitted operation with edit payload keys).
pub fn is_refactor_edit_params(params: &Value) -> bool {
    params.as_object().is_some_and(is_refactor_edit_map)
}

pub(super) fn is_refactor_edit_map(map: &Map<String, Value>) -> bool {
    let op = map
        .get("operation")
        .or_else(|| map.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(
        op.as_str(),
        "edit" | "apply_patch" | "patch" | "add_member" | "insert" | "replace" | "create_file"
    ) {
        return true;
    }
    if !op.is_empty() {
        return false;
    }
    has_edit_payload_keys(map)
        || map
            .get("arguments")
            .and_then(Value::as_object)
            .is_some_and(has_edit_payload_keys)
}

fn has_edit_payload_keys(map: &Map<String, Value>) -> bool {
    map.get("edits").is_some_and(|v| !v.is_null())
        || FLAT_EDIT_PAYLOAD_KEYS
            .iter()
            .any(|k| map.get(*k).is_some_and(|v| !v.is_null()))
}

fn is_non_empty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn is_null_like(v: &Value) -> bool {
    v.is_null() || v.as_str().is_some_and(|s| s.trim() == "null")
}

fn describe_dropped_array(arr: &[Value]) -> String {
    if arr.is_empty() {
        "[]".to_string()
    } else if arr.len() == 1 {
        "[null]".to_string()
    } else {
        format!("[{}]", vec!["null"; arr.len()].join(","))
    }
}

fn dropped_args_descriptor(val: &Value) -> Option<String> {
    match val {
        Value::Null => Some("null".to_string()),
        Value::String(s) if s.trim() == "null" => Some("null".to_string()),
        Value::Array(arr) if arr.iter().all(is_null_like) => Some(describe_dropped_array(arr)),
        _ => None,
    }
}

fn edits_array_has_usable_item(val: &Value) -> bool {
    let Some(arr) = val.as_array() else {
        return false;
    };
    arr.iter().any(|item| {
        item.is_object()
            || item
                .as_str()
                .is_some_and(|s| !s.trim().is_empty() && s.trim() != "null")
    })
}

fn edits_array_is_all_null(val: &Value) -> bool {
    val.as_array()
        .is_some_and(|arr| !arr.is_empty() && arr.iter().all(is_null_like))
}

fn client_payload_dropped_error(message: String) -> AgentResult {
    let mut res = AgentResult::error(message);
    res.data = Some(json!({ "clientPayloadDropped": true }));
    res
}

/// Detects dropped client payloads (e.g. `arguments=[null], target=null` for `refactor`,
/// or `targets=[null]` for `read`) BEFORE normalization strips `null` / `[null]` placeholders.
pub(super) fn detect_dropped_payload(tool: &str, map: &Map<String, Value>) -> Option<AgentResult> {
    if tool == "read" {
        let has_usable_single_target = is_non_empty_str(map.get("target"));
        if !has_usable_single_target {
            if let Some(arr) = map
                .get("targets")
                .or_else(|| map.get("target"))
                .and_then(Value::as_array)
            {
                if !arr.is_empty() && arr.iter().all(Value::is_null) {
                    let desc = describe_dropped_array(arr);
                    return Some(client_payload_dropped_error(format!(
                        "The call reached the server with empty targets (targets={desc}). \
The client most likely dropped an oversized or malformed tool-call payload before sending it. \
Resend the same request split into smaller batches or read one target at a time."
                    )));
                }
            }
        }
        return None;
    }

    if tool != "refactor" {
        return None;
    }

    let op = map
        .get("operation")
        .or_else(|| map.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let args_dropped = map.get("arguments").and_then(dropped_args_descriptor);
    let edits_val = map
        .get("edits")
        .or_else(|| map.get("arguments").and_then(|a| a.get("edits")));
    let edits_all_null = edits_val.is_some_and(edits_array_is_all_null);

    if args_dropped.is_none() && !edits_all_null {
        return None;
    }

    let has_usable_target = is_non_empty_str(map.get("target"))
        || map
            .get("arguments")
            .and_then(Value::as_object)
            .is_some_and(|a| {
                is_non_empty_str(a.get("target"))
                    || is_non_empty_str(a.get("path"))
                    || is_non_empty_str(a.get("file"))
            });
    let has_usable_edits = edits_val.is_some_and(edits_array_has_usable_item);
    let has_flat_payload = FLAT_EDIT_PAYLOAD_KEYS
        .iter()
        .any(|k| map.get(*k).is_some_and(|v| !v.is_null()))
        || map
            .get("arguments")
            .and_then(Value::as_object)
            .is_some_and(|a| {
                FLAT_EDIT_PAYLOAD_KEYS
                    .iter()
                    .any(|k| a.get(*k).is_some_and(|v| !v.is_null()))
            });

    if op == "undo" && args_dropped.as_deref() == Some("null") && !edits_all_null {
        return None;
    }

    let explicit_empty_args_array = args_dropped.as_deref().is_some_and(|d| d.starts_with('['));
    let is_dropped = (!has_usable_target && !has_usable_edits && !has_flat_payload)
        || (is_refactor_edit_map(map)
            && explicit_empty_args_array
            && !has_usable_edits
            && !has_flat_payload);

    if !is_dropped {
        return None;
    }

    let args_desc = args_dropped.unwrap_or_else(|| "[null]".to_string());
    let target_desc = map
        .get("target")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("\"{s}\""))
        .unwrap_or_else(|| "null".to_string());

    Some(client_payload_dropped_error(format!(
        "The call reached the server with empty arguments (arguments={args_desc}, target={target_desc}). \
The client most likely dropped an oversized or malformed tool-call payload before sending it. \
Resend the same change split into smaller calls (e.g. at most 5 edits or ~8 KB of oldText/newText per call)."
    )))
}

/// Unwraps JSON-encoded `arguments` / `arguments.edits` / `edits[i]` strings.
/// When `strict` is true, returns an explicit error naming the failing field/item and that it was a string.
pub(super) fn unwrap_json_strings(
    tool: &str,
    map: &mut Map<String, Value>,
    strict: bool,
) -> Result<(), String> {
    if let Some(Value::String(raw)) = map.get("arguments").cloned() {
        let trimmed = raw.trim();
        if trimmed == "null" {
            map.insert("arguments".to_string(), Value::Null);
        } else {
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Object(obj)) => {
                    map.insert("arguments".to_string(), Value::Object(obj));
                }
                Ok(Value::Array(mut arr)) if tool == "refactor" => {
                    if arr.iter().all(is_null_like) {
                        map.insert("arguments".to_string(), Value::Array(arr));
                    } else {
                        unwrap_edit_items(&mut arr, strict)?;
                        let filtered: Vec<Value> = arr
                            .into_iter()
                            .filter(|v| v.is_object() || (strict && v.is_string()))
                            .collect();
                        if filtered.is_empty() {
                            map.insert("arguments".to_string(), Value::Array(Vec::new()));
                        } else {
                            let mut obj = Map::new();
                            obj.insert("edits".to_string(), Value::Array(filtered));
                            map.insert("arguments".to_string(), Value::Object(obj));
                        }
                    }
                }
                Ok(Value::Null) => {
                    map.insert("arguments".to_string(), Value::Null);
                }
                Ok(_) if strict => {
                    return Err(
                        "arguments must be an object (received a JSON-encoded string)."
                            .to_string(),
                    );
                }
                Err(e) if strict => {
                    return Err(format!(
                        "arguments must be an object (received a string that failed to parse as JSON: {e})."
                    ));
                }
                _ => {}
            }
        }
    }

    if tool != "refactor" {
        return Ok(());
    }

    if let Some(Value::String(raw_edits)) = map.get("edits").cloned() {
        unwrap_edits_field_str(&raw_edits, strict, |parsed| {
            map.insert("edits".to_string(), parsed);
        })?;
    }
    if let Some(Value::Array(arr)) = map.get_mut("edits") {
        unwrap_edit_items(arr, strict)?;
    }

    if let Some(Value::Object(args_obj)) = map.get_mut("arguments") {
        if let Some(Value::String(raw_edits)) = args_obj.get("edits").cloned() {
            unwrap_edits_field_str(&raw_edits, strict, |parsed| {
                args_obj.insert("edits".to_string(), parsed);
            })?;
        }
        if let Some(Value::Array(arr)) = args_obj.get_mut("edits") {
            unwrap_edit_items(arr, strict)?;
        }
    }

    Ok(())
}

fn unwrap_edits_field_str(
    raw: &str,
    strict: bool,
    apply: impl FnOnce(Value),
) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed == "null" {
        apply(Value::Null);
        return Ok(());
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(v @ Value::Array(_)) => {
            apply(v);
            Ok(())
        }
        Ok(Value::Null) => {
            apply(Value::Null);
            Ok(())
        }
        Ok(_) if strict => Err(
            "arguments.edits must be an array (received a JSON-encoded string).".to_string(),
        ),
        Err(e) if strict => Err(format!(
            "arguments.edits must be an array (received a string that failed to parse as JSON: {e})."
        )),
        _ => Ok(()),
    }
}

pub(super) fn unwrap_edit_items(arr: &mut [Value], strict: bool) -> Result<(), String> {
    for (idx, item) in arr.iter_mut().enumerate() {
        if let Value::String(raw) = item {
            let trimmed = raw.trim();
            match serde_json::from_str::<Value>(trimmed) {
                Ok(v @ Value::Object(_)) => {
                    *item = v;
                }
                Ok(_) if strict => {
                    return Err(format!(
                        "arguments.edits[{idx}] must be an object (received a JSON-encoded string)."
                    ));
                }
                Err(e) if strict => {
                    return Err(format!(
                        "arguments.edits[{idx}] must be an object (received a string that failed to parse as JSON: {e})."
                    ));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Normalizes `refactor(operation="edit")` argument hoisting:
/// - top-level `edits` -> `arguments.edits` (when absent/null in `arguments`)
/// - per-item `path`/`file` -> `target` inside `arguments.edits[i]` (and top-level `edits[i]`)
/// - `arguments.target` | `arguments.path` | `arguments.file` -> top-level `target` (when absent/null/empty)
pub(super) fn hoist_refactor_edit_shapes(map: &mut Map<String, Value>) {
    if !is_refactor_edit_map(map) {
        return;
    }

    // 1. Move top-level `edits` -> `arguments.edits` when `arguments.edits` is absent or null.
    let args_missing_edits = map
        .get("arguments")
        .and_then(Value::as_object)
        .is_none_or(|a| a.get("edits").is_none_or(Value::is_null));
    if args_missing_edits && map.get("edits").is_some_and(|v| !v.is_null()) {
        if let Some(top_edits) = map.remove("edits") {
            let args_val = map
                .entry("arguments".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(args_obj) = args_val.as_object_mut() {
                args_obj.insert("edits".to_string(), top_edits);
            }
        }
    }

    // 2. Per-item `path`/`file` -> `target` inside `edits[i]`.
    if let Some(Value::Array(arr)) = map.get_mut("edits") {
        hoist_edit_item_targets(arr);
    }
    if let Some(Value::Object(args_obj)) = map.get_mut("arguments") {
        if let Some(Value::Array(arr)) = args_obj.get_mut("edits") {
            hoist_edit_item_targets(arr);
        }
    }

    // 3. Hoist `arguments.target` | `arguments.path` | `arguments.file` -> top-level `target`
    //    only when top-level `target` is absent, null, or whitespace-empty.
    let top_target_absent = !is_non_empty_str(map.get("target"));
    if top_target_absent {
        let hoisted = map
            .get_mut("arguments")
            .and_then(Value::as_object_mut)
            .and_then(|args_obj| {
                for key in ["target", "path", "file"] {
                    if let Some(val) = args_obj
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                    {
                        args_obj.remove(key);
                        return Some(val);
                    }
                }
                None
            });
        if let Some(tgt) = hoisted {
            map.insert("target".to_string(), Value::String(tgt));
        }
    }
}

fn hoist_edit_item_targets(arr: &mut [Value]) {
    for item in arr.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if is_non_empty_str(obj.get("target")) {
            continue;
        }
        for key in ["path", "file"] {
            if let Some(val) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
            {
                obj.remove(key);
                obj.insert("target".to_string(), Value::String(val));
                break;
            }
        }
    }
}

/// Validates a `refactor(operation="edit")` call for `backend` (`"rust"`, `"typescript"`, or `"csharp"`):
/// - Rejects (`Err`) ONLY selector arguments in `rejected_edit_args_for_backend(backend)` that change
///   which text is matched and would otherwise be silently ignored (e.g. `occurrence`/`lineHint` on C#).
/// - Lets all other unknown or backend-specific arguments pass through, returning `Ok(Some(hint))`
///   for keys outside `supported ∪ NEVER_HINT_EDIT_ARGS` (unknown typos or known-unsupported flags
///   like `registerMod` on TS/C#).
pub fn validate_edit_args_for_backend(
    backend: &str,
    params: &Value,
) -> Result<Option<String>, String> {
    let supported = supported_edit_args_for_backend(backend);
    if supported.is_empty() {
        return Ok(None);
    }
    let rejected = rejected_edit_args_for_backend(backend);

    let mut keys: Vec<&str> = Vec::new();
    if let Some(args_obj) = params.get("arguments").and_then(Value::as_object) {
        collect_non_null_keys(args_obj, &mut keys);
        if let Some(edits) = args_obj.get("edits").and_then(Value::as_array) {
            for item in edits {
                if let Some(item_obj) = item.as_object() {
                    collect_non_null_keys(item_obj, &mut keys);
                }
            }
        }
    }
    if let Some(edits) = params.get("edits").and_then(Value::as_array) {
        for item in edits {
            if let Some(item_obj) = item.as_object() {
                collect_non_null_keys(item_obj, &mut keys);
            }
        }
    }
    keys.sort_unstable();
    keys.dedup();

    if let Some(&bad_selector) = keys.iter().find(|k| rejected.contains(k)) {
        return Err(unsupported_argument_error(backend, bad_selector));
    }

    let ignored: Vec<&str> = keys
        .into_iter()
        .filter(|k| !supported.contains(k) && !NEVER_HINT_EDIT_ARGS.contains(k))
        .collect();
    if ignored.is_empty() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "Ignored unsupported {backend} edit argument(s): {}.",
            ignored.join(", ")
        )))
    }
}

fn collect_non_null_keys<'a>(obj: &'a Map<String, Value>, out: &mut Vec<&'a str>) {
    for (k, v) in obj {
        if !v.is_null() {
            out.push(k.as_str());
        }
    }
}

fn unsupported_argument_error(backend: &str, arg: &str) -> String {
    format!(
        "UNSUPPORTED_ARGUMENT: {backend} edit does not support {arg}. \
Alternative: use a line range target (file:start-end) or include more unique surrounding text in oldText."
    )
}
