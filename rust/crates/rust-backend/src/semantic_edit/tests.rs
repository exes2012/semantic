use super::*;
use super::patch::apply_scoped_text_patch;
use super::spec::parse_semantic_edit_specs;

#[test]
fn indent_tolerant_patch_shifts_reindented_replacement_and_rejects_ambiguity() {
    let src = "fn demo() {\r\n        let a = 1;\r\n        if a > 0 {\r\n            println!(\"{a}\");\r\n        }\r\n}\r\n";
    // Caller passes 4-space base indent instead of 8-space base indent.
    let old = "    let a = 1;\n    if a > 0 {\n        println!(\"{a}\");\n    }";
    let new = "    let a = 2;\n    if a > 1 {\n        println!(\"updated {a}\");\n    }";
    let patched = apply_scoped_text_patch(src, None, old, new).expect("indent-tolerant match should succeed");
    assert!(patched.contains("        let a = 2;\r\n        if a > 1 {\r\n            println!(\"updated {a}\");\r\n        }\r\n"));

    // Duplicate matching blocks MUST be rejected rather than patching the wrong one.
    let dup = "fn a() {\n        let x = 1;\n}\nfn b() {\n        let x = 1;\n}\n";
    let err = apply_scoped_text_patch(dup, None, "    let x = 1;", "    let x = 2;")
        .expect_err("ambiguous indent-tolerant match must fail");
    assert!(err.contains("multiple locations"), "unexpected error: {err}");
}

#[tokio::test]
async fn batch_edit_applies_atomically_across_files_and_reverts_cleanly_on_error_or_undo() {
    let tmp = std::env::temp_dir().join(format!(
        "semantic-rust-batch-edit-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("Cargo.toml"),
        "[package]\nname = \"batch_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = tmp.join("src/lib.rs");
    let extra_rs = tmp.join("src/extra.rs");
    std::fs::write(
        &lib_rs,
        "pub mod extra;\n\npub struct Counter {\n    pub n: i32,\n}\n\nimpl Counter {\n    pub fn get(&self) -> i32 {\n        self.n\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(&extra_rs, "pub fn helper() -> i32 {\n    1\n}\n").unwrap();

    let backend = RustWorkspaceBackend::new(tmp.join("Cargo.toml"));

    // 1. Atomic failure: edit #2 fails -> edit #1 MUST NOT touch disk!
    let fail_res = backend
        .refactor_semantic_edit(
            "edit",
            "",
            &json!({
                "arguments": {
                    "autoImport": false,
                    "verify": false,
                    "edits": [
                        { "target": "src/extra.rs", "oldText": "    1", "newText": "    42" },
                        { "target": "src/lib.rs", "oldText": "DOES_NOT_EXIST", "newText": "nope" }
                    ]
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(fail_res.status, "error");
    assert!(fail_res.summary.contains("Edit [2/2]"));
    assert!(std::fs::read_to_string(&extra_rs).unwrap().contains("    1"));

    // 2. Multi-file + multi-edit-same-file atomic batch with indent-tolerant patch!
    let ok_res = backend
        .refactor_semantic_edit(
            "edit",
            "",
            &json!({
                "arguments": {
                    "autoImport": false,
                    "verify": false,
                    "edits": [
                        { "target": "src/lib.rs::Counter", "position": "add_member", "code": "pub fn inc(&mut self) {\n    self.n += 1;\n}" },
                        { "target": "src/lib.rs", "position": "add_member", "code": "#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() { assert_eq!(1, 1); }\n}" },
                        { "target": "src/extra.rs", "oldText": "  1", "newText": "  99" }
                    ]
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(ok_res.status, "ok", "batch failed: {}", ok_res.summary);
    let lib_after = std::fs::read_to_string(&lib_rs).unwrap();
    let extra_after = std::fs::read_to_string(&extra_rs).unwrap();
    assert!(lib_after.contains("pub fn inc(&mut self)"));
    assert!(lib_after.contains("fn smoke()"));
    assert!(extra_after.contains("    99"), "indent-tolerant patch should preserve 4-space indent: {extra_after}");

    // 3. Single undoId reverts BOTH files cleanly!
    let undo_id = ok_res
        .data
        .as_ref()
        .and_then(|d| d.get("undoId"))
        .and_then(Value::as_str)
        .expect("undoId");
    let undo_res = backend.handle_refactor(&json!({ "operation": "undo", "target": undo_id })).await;
    assert_eq!(undo_res.status, "ok", "undo failed: {}", undo_res.summary);
    assert!(!std::fs::read_to_string(&lib_rs).unwrap().contains("pub fn inc"));
    assert!(std::fs::read_to_string(&extra_rs).unwrap().contains("    1"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn wave4_create_file_registers_pub_mod_catches_rustc_type_error_and_undoes() {
    let tmp = std::env::temp_dir().join(format!(
        "semantic-rust-w4-create-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("Cargo.toml"),
        "[package]\nname = \"w4_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = tmp.join("src/lib.rs");
    let orig_lib = "pub mod zebra;\n\npub fn root_ok() -> i32 {\n    1\n}\n";
    std::fs::write(&lib_rs, orig_lib).unwrap();
    std::fs::write(tmp.join("src/zebra.rs"), "pub fn z() -> i32 { 0 }\n").unwrap();

    let backend = RustWorkspaceBackend::new(tmp.join("Cargo.toml"));

    // 1. Create `src/alpha.rs` with auto `pub mod alpha;` sorted before `pub mod zebra;` + honest rustc check!
    let create_res = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/alpha.rs",
            "mode": "apply",
            "arguments": {
                "create": true,
                "autoImport": false,
                "code": "pub fn answer() -> i32 {\n    42\n}"
            }
        }))
        .await;
    assert_eq!(create_res.status, "ok", "create failed: {}", create_res.summary);
    let alpha_rs = tmp.join("src/alpha.rs");
    assert!(alpha_rs.is_file(), "alpha.rs must exist");
    let lib_after = std::fs::read_to_string(&lib_rs).unwrap();
    assert!(lib_after.starts_with("pub mod alpha;\npub mod zebra;"), "pub mod alpha must sort before zebra: {lib_after}");
    assert_eq!(create_res.data.as_ref().unwrap()["errors"], 0);
    assert_eq!(create_res.data.as_ref().unwrap()["verified"], true);

    // 2. Single undo removes `src/alpha.rs` AND restores `src/lib.rs`!
    let undo_id = create_res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo_res = backend
        .handle_refactor(&json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo_res.status, "ok", "undo failed: {}", undo_res.summary);
    assert!(!alpha_rs.exists(), "undo must delete newly created alpha.rs");
    assert_eq!(std::fs::read_to_string(&lib_rs).unwrap(), orig_lib);

    // 3. Honest rustc verification catches E0308 type mismatch immediately after refactor(edit)!
    let bad_edit = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": {
                "autoImport": false,
                "oldText": "    1",
                "newText": "    \"not_an_i32\""
            }
        }))
        .await;
    assert_eq!(bad_edit.status, "ok");
    let bad_data = bad_edit.data.as_ref().unwrap();
    assert_eq!(bad_data["verified"], true);
    assert!(bad_data["errors"].as_u64().unwrap_or(0) >= 1, "rustc check must catch E0308: {bad_data}");
    let diags_str = bad_data["diagnostics"].to_string();
    assert!(diags_str.contains("E0308"), "expected E0308 in diagnostics: {diags_str}");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn empty_edits_array_falls_through_when_single_payload_present() {
    let params = json!({
        "arguments": {
            "edits": [],
            "oldText": "fn a() {}",
            "newText": "fn b() {}"
        }
    });
    let specs = parse_semantic_edit_specs("edit", "src/lib.rs", &params)
        .expect("empty edits array with oldText/newText must fall through");
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].target, "src/lib.rs");
    assert_eq!(specs[0].old_text.as_deref(), Some("fn a() {}"));
    assert_eq!(specs[0].code.as_deref(), Some("fn b() {}"));

    let empty_only = json!({ "arguments": { "edits": [] } });
    let err = parse_semantic_edit_specs("edit", "src/lib.rs", &empty_only)
        .err()
        .expect("empty edits array without single payload must fail");
    assert!(err.contains("must not be empty"), "unexpected error: {err}");
}
