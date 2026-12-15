//! Integration fixtures for `refactor(operation="move_items")`.
//!
//! Verifies:
//! 1. Moving items into an ALREADY EXISTING destination file (byte-for-byte preservation,
//!    placement before `#[cfg(test)]`, stale self-import cleanup, source import insertion,
//!    grouped/single/direct/integration-test reference rewriting, `cargo check --all-targets`,
//!    and full multi-file `undo`).
//! 2. Name conflict detection in destination (direct declaration collision AND unrelated `use`
//!    import collision) aborting cleanly with zero files modified.
//! 3. `preview` -> `commit` isolation and moving into a brand-new sibling module with caller
//!    reference updates + `mod` registration + `undo`.
//! 4. Moving `struct` + `impl` together across sibling submodules with `super::` relative import
//!    rewriting.

use std::path::PathBuf;
use std::process::Command;

use rust_backend::RustWorkspaceBackend;
use serde_json::json;

struct MoveFixture {
    root: PathBuf,
}

impl MoveFixture {
    fn new(tag: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "semantic-move-items-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname = \"mv_{tag}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        for (rel, body) in files {
            let p = root.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, body).unwrap();
        }
        Self { root }
    }

    fn backend(&self) -> RustWorkspaceBackend {
        RustWorkspaceBackend::new(self.root.join("Cargo.toml"))
    }

    fn assert_cargo_check_passes(&self, label: &str) {
        let out = Command::new("cargo")
            .args(["check", "--all-targets"])
            .env(
                "CARGO_TARGET_DIR",
                std::env::temp_dir().join("semantic-fixture-shared-target"),
            )
            .current_dir(&self.root)
            .output()
            .expect("cargo check must launch");
        assert!(
            out.status.success(),
            "[{label}] cargo check --all-targets FAILED (exit {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).unwrap()
    }

    fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).exists()
    }
}

impl Drop for MoveFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn assert_byte_exact(haystack: &str, expected: &str, label: &str) {
    assert!(
        haystack
            .as_bytes()
            .windows(expected.len())
            .any(|w| w == expected.as_bytes()),
        "[{label}] moved block is NOT byte-identical!\n--- expected ---\n{expected}\n--- actual ---\n{haystack}"
    );
}

#[tokio::test]
async fn move_items_existing_destination_updates_all_caller_references_and_undoes() {
    let expected_fn = "/// Computes linear gain from dB.\n#[inline]\npub fn compute_gain(db: f32) -> f32 {\n    10.0_f32.powf(db / 20.0)\n}";
    let alpha_rs = format!(
        "{expected_fn}\n\npub fn keep_in_alpha() -> f32 {{\n    compute_gain(-6.0)\n}}\n"
    );
    let beta_rs = "use crate::alpha::compute_gain;\n\npub fn beta_existing() -> f32 {\n    compute_gain(0.0) + 1.0\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn beta_works() {\n        assert!(beta_existing() > 1.0);\n    }\n}\n";
    let consumer_rs = "use crate::alpha::{compute_gain, keep_in_alpha};\n\npub fn combined() -> f32 {\n    compute_gain(0.0) + keep_in_alpha() + crate::alpha::compute_gain(-3.0)\n}\n";
    let lib_rs = "pub mod alpha;\npub mod beta;\npub mod consumer;\n\npub fn root_call() -> f32 {\n    alpha::compute_gain(0.0) + beta::beta_existing() + consumer::combined()\n}\n";
    let smoke_test = "use mv_fx1::alpha::compute_gain;\n\n#[test]\nfn integration_calls_moved_fn() {\n    assert!(compute_gain(0.0) > 0.5);\n    assert!(mv_fx1::alpha::compute_gain(-6.0) > 0.1);\n}\n";

    let fx = MoveFixture::new(
        "fx1",
        &[
            ("src/lib.rs", lib_rs),
            ("src/alpha.rs", &alpha_rs),
            ("src/beta.rs", beta_rs),
            ("src/consumer.rs", consumer_rs),
            ("tests/smoke.rs", smoke_test),
        ],
    );
    fx.assert_cargo_check_passes("fx1 pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/beta.rs",
                    "items": ["compute_gain"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "move_items failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();
    assert_eq!(data["destinationExisted"], json!(true));

    // 1. Byte-exact preservation + placed BEFORE #[cfg(test)] in destination + stale self-import stripped.
    let beta_after = fx.read("src/beta.rs");
    assert_byte_exact(&beta_after, expected_fn, "compute_gain in beta");
    assert!(
        beta_after.find("pub fn compute_gain").unwrap() < beta_after.find("#[cfg(test)]").unwrap(),
        "moved prod item must be placed before #[cfg(test)]:\n{beta_after}"
    );
    assert!(
        !beta_after.contains("use crate::alpha::compute_gain"),
        "stale self-import must be stripped from beta:\n{beta_after}"
    );

    // 2. Source imports `crate::beta::compute_gain` because `keep_in_alpha` still calls it.
    let alpha_after = fx.read("src/alpha.rs");
    assert!(!alpha_after.contains("pub fn compute_gain"));
    assert!(alpha_after.contains("use crate::beta::compute_gain;"), "alpha:\n{alpha_after}");

    // 3. Consumer grouped `use` split cleanly + direct qualified path updated.
    let consumer_after = fx.read("src/consumer.rs");
    assert!(
        consumer_after.contains("use crate::alpha::keep_in_alpha;")
            && consumer_after.contains("use crate::beta::compute_gain;")
            && consumer_after.contains("crate::beta::compute_gain(-3.0)"),
        "consumer:\n{consumer_after}"
    );

    // 4. Root `lib.rs` and integration test `tests/smoke.rs` updated.
    assert!(fx.read("src/lib.rs").contains("beta::compute_gain(0.0)"));
    let smoke_after = fx.read("tests/smoke.rs");
    assert!(
        smoke_after.contains("use mv_fx1::beta::compute_gain;")
            && smoke_after.contains("mv_fx1::beta::compute_gain(-6.0)"),
        "smoke:\n{smoke_after}"
    );

    // 5. Real `cargo check --all-targets` compiles cleanly (including tests/smoke.rs & unit tests)!
    fx.assert_cargo_check_passes("fx1 after move_items");

    // 6. Atomic multi-file undo restores ALL 5 files byte-for-byte.
    let undo_id = data["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
    assert_eq!(fx.read("src/alpha.rs"), alpha_rs);
    assert_eq!(fx.read("src/beta.rs"), beta_rs);
    assert_eq!(fx.read("src/consumer.rs"), consumer_rs);
    assert_eq!(fx.read("src/lib.rs"), lib_rs);
    assert_eq!(fx.read("tests/smoke.rs"), smoke_test);
    fx.assert_cargo_check_passes("fx1 after undo");
}

#[tokio::test]
async fn move_items_rejects_name_and_unrelated_import_conflicts_without_writing() {
    let alpha_rs = "pub fn collide() -> i32 { 1 }\n";
    let beta_rs = "pub fn collide() -> i32 { 2 }\n";
    let other_rs = "pub fn collide() -> i32 { 3 }\n";
    let gamma_rs = "use crate::other::collide;\n\npub fn use_other() -> i32 { collide() }\n";
    let lib_rs = "pub mod alpha;\npub mod beta;\npub mod gamma;\npub mod other;\n";

    let fx = MoveFixture::new(
        "fx2",
        &[
            ("src/lib.rs", lib_rs),
            ("src/alpha.rs", alpha_rs),
            ("src/beta.rs", beta_rs),
            ("src/other.rs", other_rs),
            ("src/gamma.rs", gamma_rs),
        ],
    );
    let backend = fx.backend();

    // 1. Direct declaration name conflict in `beta.rs`
    let err1 = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "apply",
                "arguments": { "to": "src/beta.rs", "items": ["collide"] }
            }),
        )
        .await;
    assert_eq!(err1.status, "error", "expected direct conflict error: {}", err1.summary);
    assert!(
        err1.summary.contains("Name conflict") && err1.summary.contains("collide") && err1.summary.contains("line 1"),
        "conflict message must cite symbol and line: {}",
        err1.summary
    );
    assert_eq!(fx.read("src/alpha.rs"), alpha_rs);
    assert_eq!(fx.read("src/beta.rs"), beta_rs);

    // 2. Unrelated `use crate::other::collide;` import conflict in `gamma.rs`
    let err2 = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "apply",
                "arguments": { "to": "src/gamma.rs", "items": ["collide"] }
            }),
        )
        .await;
    assert_eq!(err2.status, "error", "expected import conflict error: {}", err2.summary);
    assert!(
        err2.summary.contains("conflicts with existing import") && err2.summary.contains("collide"),
        "import conflict message: {}",
        err2.summary
    );
    assert_eq!(fx.read("src/alpha.rs"), alpha_rs);
    assert_eq!(fx.read("src/gamma.rs"), gamma_rs);
}

#[tokio::test]
async fn move_items_new_sibling_preview_commit_and_undo() {
    let helper = "pub fn double_val(v: i32) -> i32 {\n    v * 2\n}";
    let alpha_rs = format!("{helper}\n\npub fn keep_alpha() -> i32 {{ 5 }}\n");
    let lib_rs = "pub mod alpha;\n\npub fn run() -> i32 {\n    alpha::double_val(alpha::keep_alpha())\n}\n";

    let fx = MoveFixture::new("fx3", &[("src/lib.rs", lib_rs), ("src/alpha.rs", &alpha_rs)]);
    fx.assert_cargo_check_passes("fx3 pre");
    let backend = fx.backend();

    let preview = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/alpha.rs",
                "mode": "preview",
                "arguments": { "to": "src/gamma.rs", "items": ["double_val"] }
            }),
        )
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    assert!(!fx.exists("src/gamma.rs"), "preview must not create destination");
    assert_eq!(fx.read("src/lib.rs"), lib_rs, "preview must not modify lib.rs");

    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .unwrap()
        .to_string();
    let committed = backend
        .handle_tool("refactor", json!({ "operation": "commit", "target": tx_id }))
        .await;
    assert_eq!(committed.status, "ok", "commit failed: {}", committed.summary);
    assert_byte_exact(&fx.read("src/gamma.rs"), helper, "double_val in gamma");
    let lib_after = fx.read("src/lib.rs");
    assert!(
        lib_after.contains("pub mod gamma;") && lib_after.contains("gamma::double_val("),
        "lib.rs after commit:\n{lib_after}"
    );
    fx.assert_cargo_check_passes("fx3 after commit");

    let undo_id = committed.data.as_ref().unwrap()["undoId"]
        .as_str()
        .unwrap()
        .to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
    assert!(!fx.exists("src/gamma.rs"));
    assert_eq!(fx.read("src/alpha.rs"), alpha_rs);
    assert_eq!(fx.read("src/lib.rs"), lib_rs);
    fx.assert_cargo_check_passes("fx3 after undo");
}

#[tokio::test]
async fn move_items_struct_and_impl_with_super_relative_caller_rewrite() {
    let widget_struct = "pub struct Widget {\n    val: i32,\n}";
    let widget_impl = "impl Widget {\n    pub fn new(val: i32) -> Self { Self { val } }\n    pub fn value(&self) -> i32 { self.val }\n}";
    let a_rs = format!("{widget_struct}\n\n{widget_impl}\n\npub fn a_keep() -> i32 {{ 1 }}\n");
    let b_rs = "pub fn b_existing() -> i32 { 2 }\n";
    let c_rs = "use super::a::Widget;\n\npub fn make() -> i32 {\n    Widget::new(9).value()\n}\n";
    let sub_mod = "pub mod a;\npub mod b;\npub mod c;\n";
    let lib_rs = "pub mod sub;\n";

    let fx = MoveFixture::new(
        "fx4",
        &[
            ("src/lib.rs", lib_rs),
            ("src/sub/mod.rs", sub_mod),
            ("src/sub/a.rs", &a_rs),
            ("src/sub/b.rs", b_rs),
            ("src/sub/c.rs", c_rs),
        ],
    );
    fx.assert_cargo_check_passes("fx4 pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/sub/a.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/sub/b.rs",
                    "items": ["Widget", "impl Widget"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "fx4 move_items failed: {}", res.summary);
    assert_byte_exact(&fx.read("src/sub/b.rs"), widget_struct, "Widget struct");
    assert_byte_exact(&fx.read("src/sub/b.rs"), widget_impl, "impl Widget");
    assert!(
        fx.read("src/sub/c.rs").contains("use super::b::Widget;"),
        "c.rs super:: import must update:\n{}",
        fx.read("src/sub/c.rs")
    );
    fx.assert_cargo_check_passes("fx4 after move_items");
}
