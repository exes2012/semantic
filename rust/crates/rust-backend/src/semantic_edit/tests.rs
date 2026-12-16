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

    // 1. Create `src/alpha.rs` with auto `pub mod alpha;` sorted before `pub mod zebra;` + explicit cargo verify!
    let create_res = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/alpha.rs",
            "mode": "apply",
            "arguments": {
                "create": true,
                "autoImport": false,
                "verify": "cargo",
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
    assert_eq!(create_res.data.as_ref().unwrap()["compileChecked"], true);

    // 2. Single undo removes `src/alpha.rs` AND restores `src/lib.rs`!
    let undo_id = create_res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo_res = backend
        .handle_refactor(&json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo_res.status, "ok", "undo failed: {}", undo_res.summary);
    assert!(!alpha_rs.exists(), "undo must delete newly created alpha.rs");
    assert_eq!(std::fs::read_to_string(&lib_rs).unwrap(), orig_lib);

    // 3. Explicit cargo verification catches E0308 type mismatch immediately after refactor(edit)!
    let bad_edit = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": {
                "autoImport": false,
                "verify": "cargo",
                "oldText": "    1",
                "newText": "    \"not_an_i32\""
            }
        }))
        .await;
    assert_eq!(bad_edit.status, "ok");
    let bad_data = bad_edit.data.as_ref().unwrap();
    assert_eq!(bad_data["verified"], true);
    assert_eq!(bad_data["compileChecked"], true);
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

#[tokio::test]
async fn default_verify_never_reports_false_zero_on_type_or_borrow_errors() {
    let tmp = std::env::temp_dir().join(format!(
        "semantic-rust-lsp-honest-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("Cargo.toml"),
        "[package]\nname = \"honest_lsp\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_rs = tmp.join("src/lib.rs");
    std::fs::write(
        &lib_rs,
        "pub fn make_num() -> i32 {\n    1\n}\n\npub fn borrow_demo() -> usize {\n    let s = String::from(\"hi\");\n    s.len()\n}\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new(tmp.join("Cargo.toml"));

    // 1. Default verify (omitted) introducing a type error (E0308).
    let type_err = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": {
                "autoImport": false,
                "oldText": "    1",
                "newText": "    \"broken_type\""
            }
        }))
        .await;
    assert_eq!(type_err.status, "ok");
    let td = type_err.data.as_ref().unwrap();
    assert_eq!(td["verifyMode"], "lsp-only");
    assert_eq!(td["compileChecked"], false);
    assert_eq!(td["verified"], false);
    assert!(
        !type_err.summary.contains("Diagnostics: 0 error(s)"),
        "must never report false zero diagnostics: {}",
        type_err.summary
    );
    let caught_or_marked = td["errors"].as_u64().unwrap_or(0) > 0
        || type_err.summary.contains("VERIFY: lsp-only, compile not checked");
    assert!(
        caught_or_marked,
        "type error under default verify must either be caught or explicitly marked unverified: {}",
        type_err.summary
    );
    assert!(
        type_err
            .summary
            .contains("VERIFY: lsp-only, compile not checked"),
        "default lsp-only summary must carry explicit marker: {}",
        type_err.summary
    );

    // 2. Default verify (omitted) introducing a borrow-checker use-after-move error (E0382).
    let borrow_err = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": {
                "autoImport": false,
                "oldText": "    s.len()",
                "newText": "    let moved = s;\n    s.len() + moved.len()"
            }
        }))
        .await;
    assert_eq!(borrow_err.status, "ok");
    let bd = borrow_err.data.as_ref().unwrap();
    assert_eq!(bd["compileChecked"], false);
    assert_eq!(bd["verified"], false);
    assert!(
        borrow_err
            .summary
            .contains("VERIFY: lsp-only, compile not checked"),
        "borrow error under default verify must carry explicit marker: {}",
        borrow_err.summary
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn patch_diag_supports_occurrence_line_hint_match_listing_and_nearest_snippet() {
    use super::patch_diag::{apply_scoped_text_patch_enhanced, OccurrenceSelector};

    let src = "fn a() {\n    let v = 1;\n}\nfn b() {\n    let v = 1;\n}\nfn c() {\n    let v = 1;\n}\n";

    // 1. Ambiguous match lists exact line numbers for all occurrences.
    let amb = apply_scoped_text_patch_enhanced(
        src,
        None,
        "let v = 1;",
        "let v = 2;",
        OccurrenceSelector::Unique,
        None,
    )
    .unwrap_err();
    assert!(amb.contains("multiple locations (3)"), "err={amb}");
    assert!(amb.contains("L2:") && amb.contains("L5:") && amb.contains("L8:"), "err={amb}");

    // 2. occurrence=2 patches only the second site.
    let occ2 = apply_scoped_text_patch_enhanced(
        src,
        None,
        "let v = 1;",
        "let v = 2;",
        OccurrenceSelector::Index(2),
        None,
    )
    .unwrap();
    assert_eq!(occ2.matches("let v = 2;").count(), 1);
    assert!(occ2.contains("fn b() {\n    let v = 2;\n}"));

    // 3. occurrence="all" patches all 3 sites.
    let all = apply_scoped_text_patch_enhanced(
        src,
        None,
        "let v = 1;",
        "let v = 9;",
        OccurrenceSelector::All,
        None,
    )
    .unwrap();
    assert_eq!(all.matches("let v = 9;").count(), 3);

    // 4. lineHint disambiguates closest occurrence.
    let hinted = apply_scoped_text_patch_enhanced(
        src,
        None,
        "let v = 1;",
        "let v = 8;",
        OccurrenceSelector::Unique,
        Some(8),
    )
    .unwrap();
    assert!(hinted.contains("fn c() {\n    let v = 8;\n}"));

    // 5. Missing oldText includes nearest matching lines from the file.
    let miss_src = "fn compute_gain(sample_rate: u32) -> f32 {\n    let factor = sample_rate as f32 * 0.5;\n    factor\n}\n";
    let miss = apply_scoped_text_patch_enhanced(
        miss_src,
        None,
        "let factor = sample_rate as f64 * 0.25;",
        "let factor = 1.0;",
        OccurrenceSelector::Unique,
        None,
    )
    .unwrap_err();
    assert!(miss.contains("Nearest lines near L2"), "err={miss}");
    assert!(miss.contains("sample_rate as f32"), "err={miss}");
}

#[tokio::test]
async fn batch_edit_collects_all_errors_in_one_pass_without_writing() {
    let tmp = std::env::temp_dir().join(format!(
        "semantic-rust-batch-all-err-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    std::fs::write(
        tmp.join("Cargo.toml"),
        "[package]\nname = \"batch_err\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let f1 = tmp.join("src/lib.rs");
    let f2 = tmp.join("src/extra.rs");
    let orig1 = "pub fn ok_one() -> i32 { 1 }\n";
    let orig2 = "pub fn dup() -> i32 { 2 }\npub fn dup2() -> i32 { 2 }\n";
    std::fs::write(&f1, orig1).unwrap();
    std::fs::write(&f2, orig2).unwrap();

    let backend = RustWorkspaceBackend::new(tmp.join("Cargo.toml"));
    let res = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "apply",
            "arguments": {
                "verify": false,
                "edits": [
                    { "target": "src/lib.rs", "oldText": "missing_needle_one", "newText": "x" },
                    { "target": "src/extra.rs", "oldText": "-> i32 { 2 }", "newText": "-> i32 { 3 }" }
                ]
            }
        }))
        .await;
    assert_eq!(res.status, "error");
    assert!(res.summary.contains("2 error(s)"), "must aggregate both errors: {}", res.summary);
    assert!(res.summary.contains("Edit [1/2]"), "summary={}", res.summary);
    assert!(res.summary.contains("Edit [2/2]"), "summary={}", res.summary);
    assert_eq!(std::fs::read_to_string(&f1).unwrap(), orig1);
    assert_eq!(std::fs::read_to_string(&f2).unwrap(), orig2);

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn batch_edits_inherit_top_level_register_mod_and_pub_mod_unless_overridden() {
    let params = json!({
        "operation": "edit",
        "arguments": {
            "registerMod": false,
            "pubMod": false,
            "edits": [
                { "target": "src/a.rs", "create": true, "code": "pub fn a() {}" },
                { "target": "src/b.rs", "create": true, "registerMod": true, "code": "pub fn b() {}" },
                { "target": "src/c.rs", "create": true, "registerMod": true, "pubMod": true, "code": "pub fn c() {}" }
            ]
        }
    });
    let specs = parse_semantic_edit_specs("edit", "", &params).expect("parse batch specs");
    assert_eq!(specs.len(), 3);
    assert!(!specs[0].register_mod);
    assert!(!specs[0].pub_mod);
    assert!(specs[1].register_mod);
    assert!(!specs[1].pub_mod);
    assert!(specs[2].register_mod);
    assert!(specs[2].pub_mod);
}

#[tokio::test]
async fn create_batch_sees_same_batch_parent_and_reports_missing_parent_mod() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"reg_batch_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn root_ok() -> i32 { 1 }\n").unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    // 1. Child listed BEFORE parent in same batch -> still finds `src/model.rs` in `working`.
    let batch_res = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "apply",
            "arguments": {
                "autoImport": false,
                "verify": false,
                "pubMod": false,
                "edits": [
                    { "target": "src/model/expression.rs", "create": true, "code": "pub fn expr() -> i32 { 2 }" },
                    { "target": "src/model.rs", "create": true, "pubMod": true, "code": "pub struct Model;" }
                ]
            }
        }))
        .await;
    assert_eq!(batch_res.status, "ok", "batch create failed: {}", batch_res.summary);
    let lib_src = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let model_src = std::fs::read_to_string(root.join("src/model.rs")).unwrap();
    assert!(lib_src.contains("pub mod model;"), "expected pub mod model in src/lib.rs:\n{lib_src}");
    assert!(
        model_src.contains("mod expression;") && !model_src.contains("pub mod expression;"),
        "expected inherited pubMod=false -> `mod expression;` in src/model.rs:\n{model_src}"
    );

    // 2. Orphan file in a directory with no mod.rs/lib.rs/main.rs/<dir>.rs reports loudly instead of silent skip.
    let orphan_res = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/orphan/leaf.rs",
            "mode": "apply",
            "arguments": {
                "create": true,
                "registerMod": true,
                "autoImport": false,
                "verify": false,
                "code": "pub fn leaf() -> i32 { 3 }"
            }
        }))
        .await;
    assert_eq!(orphan_res.status, "ok", "orphan create failed: {}", orphan_res.summary);
    assert!(root.join("src/orphan/leaf.rs").is_file());
    assert!(
        orphan_res.summary.contains("registerMod skipped for 'src/orphan/leaf.rs'"),
        "summary must report missing parent mod: {}",
        orphan_res.summary
    );
    let data = orphan_res.data.as_ref().unwrap();
    assert!(
        data["checksSkipped"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str().is_some_and(|s| s.contains("no parent module file found")))),
        "expected checksSkipped warning: {data}"
    );
    assert!(
        data["hints"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str().is_some_and(|s| s.contains("no parent module file")))),
        "expected actionable hint: {data}"
    );
}

#[tokio::test]
async fn mixed_batch_symbol_and_range_positions_without_top_target_and_old_text_miss_tip() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"mixed_batch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_orig = "pub mod extra;\npub mod other;\n\npub struct Counter {\n    pub n: i32,\n}\n\nimpl Counter {\n    pub fn get(&self) -> i32 {\n        self.n\n    }\n}\n\npub fn alpha_fn() -> i32 {\n    1\n}\n\npub fn beta_fn() -> i32 {\n    2\n}\n";
    let extra_orig = "pub fn range_target() -> i32 {\n    10\n}\n";
    let other_orig = "pub fn other_fn() -> i32 {\n    7\n}\n";
    std::fs::write(root.join("src/lib.rs"), lib_orig).unwrap();
    std::fs::write(root.join("src/extra.rs"), extra_orig).unwrap();
    std::fs::write(root.join("src/other.rs"), other_orig).unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    // 1. Mixed batch with NO top-level target: symbol replace, insert_before, insert_after,
    //    add_member, range replace + insert_after, and oldText/newText in one preview -> disk untouched!
    let mixed_args = json!({
        "operation": "edit",
        "mode": "preview",
        "arguments": {
            "autoImport": false,
            "verify": false,
            "edits": [
                { "target": "src/lib.rs::alpha_fn", "position": "replace", "code": "pub fn alpha_fn() -> i32 {\n    100\n}" },
                { "target": "src/lib.rs::alpha_fn", "position": "insert_before", "code": "pub fn pre_alpha() -> i32 { 0 }" },
                { "target": "src/lib.rs::beta_fn", "position": "insert_after", "code": "pub fn post_beta() -> i32 { 3 }" },
                { "target": "src/lib.rs::Counter", "position": "add_member", "code": "pub fn inc(&mut self) {\n    self.n += 1;\n}" },
                { "target": "src/extra.rs:1-3", "position": "replace", "code": "pub fn range_target() -> i32 {\n    20\n}" },
                { "target": "src/extra.rs:1-3", "position": "insert_after", "code": "pub fn after_range() -> i32 { 21 }" },
                { "target": "src/other.rs", "oldText": "    7", "newText": "    77" }
            ]
        }
    });
    let prev = backend.handle_refactor(&mixed_args).await;
    assert_eq!(prev.status, "ok", "mixed batch preview failed: {}", prev.summary);
    assert_eq!(std::fs::read_to_string(root.join("src/lib.rs")).unwrap(), lib_orig);
    assert_eq!(std::fs::read_to_string(root.join("src/extra.rs")).unwrap(), extra_orig);
    assert_eq!(std::fs::read_to_string(root.join("src/other.rs")).unwrap(), other_orig);

    let mut apply_args = mixed_args;
    apply_args["mode"] = json!("apply");
    let applied = backend.handle_refactor(&apply_args).await;
    assert_eq!(applied.status, "ok", "mixed batch apply failed: {}", applied.summary);

    let lib_after = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let extra_after = std::fs::read_to_string(root.join("src/extra.rs")).unwrap();
    let other_after = std::fs::read_to_string(root.join("src/other.rs")).unwrap();
    assert!(lib_after.contains("pub fn pre_alpha() -> i32 { 0 }") && lib_after.contains("    100"), "{lib_after}");
    assert!(lib_after.contains("pub fn post_beta() -> i32 { 3 }"), "{lib_after}");
    assert!(lib_after.contains("pub fn inc(&mut self)"), "{lib_after}");
    assert!(extra_after.contains("    20") && extra_after.contains("pub fn after_range()"), "{extra_after}");
    assert!(other_after.contains("    77"), "{other_after}");

    // 2. Range insert_before + oldText-miss tips (fuzzy match, lineHint, and generic fallback).
    let before_range = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "mode": "preview",
            "arguments": {
                "edits": [{ "target": "src/other.rs:1-3", "position": "insert_before", "code": "pub fn before_other() -> i32 { 5 }" }]
            }
        }))
        .await;
    assert_eq!(before_range.status, "ok", "range insert_before failed: {}", before_range.summary);

    // 2a. Fuzzy match inside Counter::get
    let miss_fuzzy = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": { "oldText": "pub fn get(&self) -> i64 { self.n + 9 }", "newText": "x" }
        }))
        .await;
    assert_eq!(miss_fuzzy.status, "error");
    assert!(
        miss_fuzzy.summary.contains("Tip: if you are replacing a whole symbol, use target=\"src/lib.rs::Counter::get\", position=\"replace\", code=... (no oldText needed)."),
        "expected fuzzy enclosing Counter::get tip:\n{}",
        miss_fuzzy.summary
    );

    // 2b. lineHint inside beta_fn (computed after batch edits shifted lines) when oldText has no fuzzy match
    let beta_line = lib_after
        .lines()
        .position(|l| l.contains("pub fn beta_fn"))
        .expect("beta_fn line")
        + 1;
    let miss_hint = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": { "oldText": "ZZZ_UNMATCHED_TOKEN_XYZ", "newText": "x", "lineHint": beta_line }
        }))
        .await;
    assert_eq!(miss_hint.status, "error");
    assert!(
        miss_hint.summary.contains("Tip: if you are replacing a whole symbol, use target=\"src/lib.rs::beta_fn\", position=\"replace\", code=... (no oldText needed)."),
        "expected lineHint enclosing beta_fn tip:\n{}",
        miss_hint.summary
    );

    // 2c. Completely unmatched without lineHint -> generic form
    let miss_generic = backend
        .handle_refactor(&json!({
            "operation": "edit",
            "target": "src/other.rs",
            "mode": "apply",
            "arguments": { "oldText": "COMPLETELY_UNMATCHED_NEEDLE_999", "newText": "x" }
        }))
        .await;
    assert_eq!(miss_generic.status, "error");
    assert!(
        miss_generic.summary.contains("Tip: if you are replacing a whole symbol, use target=\"src/other.rs::<symbol>\", position=\"replace\", code=... (no oldText needed)."),
        "expected generic tip:\n{}",
        miss_generic.summary
    );
}
