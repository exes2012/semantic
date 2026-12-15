//! Extended edge-case integration fixtures for `refactor(operation="move_items")`.
//!
//! Covers all 8 tricky Rust reference & visibility cases with real `cargo check --all-targets`
//! (and `--workspace` for multi-crate fixtures) on a shared `CARGO_TARGET_DIR`:
//! 1. Glob import `use crate::alpha::*;`
//! 2. Multi-line & nested grouped `use crate::{alpha::{sub::{moved, keep}, top}}`
//! 3. `self::` relative paths + `pub use` re-exports in parent modules
//! 4. Cross-crate workspace callers referencing `<crate_ident>::alpha::Sym`
//! 5. External visibility rejection when destination module is private (`mod internal;`)
//! 6. External visibility preservation when `reExport: true` keeps `pub use` at old module
//! 7. Moving a function that calls a private helper remaining in source (explicit warning + fix)
//! 8. Paths to moved symbols inside macro invocations (`assert_eq!(a::f(), 1)`, `vec![a::f()]`)

use std::path::{Path, PathBuf};
use std::process::Command;

use rust_backend::RustWorkspaceBackend;
use serde_json::json;

fn shared_cargo_target_dir() -> PathBuf {
    std::env::temp_dir().join("semantic-fixture-shared-target")
}

struct EdgeFixture {
    root: PathBuf,
    is_workspace: bool,
}

impl EdgeFixture {
    fn single_crate(tag: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "semantic-mv-edge-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname = \"mve_{tag}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        Self::write_files(&root, files);
        Self {
            root,
            is_workspace: false,
        }
    }

    fn workspace(tag: &str, members: &[&str], files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "semantic-mv-ws-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let members_toml = members
            .iter()
            .map(|m| format!("\"{m}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[workspace]\nresolver = \"2\"\nmembers = [{members_toml}]\n"),
        )
        .unwrap();
        Self::write_files(&root, files);
        Self {
            root,
            is_workspace: true,
        }
    }

    fn write_files(root: &Path, files: &[(&str, &str)]) {
        for (rel, body) in files {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, body).unwrap();
        }
    }

    fn backend(&self) -> RustWorkspaceBackend {
        RustWorkspaceBackend::new(self.root.join("Cargo.toml"))
    }

    fn assert_cargo_check_passes(&self, label: &str) {
        let mut cmd = Command::new("cargo");
        cmd.arg("check");
        if self.is_workspace {
            cmd.arg("--workspace");
        }
        cmd.arg("--all-targets")
            .env("CARGO_TARGET_DIR", shared_cargo_target_dir())
            .current_dir(&self.root);
        let out = cmd.output().expect("cargo check must launch");
        assert!(
            out.status.success(),
            "[{label}] cargo check FAILED (exit {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).unwrap()
    }
}

impl Drop for EdgeFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn edge1_glob_import_use_star_adds_destination_import_and_compiles() {
    let alpha_rs = "pub fn moved_fn(x: i32) -> i32 { x + 10 }\npub fn stay_fn(x: i32) -> i32 { x + 1 }\n";
    let beta_rs = "pub fn beta_base() -> i32 { 0 }\n";
    let caller_rs = "use crate::alpha::*;\n\npub fn run() -> i32 {\n    moved_fn(stay_fn(5))\n}\n";
    let lib_rs = "pub mod alpha;\npub mod beta;\npub mod caller;\n";

    let fx = EdgeFixture::single_crate(
        "glob",
        &[
            ("src/lib.rs", lib_rs),
            ("src/alpha.rs", alpha_rs),
            ("src/beta.rs", beta_rs),
            ("src/caller.rs", caller_rs),
        ],
    );
    fx.assert_cargo_check_passes("glob pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "apply",
                "arguments": { "to": "src/beta.rs", "items": ["moved_fn"] }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "glob move failed: {}", res.summary);
    let caller_after = fx.read("src/caller.rs");
    assert!(
        caller_after.contains("use crate::alpha::*;")
            && caller_after.contains("use crate::beta::moved_fn;"),
        "glob caller must preserve wildcard and add destination import:\n{caller_after}"
    );
    fx.assert_cargo_check_passes("glob after apply");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("src/caller.rs"), caller_rs);
    fx.assert_cargo_check_passes("glob after undo");
}

#[tokio::test]
async fn edge2_multiline_and_nested_grouped_use_trees_rewritten_cleanly() {
    let sub_a = "pub fn deep_moved() -> i32 { 7 }\npub fn deep_kept() -> i32 { 3 }\n";
    let sub_b = "pub fn target_existing() -> i32 { 1 }\n";
    let top_mod = "pub mod sub_a;\npub mod sub_b;\npub fn top_keep() -> i32 { 2 }\n";
    let consumer = "use crate::top::{\n    sub_a::{\n        deep_moved,\n        deep_kept,\n    },\n    top_keep,\n};\n\npub fn total() -> i32 {\n    deep_moved() + deep_kept() + top_keep()\n}\n";
    let lib_rs = "pub mod top;\npub mod consumer;\n";

    let fx = EdgeFixture::single_crate(
        "nested",
        &[
            ("src/lib.rs", lib_rs),
            ("src/top/mod.rs", top_mod),
            ("src/top/sub_a.rs", sub_a),
            ("src/top/sub_b.rs", sub_b),
            ("src/consumer.rs", consumer),
        ],
    );
    fx.assert_cargo_check_passes("nested pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/top/sub_a.rs",
                "mode": "apply",
                "arguments": { "to": "src/top/sub_b.rs", "items": ["deep_moved"] }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "nested move failed: {}", res.summary);
    let after = fx.read("src/consumer.rs");
    assert!(
        after.contains("use crate::top::sub_b::deep_moved;")
            && after.contains("deep_kept")
            && after.contains("top_keep"),
        "nested multi-line use must split moved entry cleanly:\n{after}"
    );
    fx.assert_cargo_check_passes("nested after apply");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("src/consumer.rs"), consumer);
    fx.assert_cargo_check_passes("nested after undo");
}

#[tokio::test]
async fn edge3_self_relative_paths_and_pub_use_reexport_preserved() {
    let a_rs = "pub fn exported_fn() -> i32 { 42 }\npub fn stay_fn() -> i32 { 8 }\n";
    let b_rs = "pub fn b_base() -> i32 { 0 }\n";
    let facade_mod = "pub mod a;\npub mod b;\n\npub use self::a::{exported_fn, stay_fn};\n\npub fn direct_self_call() -> i32 {\n    self::a::exported_fn() + stay_fn()\n}\n";
    let lib_rs = "pub mod facade;\n\npub fn downstream() -> i32 {\n    facade::exported_fn() + facade::direct_self_call()\n}\n";

    let fx = EdgeFixture::single_crate(
        "selfre",
        &[
            ("src/lib.rs", lib_rs),
            ("src/facade/mod.rs", facade_mod),
            ("src/facade/a.rs", a_rs),
            ("src/facade/b.rs", b_rs),
        ],
    );
    fx.assert_cargo_check_passes("selfre pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/facade/a.rs",
                "mode": "apply",
                "arguments": { "to": "src/facade/b.rs", "items": ["exported_fn"] }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "self/pub-use move failed: {}", res.summary);
    let mod_after = fx.read("src/facade/mod.rs");
    assert!(
        mod_after.contains("pub use self::a::stay_fn;")
            && mod_after.contains("pub use self::b::exported_fn;")
            && mod_after.contains("self::b::exported_fn()"),
        "facade/mod.rs must preserve pub use visibility and rewrite self:: path:\n{mod_after}"
    );
    fx.assert_cargo_check_passes("selfre after apply");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("src/facade/mod.rs"), facade_mod);
    fx.assert_cargo_check_passes("selfre after undo");
}

#[tokio::test]
async fn edge4_cross_crate_workspace_caller_rewritten_by_crate_name() {
    let core_toml = "[package]\nname = \"mve-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let app_toml = "[package]\nname = \"mve-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmve-core = { path = \"../mve-core\" }\n";
    let core_lib = "pub mod alpha;\npub mod beta;\n";
    let core_alpha = "pub fn shared_calc(x: i32) -> i32 { x * 3 }\npub fn core_keep() -> i32 { 1 }\n";
    let core_beta = "pub fn beta_ok() -> i32 { 2 }\n";
    let app_lib = "use mve_core::alpha::shared_calc;\n\npub fn run_app() -> i32 {\n    shared_calc(4) + mve_core::alpha::shared_calc(5)\n}\n";

    let fx = EdgeFixture::workspace(
        "xcrate",
        &["crates/mve-core", "crates/mve-app"],
        &[
            ("crates/mve-core/Cargo.toml", core_toml),
            ("crates/mve-core/src/lib.rs", core_lib),
            ("crates/mve-core/src/alpha.rs", core_alpha),
            ("crates/mve-core/src/beta.rs", core_beta),
            ("crates/mve-app/Cargo.toml", app_toml),
            ("crates/mve-app/src/lib.rs", app_lib),
        ],
    );
    fx.assert_cargo_check_passes("xcrate pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "crates/mve-core/src/alpha.rs",
                "mode": "apply",
                "arguments": {
                    "to": "crates/mve-core/src/beta.rs",
                    "items": ["shared_calc"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "cross-crate move failed: {}", res.summary);
    let app_after = fx.read("crates/mve-app/src/lib.rs");
    assert!(
        app_after.contains("use mve_core::beta::shared_calc;")
            && app_after.contains("mve_core::beta::shared_calc(5)"),
        "sibling workspace crate must update crate-qualified paths:\n{app_after}"
    );
    fx.assert_cargo_check_passes("xcrate after apply");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("crates/mve-app/src/lib.rs"), app_lib);
    fx.assert_cargo_check_passes("xcrate after undo");
}

#[tokio::test]
async fn edge5_and_6_external_visibility_rejects_private_dst_and_succeeds_with_reexport() {
    let core_toml = "[package]\nname = \"mve-vis-core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let app_toml = "[package]\nname = \"mve-vis-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmve-vis-core = { path = \"../mve-vis-core\" }\n";
    // `internal` is PRIVATE (`mod internal;`), so external crate `mve-vis-app` CANNOT call `mve_vis_core::internal::api_fn`!
    let core_lib = "pub mod api;\nmod internal;\n";
    let core_api = "pub fn api_fn(x: i32) -> i32 { x + 100 }\npub fn api_keep() -> i32 { 1 }\n";
    let core_internal = "pub(crate) fn hidden_helper() -> i32 { 2 }\n";
    let app_lib = "use mve_vis_core::api::api_fn;\n\npub fn call_api() -> i32 {\n    api_fn(5)\n}\n";

    let fx = EdgeFixture::workspace(
        "visgate",
        &["crates/mve-vis-core", "crates/mve-vis-app"],
        &[
            ("crates/mve-vis-core/Cargo.toml", core_toml),
            ("crates/mve-vis-core/src/lib.rs", core_lib),
            ("crates/mve-vis-core/src/api.rs", core_api),
            ("crates/mve-vis-core/src/internal.rs", core_internal),
            ("crates/mve-vis-app/Cargo.toml", app_toml),
            ("crates/mve-vis-app/src/lib.rs", app_lib),
        ],
    );
    fx.assert_cargo_check_passes("visgate pre");
    let backend = fx.backend();

    // Case A (default reExport=false): MUST reject cleanly before writing any file!
    let rejected = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "crates/mve-vis-core/src/api.rs",
                "mode": "apply",
                "arguments": {
                    "to": "crates/mve-vis-core/src/internal.rs",
                    "items": ["api_fn"]
                }
            }),
        )
        .await;
    assert_eq!(
        rejected.status, "error",
        "moving externally referenced fn into private mod must reject: {}",
        rejected.summary
    );
    assert!(
        rejected.summary.contains("internal")
            && rejected.summary.contains("not `pub`")
            && rejected.summary.contains("reExport=true"),
        "error must explain blocked private module and reExport=true option: {}",
        rejected.summary
    );
    assert_eq!(fx.read("crates/mve-vis-core/src/api.rs"), core_api);
    assert_eq!(fx.read("crates/mve-vis-app/src/lib.rs"), app_lib);

    // Case B (reExport=true): MUST succeed, leave `pub use crate::internal::api_fn;` in api.rs,
    // keep external caller untouched, and pass workspace `cargo check --workspace --all-targets`!
    let ok_reexport = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "crates/mve-vis-core/src/api.rs",
                "mode": "apply",
                "arguments": {
                    "to": "crates/mve-vis-core/src/internal.rs",
                    "items": ["api_fn"],
                    "reExport": true
                }
            }),
        )
        .await;
    assert_eq!(
        ok_reexport.status, "ok",
        "reExport=true into private mod failed: {}",
        ok_reexport.summary
    );
    assert!(
        fx.read("crates/mve-vis-core/src/api.rs")
            .contains("pub use crate::internal::api_fn;"),
        "api.rs must keep pub use re-export:\n{}",
        fx.read("crates/mve-vis-core/src/api.rs")
    );
    assert_eq!(
        fx.read("crates/mve-vis-app/src/lib.rs"),
        app_lib,
        "external caller stays unchanged when reExport=true"
    );
    fx.assert_cargo_check_passes("visgate after reExport=true");

    let undo_id = ok_reexport.data.as_ref().unwrap()["undoId"]
        .as_str()
        .unwrap()
        .to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("crates/mve-vis-core/src/api.rs"), core_api);
    assert_eq!(fx.read("crates/mve-vis-core/src/internal.rs"), core_internal);
    fx.assert_cargo_check_passes("visgate after undo");
}

#[tokio::test]
async fn edge7_private_helper_remaining_in_source_warns_and_moving_both_compiles() {
    let alpha_rs = "fn secret_scale(x: f32) -> f32 {\n    x * 0.5\n}\n\npub fn apply_scale(x: f32) -> f32 {\n    secret_scale(x)\n}\n\npub fn alpha_other() -> f32 { 1.0 }\n";
    let beta_rs = "pub fn beta_other() -> f32 { 2.0 }\n";
    let lib_rs = "pub mod alpha;\npub mod beta;\n\npub fn run() -> f32 { alpha::apply_scale(4.0) }\n";

    let fx = EdgeFixture::single_crate(
        "privhlp",
        &[
            ("src/lib.rs", lib_rs),
            ("src/alpha.rs", alpha_rs),
            ("src/beta.rs", beta_rs),
        ],
    );
    fx.assert_cargo_check_passes("privhlp pre");
    let backend = fx.backend();

    // 1. Preview moving ONLY `apply_scale` -> must surface `privateDependencies` + warning naming `secret_scale`!
    let preview = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "preview",
                "arguments": { "to": "src/beta.rs", "items": ["apply_scale"] }
            }),
        )
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    let data = preview.data.as_ref().unwrap();
    let priv_deps = data["privateDependencies"]
        .as_array()
        .expect("privateDependencies array must be present");
    assert!(
        priv_deps
            .iter()
            .any(|d| d["movedItem"] == "apply_scale" && d["helper"] == "secret_scale"),
        "expected secret_scale dependency, got: {priv_deps:?}"
    );
    assert!(
        preview.summary.contains("secret_scale"),
        "summary warning must mention secret_scale: {}",
        preview.summary
    );

    // 2. Moving BOTH `secret_scale` and `apply_scale` together -> zero private-helper warnings + compiles!
    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/beta.rs",
                    "items": ["secret_scale", "apply_scale"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "moving both failed: {}", res.summary);
    assert!(res.data.as_ref().unwrap().get("privateDependencies").is_none());
    fx.assert_cargo_check_passes("privhlp after moving both");
}

#[tokio::test]
async fn edge8_paths_inside_macros_assert_eq_and_vec_are_rewritten_and_compile() {
    let a_rs = "pub fn f() -> i32 { 1 }\npub fn keep_a() -> i32 { 2 }\n";
    let b_rs = "pub fn keep_b() -> i32 { 3 }\n";
    let caller_rs = "pub fn build_vals() -> Vec<i32> {\n    vec![crate::a::f(), crate::a::f() + 1]\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_macro_paths() {\n        assert_eq!(crate::a::f(), 1);\n        assert_eq!(super::build_vals(), vec![1, 2]);\n    }\n}\n";
    let lib_rs = "pub mod a;\npub mod b;\npub mod caller;\n\n#[cfg(test)]\nmod root_tests {\n    #[test]\n    fn root_macro_check() {\n        assert_eq!(crate::a::f(), 1);\n        let items = vec![crate::a::f()];\n        assert_eq!(items.len(), 1);\n    }\n}\n\npub fn root_vec() -> Vec<i32> {\n    vec![a::f()]\n}\n";

    let fx = EdgeFixture::single_crate(
        "macros",
        &[
            ("src/lib.rs", lib_rs),
            ("src/a.rs", a_rs),
            ("src/b.rs", b_rs),
            ("src/caller.rs", caller_rs),
        ],
    );
    fx.assert_cargo_check_passes("macros pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/a.rs",
                "mode": "apply",
                "arguments": { "to": "src/b.rs", "items": ["f"] }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "macro-path move failed: {}", res.summary);
    let caller_after = fx.read("src/caller.rs");
    let lib_after = fx.read("src/lib.rs");
    assert!(
        caller_after.contains("vec![crate::b::f(), crate::b::f() + 1]")
            && caller_after.contains("assert_eq!(crate::b::f(), 1);"),
        "caller macro paths must rewrite cleanly:\n{caller_after}"
    );
    assert!(
        lib_after.contains("assert_eq!(crate::b::f(), 1);")
            && lib_after.contains("vec![b::f()]"),
        "lib.rs macro paths must rewrite cleanly:\n{lib_after}"
    );
    fx.assert_cargo_check_passes("macros after apply");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("src/caller.rs"), caller_rs);
    assert_eq!(fx.read("src/lib.rs"), lib_rs);
    fx.assert_cargo_check_passes("macros after undo");
}
