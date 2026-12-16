//! Tests for syntax-index Rust auto-import fallback while `rust-analyzer` is not started / warming.

use std::fs;

use serde_json::{json, Value};

use crate::backend::RustWorkspaceBackend;

fn make_temp_crate(label: &str) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix(&format!("semantic-syntax-ai-{label}-"))
        .tempdir()
        .expect("create tempdir");
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"syntax_ai_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn syntax_auto_import_inserts_pub_struct_from_another_module_when_ra_not_started() {
    // Test (a): edit adds a use of a pub struct from another module while RA is not started -> `use crate::models::Widget;` inserted
    let dir = make_temp_crate("basic");
    let root = dir.path();
    fs::write(
        root.join("src/models.rs"),
        "pub struct Widget {\n    pub id: u32,\n}\n\nimpl Widget {\n    pub fn new(id: u32) -> Self {\n        Self { id }\n    }\n}\n",
    )
    .unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(
        &lib_rs,
        "pub mod models;\n\nuse std::fmt;\n\npub fn make_thing() -> u32 {\n    1\n}\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));
    assert!(!backend.is_lsp_started(), "precondition: RA must not be started");

    let res = backend
        .refactor_semantic_edit(
            "edit",
            "src/lib.rs",
            &json!({
                "arguments": {
                    "verify": "cargo",
                    "oldText": "pub fn make_thing() -> u32 {\n    1\n}",
                    "newText": "pub fn make_thing() -> Widget {\n    Widget::new(42)\n}"
                }
            }),
            "apply",
        )
        .await;

    assert_eq!(res.status, "ok", "edit failed: {}", res.summary);
    assert!(!backend.is_lsp_started(), "direct refactor_semantic_edit keeps RA unstarted");
    assert!(
        res.summary
            .contains("auto-import (syntax index, RA warming): added use crate::models::Widget"),
        "expected syntax auto-import wording in summary, got: {}",
        res.summary
    );
    assert!(
        !res.summary.contains("auto-import skipped (LSP warming)"),
        "must not emit bare 'auto-import skipped (LSP warming)': {}",
        res.summary
    );
    let data = res.data.as_ref().expect("data");
    assert_eq!(data["addedImports"], json!(["use crate::models::Widget"]));
    assert_eq!(data["errors"], 0, "cargo verify should compile cleanly with inserted use: {data}");

    let updated = fs::read_to_string(&lib_rs).unwrap();
    assert!(
        updated.contains("use std::fmt;\nuse crate::models::Widget;\n"),
        "expected use crate::models::Widget inserted into use block:\n{updated}"
    );
}

#[tokio::test]
async fn syntax_auto_import_two_candidates_adds_hint_and_does_not_edit() {
    // Test (b): two candidates -> hint, no edit
    let dir = make_temp_crate("ambig");
    let root = dir.path();
    fs::write(root.join("src/a.rs"), "pub struct Widget;\n").unwrap();
    fs::write(root.join("src/b.rs"), "pub struct Widget;\n").unwrap();
    let lib_rs = root.join("src/lib.rs");
    let orig = "pub mod a;\npub mod b;\n\npub fn demo() -> i32 {\n    1\n}\n";
    fs::write(&lib_rs, orig).unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));
    let res = backend
        .refactor_semantic_edit(
            "edit",
            "src/lib.rs",
            &json!({
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn demo() -> i32 {\n    1\n}",
                    "newText": "pub fn demo() -> Widget {\n    todo!()\n}"
                }
            }),
            "apply",
        )
        .await;

    assert_eq!(res.status, "ok", "edit failed: {}", res.summary);
    let after = fs::read_to_string(&lib_rs).unwrap();
    assert!(
        !after.contains("use crate::"),
        "ambiguous candidate must NOT insert any use statement:\n{after}"
    );

    let hints = res
        .data
        .as_ref()
        .and_then(|d| d.get("hints"))
        .and_then(Value::as_array)
        .expect("expected hints array");
    assert!(
        hints.iter().any(|h| {
            h.as_str() == Some("Unresolved Widget: candidates crate::a::Widget, crate::b::Widget")
        }),
        "expected exact ambiguous hint line, got: {hints:?}"
    );
}

#[tokio::test]
async fn syntax_auto_import_skips_imported_prelude_declared_and_local_bindings() {
    // Test (c): already imported / prelude / local binding -> nothing inserted
    let dir = make_temp_crate("skips");
    let root = dir.path();
    fs::write(
        root.join("src/models.rs"),
        "\
pub struct Widget;
pub struct Aliased;
pub struct Globbed;
pub struct SuperItem;
pub struct SelfItem;
pub struct HashMap;
pub struct LocalParam;
pub struct LocalLet;
pub struct DeclaredHere;
pub fn helper_fn() {}
",
    )
    .unwrap();
    fs::create_dir_all(root.join("src/sub/deep")).unwrap();
    fs::write(root.join("src/sub/mod.rs"), "pub mod deep;\npub struct ParentItem;\n").unwrap();
    fs::write(root.join("src/sub/deep/inner.rs"), "pub struct InnerItem;\n").unwrap();

    let target_rs = root.join("src/sub/deep.rs");
    let orig = "\
pub mod inner;

use std::collections::HashMap;
use crate::models::{Widget, Aliased as MyAlias};
use super::ParentItem;
use self::inner::InnerItem;
use crate::models::Globbed;

pub struct DeclaredHere;

pub fn check(local_param: i32, _v: Vec<String>, _o: Option<Box<i32>>) -> Result<(), ()> {
    let _ = 1;
    Ok(())
}
";
    fs::write(&target_rs, orig).unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod models;\npub mod sub;\n").unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));
    let new_fn = "\
pub fn check(local_param: i32, _v: Vec<String>, _o: Option<Box<i32>>) -> Result<(), ()> {
    let local_let = Some(1);
    let _ = (local_param, local_let, None::<i32>, Err::<(), ()>(()));
    let _: (Widget, MyAlias, ParentItem, InnerItem, Globbed, DeclaredHere, HashMap) = todo!();
    for item in [1, 2] {
        let _ = item;
    }
    if let Some(bound) = local_let {
        let _ = bound;
    }
    Ok(())
}";

    let res = backend
        .refactor_semantic_edit(
            "edit",
            "src/sub/deep.rs",
            &json!({
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn check(local_param: i32, _v: Vec<String>, _o: Option<Box<i32>>) -> Result<(), ()> {\n    let _ = 1;\n    Ok(())\n}",
                    "newText": new_fn
                }
            }),
            "apply",
        )
        .await;

    assert_eq!(res.status, "ok", "edit failed: {}", res.summary);
    let after = fs::read_to_string(&target_rs).unwrap();
    assert!(
        res.data
            .as_ref()
            .and_then(|d| d.get("addedImports"))
            .is_none(),
        "must not add any imports when already imported/prelude/local/declared: {}",
        res.data.as_ref().unwrap()
    );
    assert!(
        !after.contains("use crate::models::LocalLet")
            && !after.contains("use crate::models::HashMap")
            && !after.contains("use crate::models::Widget"),
        "must not insert extra use statements:\n{after}"
    );
}

#[tokio::test]
async fn syntax_auto_import_handles_2018_layout_globs_pub_crate_hashmap_and_preview() {
    // Test (d): 2018 layout `foo.rs` + `foo/bar.rs`, `pub(crate)`, glob import, `HashMap` without import, and preview isolation.
    let dir = make_temp_crate("layout2018");
    let root = dir.path();
    fs::create_dir_all(root.join("src/domain")).unwrap();
    fs::write(
        root.join("src/domain.rs"),
        "pub mod billing;\npub struct DomainRoot;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/domain/billing.rs"),
        "pub(crate) struct Invoice {\n    pub cents: u64,\n}\n\nmod nested {\n    pub struct HiddenNested;\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/globbed.rs"),
        "pub struct GlobProvided;\n",
    )
    .unwrap();
    let lib_rs = root.join("src/lib.rs");
    let orig_lib = "\
pub mod domain;
pub mod globbed;

use crate::globbed::*;

pub fn total() -> u64 {
    0
}
";
    fs::write(&lib_rs, orig_lib).unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    // 1. Preview mode must NEVER write to disk, while reporting what it would add.
    let preview = backend
        .refactor_semantic_edit(
            "edit",
            "src/lib.rs",
            &json!({
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn total() -> u64 {\n    0\n}",
                    "newText": "pub fn total(_g: GlobProvided) -> u64 {\n    let inv = Invoice { cents: 5 };\n    inv.cents\n}"
                }
            }),
            "preview",
        )
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    assert_eq!(
        fs::read_to_string(&lib_rs).unwrap(),
        orig_lib,
        "preview mode must NEVER modify disk"
    );
    assert!(
        preview.summary.contains("would add use crate::domain::billing::Invoice"),
        "preview should report what it would add: {}",
        preview.summary
    );

    // 2. Apply mode inserts `use crate::domain::billing::Invoice;` (2018 module path) and skips `GlobProvided` (covered by `use crate::globbed::*;`).
    let apply = backend
        .refactor_semantic_edit(
            "edit",
            "src/lib.rs",
            &json!({
                "arguments": {
                    "verify": "cargo",
                    "oldText": "pub fn total() -> u64 {\n    0\n}",
                    "newText": "pub fn total(_g: GlobProvided) -> u64 {\n    let inv = Invoice { cents: 5 };\n    inv.cents\n}"
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(apply.status, "ok", "apply failed: {}", apply.summary);
    let updated = fs::read_to_string(&lib_rs).unwrap();
    assert!(
        updated.contains("use crate::domain::billing::Invoice;"),
        "expected 2018 layout module path import:\n{updated}"
    );
    assert!(
        !updated.contains("use crate::globbed::GlobProvided"),
        "glob-imported symbol must not be duplicated:\n{updated}"
    );
    assert_eq!(
        apply.data.as_ref().unwrap()["errors"],
        0,
        "cargo check should pass with 0 errors: {}",
        apply.data.as_ref().unwrap()
    );

    // 3. `HashMap` without `use std::collections::HashMap` is NOT in prelude (reported unresolved external, not silently treated as prelude).
    let hash_res = backend
        .refactor_semantic_edit(
            "edit",
            "src/lib.rs",
            &json!({
                "arguments": {
                    "verify": false,
                    "oldText": "    inv.cents",
                    "newText": "    let _m: HashMap<String, u64> = todo!();\n    inv.cents"
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(hash_res.status, "ok");
    let skipped = hash_res.data.as_ref().unwrap()["checksSkipped"].to_string();
    assert!(
        skipped.contains("HashMap"),
        "HashMap without import must NOT be treated as prelude: {skipped}"
    );

    // 4. Nested inline `mod` def (`HiddenNested`) is out of scope and never imported.
    let nested_res = backend
        .refactor_semantic_edit(
            "edit",
            "src/lib.rs",
            &json!({
                "arguments": {
                    "verify": false,
                    "oldText": "    inv.cents",
                    "newText": "    let _h: HiddenNested = todo!();\n    inv.cents"
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(nested_res.status, "ok");
    let lib_final = fs::read_to_string(&lib_rs).unwrap();
    assert!(
        !lib_final.contains("HiddenNested;") && !lib_final.contains("use crate::domain::billing::HiddenNested"),
        "nested inline mod item must NOT be indexed or auto-imported:\n{lib_final}"
    );
}

#[tokio::test]
async fn syntax_auto_import_handles_mod_rs_main_rs_crate_root_self_group_and_field_isolation() {
    // 1. `mod.rs` + `lib.rs` root item + `use crate::...::{self, ...}` + `w.field` / `w.method()` isolation.
    let dir = make_temp_crate("layouts");
    let root = dir.path();
    fs::create_dir_all(root.join("src/models")).unwrap();
    fs::write(
        root.join("src/models/mod.rs"),
        "pub struct Widget {\n    pub name: String,\n}\n\nimpl Widget {\n    pub fn label(&self) -> &str {\n        &self.name\n    }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/noise.rs"),
        "pub fn name() {}\npub fn label() {}\n",
    )
    .unwrap();
    let sub_rs = root.join("src/consumer.rs");
    fs::write(
        &sub_rs,
        "use crate::models::{self, Widget};\n\npub fn read_cfg() -> i32 {\n    0\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub mod consumer;\npub mod models;\npub mod noise;\n\npub struct RootCfg {\n    pub port: u16,\n}\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));
    let res = backend
        .refactor_semantic_edit(
            "edit",
            "src/consumer.rs",
            &json!({
                "arguments": {
                    "verify": "cargo",
                    "oldText": "pub fn read_cfg() -> i32 {\n    0\n}",
                    "newText": "pub fn read_cfg<T: Clone>(cfg: RootCfg, w: models::Widget, _t: T) -> u16 {\n    let _ = (&w.name, w.label(), |x: i32| x + 1);\n    cfg.port\n}"
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(res.status, "ok", "consumer edit failed: {}", res.summary);
    let after_consumer = fs::read_to_string(&sub_rs).unwrap();
    assert!(
        after_consumer.contains("use crate::RootCfg;"),
        "expected crate root symbol import `use crate::RootCfg;`:\n{after_consumer}"
    );
    assert!(
        !after_consumer.contains("noise::name") && !after_consumer.contains("noise::label"),
        "field access `w.name` and method call `w.label()` must NOT trigger imports:\n{after_consumer}"
    );
    assert_eq!(res.data.as_ref().unwrap()["errors"], 0);

    // 2. Binary-only crate (`src/main.rs` without `src/lib.rs`) + `mod.rs` layout.
    let bin_dir = make_temp_crate("binonly");
    let broot = bin_dir.path();
    fs::create_dir_all(broot.join("src/models")).unwrap();
    fs::write(broot.join("src/models/mod.rs"), "pub struct Widget;\n").unwrap();
    let main_rs = broot.join("src/main.rs");
    fs::write(&main_rs, "mod models;\n\nfn main() {}\n").unwrap();

    let bin_backend = RustWorkspaceBackend::new(broot.join("Cargo.toml"));
    let bin_res = bin_backend
        .refactor_semantic_edit(
            "edit",
            "src/main.rs",
            &json!({
                "arguments": {
                    "verify": "cargo",
                    "oldText": "fn main() {}",
                    "newText": "fn main() {\n    let _: Option<Widget> = None;\n}"
                }
            }),
            "apply",
        )
        .await;
    assert_eq!(bin_res.status, "ok", "main.rs edit failed: {}", bin_res.summary);
    let after_main = fs::read_to_string(&main_rs).unwrap();
    assert!(
        after_main.contains("use crate::models::Widget;"),
        "expected `use crate::models::Widget;` in main.rs:\n{after_main}"
    );
    assert_eq!(bin_res.data.as_ref().unwrap()["errors"], 0);
}
