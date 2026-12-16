use std::fs;
use std::path::Path;

use serde_json::json;

use semantic::format::render_compact;
use semantic::hub::Hub;
use semantic::mcp::handle_tool_call_with_cache;
use semantic::normalize::{
    detect_rename_pair_from_edits, rejected_edit_args_for_backend, supported_edit_args_for_backend,
    validate_edit_args_for_backend,
};

fn create_minimal_rust_crate(root: &Path, pkg_name: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn legacy_compute(x: i32) -> i32 {\n    x + 1\n}\n\npub fn caller() -> i32 {\n    legacy_compute(10)\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/other.rs"),
        "pub fn other_call() -> i32 {\n    crate::legacy_compute(20)\n}\n",
    )
    .unwrap();
}

#[tokio::test]
async fn wave10_edit_hoisting_applies_end_to_end_on_rust_crate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_crate(root, "w10_hoist_demo");
    fs::write(root.join("src/lib.rs"), "mod stage3_ai;\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Exact Antigravity pattern: `target` placed inside `arguments` without top-level `target`.
    let res = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "arguments": {
                    "target": "src/lib.rs",
                    "oldText": "mod stage3_ai;",
                    "newText": "mod stage3_ai;\nmod studio_acceptance;",
                    "verify": false,
                    "autoImport": false
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "hoisted target edit failed: {}", res.summary);
    let lib_after = fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(
        lib_after.contains("mod studio_acceptance;"),
        "expected edit to apply via hoisted arguments.target:\n{lib_after}"
    );

    // 2. Hoisted `arguments.path` and per-item `file` inside top-level `edits`.
    let res_path = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "arguments": {
                    "path": "src/other.rs",
                    "oldText": "crate::legacy_compute(20)",
                    "newText": "crate::legacy_compute(30)",
                    "verify": false,
                    "autoImport": false
                }
            }),
        )
        .await;
    assert_eq!(res_path.status, "ok", "hoisted arguments.path failed: {}", res_path.summary);
    assert!(fs::read_to_string(root.join("src/other.rs")).unwrap().contains("30"));

    let res_batch = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "edits": [
                    { "file": "src/other.rs", "oldText": "30", "newText": "40" }
                ],
                "arguments": { "verify": false, "autoImport": false }
            }),
        )
        .await;
    assert_eq!(res_batch.status, "ok", "hoisted item file failed: {}", res_batch.summary);
    assert!(fs::read_to_string(root.join("src/other.rs")).unwrap().contains("40"));

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_json_string_arguments_edits_and_items_unwrap_or_explain_failures() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_crate(root, "w10_json_strs");

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. JSON-stringified `arguments` with hoisted `target` + `edits` array string + item string.
    let ok1 = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "arguments": "{\"target\":\"src/lib.rs\",\"oldText\":\"x + 1\",\"newText\":\"x + 2\",\"verify\":false,\"autoImport\":false}"
            }),
        )
        .await;
    assert_eq!(ok1.status, "ok", "stringified arguments failed: {}", ok1.summary);
    assert!(fs::read_to_string(root.join("src/lib.rs")).unwrap().contains("x + 2"));

    let ok2 = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "autoImport": false,
                    "edits": "[{\"path\":\"src/lib.rs\",\"oldText\":\"x + 2\",\"newText\":\"x + 3\"}]"
                }
            }),
        )
        .await;
    assert_eq!(ok2.status, "ok", "stringified edits array failed: {}", ok2.summary);
    assert!(fs::read_to_string(root.join("src/lib.rs")).unwrap().contains("x + 3"));

    let ok3 = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "autoImport": false,
                    "edits": [
                        "{\"file\":\"src/lib.rs\",\"oldText\":\"x + 3\",\"newText\":\"x + 4\"}"
                    ]
                }
            }),
        )
        .await;
    assert_eq!(ok3.status, "ok", "stringified edits[0] item failed: {}", ok3.summary);
    assert!(fs::read_to_string(root.join("src/lib.rs")).unwrap().contains("x + 4"));

    // 2. Malformed JSON string in `arguments.edits[0]` keeps current error and states item + string.
    let bad_item = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "arguments": {
                    "edits": ["{not-json"]
                }
            }),
        )
        .await;
    assert_eq!(bad_item.status, "error");
    assert!(
        bad_item.summary.contains("arguments.edits[0] must be an object")
            && bad_item.summary.contains("string"),
        "unexpected parse error summary: {}",
        bad_item.summary
    );

    let bad_edits = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "arguments": { "edits": "[bad" }
            }),
        )
        .await;
    assert_eq!(bad_edits.status, "error");
    assert!(
        bad_edits.summary.contains("arguments.edits must be an array")
            && bad_edits.summary.contains("string"),
        "unexpected edits parse error summary: {}",
        bad_edits.summary
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_dropped_payload_errors_for_refactor_and_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_crate(root, "w10_dropped_payload");

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Exact Antigravity dropped payload shapes for `refactor`.
    for payload in [
        json!({
            "name": "refactor",
            "arguments": {
                "operation": "edit",
                "arguments": [null],
                "target": null,
                "edits": null
            }
        }),
        json!({
            "name": "refactor",
            "arguments": {
                "operation": "edit",
                "arguments": [null],
                "edits": [null]
            }
        }),
        json!({
            "name": "refactor",
            "arguments": {
                "operation": "edit",
                "arguments": null,
                "target": null
            }
        }),
        json!({
            "name": "refactor",
            "arguments": {
                "operation": "edit",
                "arguments": [],
                "target": ""
            }
        }),
    ] {
        let rpc = handle_tool_call_with_cache(&hub, None, json!(1), payload).await;
        assert_eq!(rpc["result"]["isError"], true);
        let text = rpc["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("client most likely dropped")
                && text.contains("target=null")
                && text.contains("split into smaller calls"),
            "missing dropped-payload explanation:\n{text}"
        );
    }

    // 2. Direct hub check verifies telemetry marker `clientPayloadDropped: true`.
    let direct_ref = hub
        .dispatch(
            "refactor",
            json!({ "operation": "edit", "arguments": [null], "target": null, "edits": null }),
        )
        .await;
    assert_eq!(direct_ref.status, "error");
    assert_eq!(direct_ref.data.as_ref().unwrap()["clientPayloadDropped"], true);

    // 3. `read` with `targets: [null]` returns dropped-payload explanation and renders cleanly.
    let direct_read = hub.dispatch("read", json!({ "targets": [null] })).await;
    assert_eq!(direct_read.status, "error");
    assert_eq!(direct_read.data.as_ref().unwrap()["clientPayloadDropped"], true);
    let compact_read = render_compact("read", &direct_read);
    assert!(
        compact_read.contains("targets=[null]")
            && compact_read.contains("client most likely dropped")
            && !compact_read.contains("clientPayloadDropped"),
        "expected clean compact dropped-payload error for read:\n{compact_read}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_rename_hint_emitted_on_repeated_ident_sub_and_suppressed_otherwise() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_crate(root, "w10_rename_hint");
    fs::write(
        root.join("src/lib.rs"),
        "pub fn legacy_compute(x: i32) -> i32 {\n    x + 1\n}\n\npub fn caller() -> i32 {\n    legacy_compute(10) + legacy_compute(20)\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Positive (preview batch of 2 pure identifier edits): emits HINTS recommending rename.
    let preview_batch = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "preview",
                "arguments": {
                    "edits": [
                        {
                            "target": "src/lib.rs",
                            "oldText": "pub fn legacy_compute(x: i32) -> i32 {",
                            "newText": "pub fn modern_compute(x: i32) -> i32 {"
                        },
                        {
                            "target": "src/other.rs",
                            "oldText": "crate::legacy_compute(20)",
                            "newText": "crate::modern_compute(20)"
                        }
                    ]
                }
            }),
        )
        .await;
    assert_eq!(preview_batch.status, "ok", "{}", preview_batch.summary);
    let compact_preview = render_compact("refactor", &preview_batch);
    assert!(
        compact_preview.contains("HINTS:")
            && compact_preview.contains("These edits look like renaming `legacy_compute` to `modern_compute` by hand.")
            && compact_preview.contains("refactor(operation=\"rename\", target=\"legacy_compute\", arguments={newName:\"modern_compute\"})"),
        "expected rename hint in preview compact output:\n{compact_preview}"
    );

    // 2. Positive (apply single edit with >=2 occurrences of legacy_compute -> modern_compute).
    let apply_multi_occ = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "oldText": "legacy_compute(10) + legacy_compute(20)",
                    "newText": "modern_compute(10) + modern_compute(20)",
                    "verify": false,
                    "autoImport": false
                }
            }),
        )
        .await;
    assert_eq!(apply_multi_occ.status, "ok", "{}", apply_multi_occ.summary);
    let compact_apply = render_compact("refactor", &apply_multi_occ);
    assert!(
        compact_apply.contains("renaming `legacy_compute` to `modern_compute`"),
        "expected rename hint on apply with 2 occurrences:\n{compact_apply}"
    );

    // 3. Negative: single one-off substitution (1 edit, 1 occurrence) -> NO rename hint.
    let single_one_off = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/other.rs",
                "mode": "preview",
                "arguments": {
                    "oldText": "crate::legacy_compute(20)",
                    "newText": "crate::modern_compute(20)"
                }
            }),
        )
        .await;
    assert_eq!(single_one_off.status, "ok", "{}", single_one_off.summary);
    assert!(
        !render_compact("refactor", &single_one_off).contains("renaming `legacy_compute`"),
        "single one-off substitution must NOT trigger rename hint"
    );

    // 4. Negative: mixed logic edit (identifier + literal change).
    assert_eq!(
        detect_rename_pair_from_edits(&[
            ("legacy_compute(10)", "modern_compute(10)"),
            ("legacy_compute(20)", "modern_compute(99)"),
        ]),
        None
    );

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn wave10_backend_parity_ts_selectors_csharp_unsupported_arg_and_capabilities() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Mixed TypeScript + C# workspace to verify hub routing, TS parity, C# UNSUPPORTED_ARGUMENT, and capabilities.
    fs::create_dir_all(root.join("web/src")).unwrap();
    fs::write(
        root.join("web/package.json"),
        r#"{"name":"web","devDependencies":{"typescript":"^5.0.0"}}"#,
    )
    .unwrap();
    fs::write(root.join("web/tsconfig.json"), "{}\n").unwrap();
    let ts_path = root.join("web/src/dup.ts");
    let ts_original = "export function a(): number {\n  return 42;\n}\n\nexport function b(): number {\n  return 42;\n}\n";
    fs::write(&ts_path, ts_original).unwrap();

    fs::create_dir_all(root.join("dotnet")).unwrap();
    fs::write(
        root.join("dotnet/App.csproj"),
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\n",
    )
    .unwrap();
    fs::write(
        root.join("dotnet/Program.cs"),
        "class Program {\n    static int A() => 42;\n    static int B() => 42;\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. TypeScript edit selectors through Hub in preview mode.
    for (args, expected_hunk1, expected_hunk2, expected_line) in [
        (
            json!({ "oldText": "return 42;", "newText": "return 1;", "occurrence": 1 }),
            "@@ -1,3",
            "@@ -1,3",
            "+  return 1;",
        ),
        (
            json!({ "oldText": "return 42;", "newText": "return 2;", "occurrence": 2 }),
            "@@ -5,3",
            "@@ -5,3",
            "+  return 2;",
        ),
        (
            json!({ "oldText": "return 42;", "newText": "return 3;", "occurrence": "all" }),
            "@@ -1,3",
            "@@ -5,3",
            "+  return 3;",
        ),
        (
            json!({ "oldText": "return 42;", "newText": "return 6;", "lineHint": 6 }),
            "@@ -5,3",
            "@@ -5,3",
            "+  return 6;",
        ),
    ] {
        let res = hub
            .dispatch(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "web/src/dup.ts",
                    "mode": "preview",
                    "arguments": args
                }),
            )
            .await;
        assert_eq!(res.status, "ok", "TS selector preview failed: {}", res.summary);
        let diff_str = res.data.as_ref().unwrap()["diff"].to_string();
        assert!(
            diff_str.contains(expected_hunk1)
                && diff_str.contains(expected_hunk2)
                && diff_str.contains(expected_line),
            "diff={diff_str}"
        );
    }
    assert_eq!(
        fs::read_to_string(&ts_path).unwrap(),
        ts_original,
        "preview must never write to disk"
    );

    // 2. C# edit: `verify: false` is allowed with zero error/hint; `occurrence` / `lineHint` -> UNSUPPORTED_ARGUMENT.
    assert_eq!(
        validate_edit_args_for_backend(
            "csharp",
            &json!({
                "operation": "edit",
                "target": "dotnet/Program.cs",
                "arguments": { "oldText": "=> 42;", "newText": "=> 99;", "verify": false }
            })
        ),
        Ok(None)
    );
    for unsupported_arg in [
        json!({ "oldText": "=> 42;", "newText": "=> 99;", "occurrence": 2 }),
        json!({ "oldText": "=> 42;", "newText": "=> 99;", "lineHint": 3 }),
    ] {
        let res = hub
            .dispatch(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "dotnet/Program.cs",
                    "mode": "preview",
                    "arguments": unsupported_arg
                }),
            )
            .await;
        assert_eq!(res.status, "error");
        assert!(
            res.summary.starts_with("UNSUPPORTED_ARGUMENT: csharp edit does not support")
                && res.summary.contains("Alternative: use a line range target (file:start-end)"),
            "unexpected C# unsupported-argument diagnostic: {}",
            res.summary
        );
    }

    // 3. TS edit with `registerMod: true` succeeds with an `Ignored` hint in HINTS.
    let ts_reg = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "web/src/dup.ts",
                "mode": "preview",
                "arguments": {
                    "oldText": "export function a(): number {\n  return 42;\n}",
                    "newText": "export function a(): number {\n  return 100;\n}",
                    "registerMod": true
                }
            }),
        )
        .await;
    assert_eq!(ts_reg.status, "ok", "TS edit with registerMod should pass: {}", ts_reg.summary);
    let ts_reg_compact = render_compact("refactor", &ts_reg);
    assert!(
        ts_reg_compact.contains("HINTS:")
            && ts_reg_compact.contains("Ignored")
            && ts_reg_compact.contains("registerMod"),
        "expected Ignored hint for registerMod on TS:\n{ts_reg_compact}"
    );

    // 4. Rust edit with an unknown key succeeds with an `Ignored` hint in HINTS.
    fs::create_dir_all(root.join("rs_app/src")).unwrap();
    fs::write(
        root.join("rs_app/Cargo.toml"),
        "[package]\nname = \"w10_unknown_arg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("rs_app/src/lib.rs"),
        "pub fn demo() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    let hub_rs = Hub::discover(Some(&root.join("rs_app")), None).unwrap();
    let rs_unknown = hub_rs
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "preview",
                "arguments": {
                    "oldText": "    1",
                    "newText": "    2",
                    "bogusExtraArg": true
                }
            }),
        )
        .await;
    assert_eq!(rs_unknown.status, "ok", "Rust edit with unknown key should pass: {}", rs_unknown.summary);
    let rs_unknown_compact = render_compact("refactor", &rs_unknown);
    assert!(
        rs_unknown_compact.contains("HINTS:")
            && rs_unknown_compact.contains("Ignored")
            && rs_unknown_compact.contains("bogusExtraArg"),
        "expected Ignored hint for unknown key on Rust:\n{rs_unknown_compact}"
    );
    hub_rs.shutdown().await;

    // 5. `workspace(action="capabilities")` exposes both supported and rejected edit arg tables per backend.
    let caps = hub
        .dispatch("workspace", json!({ "action": "capabilities" }))
        .await;
    assert_eq!(caps.status, "ok");
    let data = caps.data.as_ref().unwrap();
    for backend in ["rust", "typescript", "csharp"] {
        let listed: Vec<&str> = data["backends"][backend]["refactorEditArguments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(listed, supported_edit_args_for_backend(backend));
        let rejected: Vec<&str> = data["backends"][backend]["rejectedRefactorEditArguments"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(rejected, rejected_edit_args_for_backend(backend));
    }

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn wave11_string_encoded_occurrence_and_verify_match_typed_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"w11_str_scalars\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(
        &lib_rs,
        "pub fn first() -> i32 {\n    42\n}\n\npub fn second() -> i32 {\n    42\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Hub-level apply edit with stringified `occurrence: "2"`, `verify: "false"`, `autoImport: "false"`.
    let rpc = handle_tool_call_with_cache(
        &hub,
        None,
        json!(1),
        json!({
            "name": "refactor",
            "arguments": {
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "format": "json",
                "arguments": {
                    "oldText": "    42",
                    "newText": "    99",
                    "occurrence": "2",
                    "verify": "false",
                    "autoImport": "false"
                }
            }
        }),
    )
    .await;
    assert_eq!(rpc["result"]["isError"], false, "unexpected error: {rpc}");
    let payload: serde_json::Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(payload["data"]["verifyMode"], "none");
    assert!(
        payload["data"].get("bgVerifyScheduled").is_none(),
        "verify='false' must not schedule background cargo check: {payload}"
    );
    let after_second = fs::read_to_string(&lib_rs).unwrap();
    assert_eq!(
        after_second,
        "pub fn first() -> i32 {\n    42\n}\n\npub fn second() -> i32 {\n    99\n}\n"
    );

    // 2. Compare typed vs stringified `lineHint` & batch `edits[i].occurrence` in preview.
    let typed_preview = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "preview",
                "arguments": {
                    "oldText": "i32",
                    "newText": "i64",
                    "lineHint": 5,
                    "verify": false
                }
            }),
        )
        .await;
    let str_preview = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "preview",
                "arguments": {
                    "oldText": "i32",
                    "newText": "i64",
                    "lineHint": "5",
                    "verify": "false"
                }
            }),
        )
        .await;
    assert_eq!(typed_preview.status, "ok");
    assert_eq!(str_preview.status, "ok");
    let typed_diffs = typed_preview.data.as_ref().unwrap()["diffs"]
        .as_array()
        .expect("preview diffs array");
    assert!(!typed_diffs.is_empty());
    assert_eq!(
        typed_diffs,
        str_preview.data.as_ref().unwrap()["diffs"]
            .as_array()
            .expect("string preview diffs array")
    );
    assert!(
        typed_diffs[0].to_string().contains("pub fn second() -> i64"),
        "expected lineHint=5 to select second(): {typed_diffs:?}"
    );

    let batch_str = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "mode": "preview",
                "arguments": {
                    "verify": "false",
                    "edits": [
                        { "target": "src/lib.rs", "oldText": "i32", "newText": "i64", "occurrence": "1" }
                    ]
                }
            }),
        )
        .await;
    assert_eq!(batch_str.status, "ok", "batch string occurrence failed: {}", batch_str.summary);
    let batch_diffs = batch_str.data.as_ref().unwrap()["diffs"]
        .as_array()
        .expect("batch diffs array");
    assert!(
        batch_diffs[0].to_string().contains("pub fn first() -> i64"),
        "expected occurrence='1' to patch first(): {batch_diffs:?}"
    );

    hub.shutdown().await;
}
