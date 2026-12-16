//! Centralized incoming MCP tool argument normalization.
//!
//! Guards against common LLM serialization quirks observed in production telemetry:
//! 1. `arguments` / `arguments.edits` / `edits[i]` sent as JSON-encoded strings.
//! 2. `arguments` sent as `null` or `[null]` (dropped client payload detection + flat promotion).
//! 3. Flat edit fields (`oldText`, `newText`, `code`, `edits`, etc.) passed at top level,
//!    and `arguments.target` / `path` / `file` hoisting for `refactor(operation="edit")`.
//! 4. Single-colon file+symbol syntax (`path/foo.rs:my_fn`) instead of double-colon (`path/foo.rs::my_fn`).

mod coerce;
mod edit_shapes;
mod question_shapes;
mod rename_hint;

pub use edit_shapes::{
    capabilities_backends_json, is_refactor_edit_params, rejected_edit_args_for_backend,
    supported_edit_args_for_backend, validate_edit_args_for_backend,
};
pub use rename_hint::{detect_manual_rename_hint, detect_rename_pair_from_edits};

use serde_json::{Map, Value};

use crate::types::AgentResult;

const REFACTOR_ARG_KEYS: &[&str] = &[
    "code",
    "oldText",
    "old_text",
    "newText",
    "new_text",
    "content",
    "position",
    "action",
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
    "line_hint",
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
    if let Err(err) = normalize_inner(tool_name, params, false) {
        eprintln!("[semantic] normalize warning: {}", err.summary);
    }
}

/// Normalizes tool arguments and rejects dropped payloads or malformed JSON-string payloads
/// before hub routing.
pub fn normalize_and_validate_tool_arguments(
    tool_name: &str,
    params: &mut Value,
) -> Result<(), Box<AgentResult>> {
    normalize_inner(tool_name, params, true)
}

fn normalize_inner(
    tool_name: &str,
    params: &mut Value,
    strict: bool,
) -> Result<(), Box<AgentResult>> {
    let Some(map) = params.as_object_mut() else {
        return Ok(());
    };
    let tool = tool_name.to_ascii_lowercase();

    // 1. Unwrap stringified JSON `arguments`, `edits`, and `edits[i]`.
    if let Err(msg) = edit_shapes::unwrap_json_strings(&tool, map, strict) {
        return Err(Box::new(AgentResult::error(msg)));
    }

    // 2. Detect client-dropped payloads before removing null / [null] placeholders.
    let dropped_res = edit_shapes::detect_dropped_payload(&tool, map);
    if strict {
        if let Some(err_res) = dropped_res {
            return Err(Box::new(err_res));
        }
    }

    // 3. Sanitize null / array `arguments` when NOT a dropped payload (e.g. flat fields exist).
    if dropped_res.is_none() {
        if let Some(raw_args) = map.get("arguments").cloned() {
            match raw_args {
                Value::Null => {
                    map.remove("arguments");
                }
                Value::Array(mut arr) => {
                    if tool == "refactor" {
                        if let Err(msg) = edit_shapes::unwrap_edit_items(&mut arr, strict) {
                            return Err(Box::new(AgentResult::error(msg)));
                        }
                    }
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
    }

    // 4. For `refactor`, promote flat top-level edit keys into `arguments` when absent/null there,
    //    then hoist `arguments.target|path|file`, top-level `edits`, and `edits[i].path|file`.
    if tool == "refactor" {
        let mut to_promote: Vec<(String, Value)> = Vec::new();
        for &key in REFACTOR_ARG_KEYS {
            if key == "edits" {
                continue;
            }
            if let Some(val) = map.get(key) {
                if val.is_null() {
                    continue;
                }
                // Top-level `format: "json"|"compact"|"text"` is MCP output format, not formatter bool.
                if key == "format" && !is_bool_or_bool_str(val) {
                    continue;
                }
                to_promote.push((key.to_string(), val.clone()));
            }
        }
        if !to_promote.is_empty() {
            let args_val = map
                .entry("arguments".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(args_obj) = args_val.as_object_mut() {
                for (k, v) in to_promote {
                    if args_obj.get(&k).is_none_or(Value::is_null) {
                        args_obj.insert(k, v);
                    }
                }
            }
        }
        edit_shapes::hoist_refactor_edit_shapes(map);
    }

    // 4b. For `read`, normalize `questions` (JSON-string unwrap, `kind` -> `view`,
    //     target/targets wrapping/unwrapping per view, single-colon file:symbol).
    if tool == "read" {
        if let Err(msg) = question_shapes::normalize_read_questions(map, strict) {
            return Err(Box::new(AgentResult::error(msg)));
        }
    }

    // 5. Normalize single-colon `path/file.rs:symbol_ident` -> `path/file.rs::symbol_ident`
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
        if tool == "refactor" {
            if let Some(Value::Object(args_obj)) = map.get_mut("arguments") {
                if let Some(Value::Array(arr)) = args_obj.get_mut("edits") {
                    for item in arr.iter_mut() {
                        if let Some(obj) = item.as_object_mut() {
                            if let Some(Value::String(s)) = obj.get("target") {
                                if let Some(fixed) = normalize_single_colon_file_symbol(s) {
                                    obj.insert("target".to_string(), Value::String(fixed));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 6. Coerce string-encoded scalars (`"12"` -> `12`, `"true"` -> `true`, `"2"` -> `2`,
    //    `verify` modes, stringified `search.queries` items) into canonical JSON types.
    coerce::coerce_tool_scalar_types(&tool, map);

    Ok(())
}

fn is_bool_or_bool_str(val: &Value) -> bool {
    val.is_boolean()
        || val.as_str().is_some_and(|s| {
            matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "false")
        })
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
        || crate::types::starts_with_ascii_ci(trimmed, "artifact://")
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

    #[test]
    fn hoists_arguments_target_path_file_for_refactor_edit_only() {
        let mut p = json!({
            "operation": "edit",
            "arguments": {
                "target": "crates/rdaw-ai/tests/ai_suite/main.rs",
                "oldText": "mod stage3_ai;",
                "newText": "mod stage3_ai;\nmod studio_acceptance;"
            },
            "mode": "apply"
        });
        normalize_and_validate_tool_arguments("refactor", &mut p).unwrap();
        assert_eq!(p["target"], "crates/rdaw-ai/tests/ai_suite/main.rs");
        assert!(p["arguments"].get("target").is_none());

        let mut p_path = json!({
            "operation": "edit",
            "arguments": { "path": "src/a.rs", "oldText": "a", "newText": "b" }
        });
        normalize_and_validate_tool_arguments("refactor", &mut p_path).unwrap();
        assert_eq!(p_path["target"], "src/a.rs");

        let mut p_file = json!({
            "operation": "edit",
            "arguments": { "file": "src/b.rs", "oldText": "a", "newText": "b" }
        });
        normalize_and_validate_tool_arguments("refactor", &mut p_file).unwrap();
        assert_eq!(p_file["target"], "src/b.rs");

        // Does not overwrite existing top-level target.
        let mut p_keep = json!({
            "operation": "edit",
            "target": "src/top.rs",
            "arguments": { "target": "src/inner.rs", "oldText": "a", "newText": "b" }
        });
        normalize_and_validate_tool_arguments("refactor", &mut p_keep).unwrap();
        assert_eq!(p_keep["target"], "src/top.rs");

        // Does not hoist for non-edit refactor operations.
        let mut p_rename = json!({
            "operation": "rename",
            "arguments": { "target": "should_not_hoist", "newName": "b" }
        });
        normalize_and_validate_tool_arguments("refactor", &mut p_rename).unwrap();
        assert!(p_rename.get("target").is_none());

        // Hoists per-item path/file -> target inside arguments.edits[i] and top-level edits -> arguments.edits.
        let mut p_batch = json!({
            "operation": "edit",
            "edits": [
                { "path": "src/one.rs", "oldText": "x", "newText": "y" },
                { "file": "src/two.rs", "oldText": "x", "newText": "y" }
            ]
        });
        normalize_and_validate_tool_arguments("refactor", &mut p_batch).unwrap();
        assert!(p_batch.get("edits").is_none());
        assert_eq!(p_batch["arguments"]["edits"][0]["target"], "src/one.rs");
        assert_eq!(p_batch["arguments"]["edits"][1]["target"], "src/two.rs");
    }

    #[test]
    fn unwraps_json_strings_and_reports_item_parse_failures() {
        let mut p = json!({
            "operation": "edit",
            "arguments": {
                "edits": "[{\"path\":\"src/lib.rs\",\"oldText\":\"a\",\"newText\":\"b\"}]"
            }
        });
        normalize_and_validate_tool_arguments("refactor", &mut p).unwrap();
        assert_eq!(p["arguments"]["edits"][0]["target"], "src/lib.rs");

        let mut p_items = json!({
            "operation": "edit",
            "arguments": {
                "edits": [
                    "{\"file\":\"src/lib.rs\",\"oldText\":\"a\",\"newText\":\"b\"}"
                ]
            }
        });
        normalize_and_validate_tool_arguments("refactor", &mut p_items).unwrap();
        assert_eq!(p_items["arguments"]["edits"][0]["target"], "src/lib.rs");

        let mut p_bad = json!({
            "operation": "edit",
            "arguments": {
                "edits": ["{not valid json"]
            }
        });
        let err = normalize_and_validate_tool_arguments("refactor", &mut p_bad).unwrap_err();
        assert!(err.summary.contains("arguments.edits[0] must be an object"), "{}", err.summary);
        assert!(err.summary.contains("string"), "{}", err.summary);
    }

    #[test]
    fn detects_dropped_client_payloads_for_refactor_and_read() {
        let mut ref_drop = json!({
            "operation": "edit",
            "arguments": [null],
            "target": null,
            "edits": null
        });
        let err = normalize_and_validate_tool_arguments("refactor", &mut ref_drop).unwrap_err();
        assert!(err.summary.contains("arguments=[null]"), "{}", err.summary);
        assert!(err.summary.contains("target=null"), "{}", err.summary);
        assert_eq!(err.data.as_ref().unwrap()["clientPayloadDropped"], true);

        let mut read_drop = json!({ "targets": [null] });
        let r_err = normalize_and_validate_tool_arguments("read", &mut read_drop).unwrap_err();
        assert!(r_err.summary.contains("targets=[null]"), "{}", r_err.summary);
        assert_eq!(r_err.data.as_ref().unwrap()["clientPayloadDropped"], true);
    }

    #[test]
    fn rename_hint_pure_detector_handles_positive_and_negative_cases() {
        // Positive: 2 edits renaming old_fn -> new_fn.
        assert_eq!(
            detect_rename_pair_from_edits(&[
                ("let x = old_fn(a);", "let x = new_fn(a);"),
                ("pub fn old_fn(v: i32) -> i32 {", "pub fn new_fn(v: i32) -> i32 {"),
            ]),
            Some(("old_fn".to_string(), "new_fn".to_string()))
        );

        // Positive: 1 edit with >= 2 occurrences of the same identifier substitution.
        assert_eq!(
            detect_rename_pair_from_edits(&[(
                "let a = compute_gain(1) + compute_gain(2);",
                "let a = calc_gain(1) + calc_gain(2);"
            )]),
            Some(("compute_gain".to_string(), "calc_gain".to_string()))
        );

        // Negative: single one-off substitution.
        assert_eq!(
            detect_rename_pair_from_edits(&[("let x = old_fn(a);", "let x = new_fn(a);")]),
            None
        );

        // Negative: mixed logic / literal edit.
        assert_eq!(
            detect_rename_pair_from_edits(&[
                ("let x = old_fn(1);", "let x = new_fn(1);"),
                ("let y = old_fn(2);", "let y = new_fn(3);"),
            ]),
            None
        );

        // Negative: statement added.
        assert_eq!(
            detect_rename_pair_from_edits(&[
                ("old_fn();", "new_fn();"),
                ("old_fn();", "new_fn(); extra();"),
            ]),
            None
        );

        // Negative: string literal change.
        assert_eq!(
            detect_rename_pair_from_edits(&[
                ("let a = \"old_fn\";", "let a = \"new_fn\";"),
                ("let b = \"old_fn\";", "let b = \"new_fn\";"),
            ]),
            None
        );
    }

    #[test]
    fn backend_edit_validation_allows_verify_and_only_rejects_selector_args() {
        // C# allows verify/verifyTimeoutSec/format/workspace/mode/path/file without error or hint.
        let cs_ok = json!({
            "operation": "edit",
            "target": "Program.cs",
            "arguments": {
                "oldText": "=> 42;",
                "newText": "=> 99;",
                "verify": false,
                "verifyTimeoutSec": 22,
                "format": false,
                "autoImport": false,
                "workspace": ".",
                "mode": "apply",
                "path": "Program.cs",
                "file": "Program.cs"
            }
        });
        assert_eq!(validate_edit_args_for_backend("csharp", &cs_ok), Ok(None));

        // C# rejects occurrence / lineHint / line_hint.
        for bad_key in ["occurrence", "lineHint", "line_hint"] {
            let mut cs_bad = json!({
                "operation": "edit",
                "target": "Program.cs",
                "arguments": { "oldText": "=> 42;", "newText": "=> 99;" }
            });
            cs_bad["arguments"][bad_key] = json!(2);
            let err = validate_edit_args_for_backend("csharp", &cs_bad).unwrap_err();
            assert!(
                err.starts_with(&format!("UNSUPPORTED_ARGUMENT: csharp edit does not support {bad_key}")),
                "{err}"
            );
        }

        // Known-unsupported non-selector arg (e.g. registerMod on TS/C#) -> Ok(Some(Ignored hint)).
        let ts_reg = json!({
            "operation": "edit",
            "target": "src/a.ts",
            "arguments": { "oldText": "a", "newText": "b", "registerMod": true }
        });
        let hint = validate_edit_args_for_backend("typescript", &ts_reg)
            .unwrap()
            .expect("expected Ignored hint for registerMod on typescript");
        assert!(hint.contains("Ignored") && hint.contains("registerMod"), "{hint}");

        // Unknown typo key on Rust -> Ok(Some(Ignored hint)).
        let rust_unknown = json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "arguments": { "oldText": "a", "newText": "b", "customTypoFlag": 1 }
        });
        let r_hint = validate_edit_args_for_backend("rust", &rust_unknown)
            .unwrap()
            .expect("expected Ignored hint for unknown key on rust");
        assert!(r_hint.contains("Ignored") && r_hint.contains("customTypoFlag"), "{r_hint}");
    }

    #[test]
    fn normalizes_read_questions_json_string_target_wrapping_and_kind_fallback() {
        let mut p = json!({
            "questions": "[{\"id\":\"q1\",\"kind\":\"connect\",\"target\":\"src/a.rs:foo\"},{\"id\":\"q2\",\"view\":\"timeline\",\"targets\":[\"bar\"]},{\"id\":\"q3\",\"kind\":\"shape\",\"target\":\"MyType\"}]"
        });
        normalize_and_validate_tool_arguments("read", &mut p).unwrap();
        let arr = p["questions"].as_array().unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0]["view"], "connect");
        assert_eq!(arr[0]["targets"], json!(["src/a.rs::foo"]));
        assert!(arr[0].get("target").is_none());
        assert_eq!(arr[1]["view"], "timeline");
        assert_eq!(arr[1]["target"], "bar");
        assert!(arr[1].get("targets").is_none());
        assert_eq!(arr[2]["view"], "shape");
        assert_eq!(arr[2]["targets"], json!(["MyType"]));
    }

    #[test]
    fn coerces_string_encoded_scalars_into_canonical_json_types() {
        let mut edit_p = json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "format": "json",
            "arguments": {
                "oldText": "a",
                "newText": "b",
                "occurrence": "2",
                "lineHint": "12",
                "verify": "false",
                "verifyTimeoutSec": "15",
                "autoImport": "true",
                "format": "false",
                "edits": [
                    { "target": "src/a.rs", "oldText": "x", "newText": "y", "occurrence": "ALL", "lineHint": "7", "create": "false", "overwrite": "true" }
                ]
            }
        });
        normalize_and_validate_tool_arguments("refactor", &mut edit_p).unwrap();
        assert_eq!(edit_p["format"], "json");
        assert_eq!(edit_p["arguments"]["occurrence"], 2);
        assert_eq!(edit_p["arguments"]["lineHint"], 12);
        assert_eq!(edit_p["arguments"]["verify"], false);
        assert_eq!(edit_p["arguments"]["verifyTimeoutSec"], 15);
        assert_eq!(edit_p["arguments"]["autoImport"], true);
        assert_eq!(edit_p["arguments"]["format"], false);
        assert_eq!(edit_p["arguments"]["edits"][0]["occurrence"], "all");
        assert_eq!(edit_p["arguments"]["edits"][0]["lineHint"], 7);
        assert_eq!(edit_p["arguments"]["edits"][0]["create"], false);
        assert_eq!(edit_p["arguments"]["edits"][0]["overwrite"], true);

        for (raw, expected) in [
            (json!("true"), json!(true)),
            (json!("false"), json!(false)),
            (json!("none"), json!(false)),
            (json!("off"), json!(false)),
            (json!("LSP"), json!("lsp")),
            (json!("cargo"), json!("cargo")),
            (json!("Semantic"), json!("semantic")),
            (json!(true), json!(true)),
            (json!(false), json!(false)),
        ] {
            let mut p = json!({ "operation": "edit", "target": "src/lib.rs", "arguments": { "oldText": "a", "newText": "b", "verify": raw } });
            normalize_and_validate_tool_arguments("refactor", &mut p).unwrap();
            assert_eq!(p["arguments"]["verify"], expected);
        }

        let mut read_p = json!({
            "target": "src/lib.rs",
            "depth": "3",
            "budget": "4096",
            "limit": "25",
            "offset": "10",
            "startLine": "1",
            "endLine": "50",
            "contextLines": "4",
            "maxLines": "80",
            "dedup": "false",
            "force": "true",
            "verify": "true",
            "excludeTests": "true",
            "questions": [
                { "id": "q1", "view": "connect", "targets": ["a", "b"], "depth": "5", "verify": "true", "excludeTests": "false" }
            ]
        });
        normalize_and_validate_tool_arguments("read", &mut read_p).unwrap();
        assert_eq!(read_p["depth"], 3);
        assert_eq!(read_p["budget"], 4096);
        assert_eq!(read_p["limit"], 25);
        assert_eq!(read_p["offset"], 10);
        assert_eq!(read_p["startLine"], 1);
        assert_eq!(read_p["endLine"], 50);
        assert_eq!(read_p["contextLines"], 4);
        assert_eq!(read_p["maxLines"], 80);
        assert_eq!(read_p["dedup"], false);
        assert_eq!(read_p["force"], true);
        assert_eq!(read_p["verify"], true);
        assert_eq!(read_p["excludeTests"], true);
        assert_eq!(read_p["questions"][0]["depth"], 5);
        assert_eq!(read_p["questions"][0]["verify"], true);
        assert_eq!(read_p["questions"][0]["excludeTests"], false);

        let mut search_p = json!({
            "queries": ["plain_ident", "{\"query\":\"foo\",\"kind\":\"symbol\"}"],
            "limit": "15",
            "offset": "5",
            "budget": "8000"
        });
        normalize_and_validate_tool_arguments("search", &mut search_p).unwrap();
        assert_eq!(search_p["limit"], 15);
        assert_eq!(search_p["offset"], 5);
        assert_eq!(search_p["budget"], 8000);
        assert_eq!(search_p["queries"][0], "plain_ident");
        assert_eq!(search_p["queries"][1], json!({"query": "foo", "kind": "symbol"}));

        let mut build_p = json!({
            "action": "test",
            "arguments": { "fmt": "true", "noRun": "false" }
        });
        normalize_and_validate_tool_arguments("build", &mut build_p).unwrap();
        assert_eq!(build_p["arguments"]["fmt"], true);
        assert_eq!(build_p["arguments"]["noRun"], false);
    }
}
