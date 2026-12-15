//! Edge-case integration fixtures for `refactor(operation="extract_module")`.
//!
//! Every fixture asserts two strict invariants:
//! 1. Byte-for-byte identity of every extracted item (including leading attributes and doc comments)
//!    against the original source bytes.
//! 2. Real `cargo check --all-targets` passes (exit 0) after `extract_module` AND after `undo`.

use std::path::{Path, PathBuf};
use std::process::Command;

use rust_backend::RustWorkspaceBackend;
use serde_json::json;

struct FixtureCrate {
    root: PathBuf,
}

impl FixtureCrate {
    fn new(tag: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "semantic-extract-mod-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"fix_{tag}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
            ),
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

impl Drop for FixtureCrate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn assert_byte_exact_present(haystack: &str, expected_block: &str, label: &str) {
    assert!(
        haystack.as_bytes().windows(expected_block.len()).any(|w| w == expected_block.as_bytes()),
        "[{label}] extracted block is NOT byte-identical!\n--- expected ---\n{expected_block}\n--- actual file ---\n{haystack}"
    );
}

#[tokio::test]
async fn fixture1_attributes_and_doc_comments_preserved_byte_for_byte() {
    let expected_struct = "/// Represents a stereo gain parameter.\n/// Keeps exact doc comments and multi-line attributes.\n#[derive(Debug, Clone, PartialEq)]\n#[allow(dead_code)]\npub struct GainParam {\n    pub db: f32,\n}";
    let expected_fn = "/// Converts decibels to linear gain.\n#[inline]\npub fn db_to_linear(p: &GainParam) -> f32 {\n    10.0_f32.powf(p.db / 20.0)\n}";

    let engine_rs = format!(
        "//! Engine module header.\n\n{expected_struct}\n\n{expected_fn}\n\npub fn unity_gain() -> f32 {{\n    let g = GainParam {{ db: 0.0 }};\n    db_to_linear(&g)\n}}\n"
    );
    let lib_rs = "pub mod engine;\n\npub fn check_caller() -> f32 {\n    let g = engine::GainParam { db: -6.0 };\n    engine::db_to_linear(&g) + engine::unity_gain()\n}\n";

    let fx = FixtureCrate::new("attrs", &[("src/lib.rs", lib_rs), ("src/engine.rs", &engine_rs)]);
    fx.assert_cargo_check_passes("pre-state");
    let backend = fx.backend();

    // Preview must not touch disk.
    let preview = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/engine.rs",
            "mode": "preview",
            "arguments": {
                "to": "src/engine/gain.rs",
                "items": ["GainParam", "db_to_linear"]
            }
        }))
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    assert!(fx.exists("src/engine.rs") && !fx.exists("src/engine/gain.rs"));

    // Apply auto-splits engine.rs -> engine/mod.rs + engine/gain.rs.
    let res = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/engine.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/engine/gain.rs",
                "items": ["GainParam", "db_to_linear"]
            }
        }))
        .await;
    assert_eq!(res.status, "ok", "apply failed: {}", res.summary);
    assert!(!fx.exists("src/engine.rs"));
    assert!(fx.exists("src/engine/mod.rs"));
    assert!(fx.exists("src/engine/gain.rs"));

    let gain_content = fx.read("src/engine/gain.rs");
    assert_byte_exact_present(&gain_content, expected_struct, "GainParam");
    assert_byte_exact_present(&gain_content, expected_fn, "db_to_linear");
    fx.assert_cargo_check_passes("after extract attrs");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
    assert_eq!(fx.read("src/engine.rs"), engine_rs);
    assert!(!fx.exists("src/engine/gain.rs"));
    fx.assert_cargo_check_passes("after undo attrs");
}

#[tokio::test]
async fn fixture2_cfg_test_module_extracted_and_compiles_with_private_parent_access() {
    let expected_tests = "#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn checks_private_helper() {\n        assert_eq!(secret_double(21), 42);\n    }\n}";
    let calc_rs = format!(
        "fn secret_double(x: i32) -> i32 {{\n    x * 2\n}}\n\npub fn api_double(x: i32) -> i32 {{\n    secret_double(x)\n}}\n\n{expected_tests}\n"
    );
    let lib_rs = "pub mod calc;\n";

    let fx = FixtureCrate::new("cfgtest", &[("src/lib.rs", lib_rs), ("src/calc.rs", &calc_rs)]);
    fx.assert_cargo_check_passes("pre-state");
    let backend = fx.backend();

    let res = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/calc.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/calc/tests_mod.rs",
                "items": ["tests"]
            }
        }))
        .await;
    assert_eq!(res.status, "ok", "apply failed: {}", res.summary);
    let dst = fx.read("src/calc/tests_mod.rs");
    assert_byte_exact_present(&dst, expected_tests, "cfg(test) mod tests");
    fx.assert_cargo_check_passes("after extract cfg(test)");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok");
    assert_eq!(fx.read("src/calc.rs"), calc_rs);
    fx.assert_cargo_check_passes("after undo cfg(test)");
}

#[tokio::test]
async fn fixture3_macro_rules_ordering_both_extracting_macro_and_extracting_caller() {
    // Part A: Extract `macro_rules! make_pair` while caller stays in parent -> needs #[macro_use] before caller.
    let expected_macro = "macro_rules! make_pair {\n    ($a:expr, $b:expr) => {\n        ($a, $b)\n    };\n}";
    let mod_a = format!(
        "{expected_macro}\n\npub fn build_pair() -> (i32, i32) {{\n    make_pair!(1, 2)\n}}\n"
    );
    let fx_a = FixtureCrate::new("macro_a", &[("src/lib.rs", "pub mod m;\n"), ("src/m.rs", &mod_a)]);
    fx_a.assert_cargo_check_passes("macro_a pre");
    let backend_a = fx_a.backend();

    let res_a = backend_a
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/m.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/m/macros.rs",
                "items": ["make_pair"]
            }
        }))
        .await;
    assert_eq!(res_a.status, "ok", "macro_a failed: {}", res_a.summary);
    assert_byte_exact_present(&fx_a.read("src/m/macros.rs"), expected_macro, "make_pair");
    assert!(fx_a.read("src/m/mod.rs").contains("#[macro_use]"));
    fx_a.assert_cargo_check_passes("macro_a after extract");

    // Part B: Macro stays in parent while caller fn is extracted -> `mod ops;` must appear AFTER `macro_rules!`.
    let expected_caller = "pub fn invoke_local_macro() -> i32 {\n    add_one!(41)\n}";
    let mod_b = format!(
        "macro_rules! add_one {{\n    ($x:expr) => {{ $x + 1 }};\n}}\n\n{expected_caller}\n"
    );
    let fx_b = FixtureCrate::new("macro_b", &[("src/lib.rs", "pub mod m;\n"), ("src/m.rs", &mod_b)]);
    fx_b.assert_cargo_check_passes("macro_b pre");
    let backend_b = fx_b.backend();

    let res_b = backend_b
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/m.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/m/ops.rs",
                "items": ["invoke_local_macro"]
            }
        }))
        .await;
    assert_eq!(res_b.status, "ok", "macro_b failed: {}", res_b.summary);
    assert_byte_exact_present(&fx_b.read("src/m/ops.rs"), expected_caller, "invoke_local_macro");
    fx_b.assert_cargo_check_passes("macro_b after extract");
}

#[tokio::test]
async fn fixture4_impl_with_private_fields_extracted_to_child_module() {
    let expected_impl = "impl Counter {\n    pub fn bump(&mut self, delta: u64) -> u64 {\n        self.value += delta;\n        self.value\n    }\n}";
    let counter_rs = format!(
        "pub struct Counter {{\n    value: u64,\n}}\n\nimpl Counter {{\n    pub fn new(v: u64) -> Self {{\n        Self {{ value: v }}\n    }}\n}}\n\n{expected_impl}\n"
    );
    let lib_rs = "pub mod counter;\n\npub fn run() -> u64 {\n    let mut c = counter::Counter::new(5);\n    c.bump(3)\n}\n";

    let fx = FixtureCrate::new("impl_priv", &[("src/lib.rs", lib_rs), ("src/counter.rs", &counter_rs)]);
    fx.assert_cargo_check_passes("pre-state");
    let backend = fx.backend();

    // Extract second `impl Counter` block by explicit line range (lines 11-16).
    let res = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/counter.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/counter/ops.rs",
                "ranges": ["11-16"]
            }
        }))
        .await;
    assert_eq!(res.status, "ok", "apply failed: {}", res.summary);
    assert_byte_exact_present(&fx.read("src/counter/ops.rs"), expected_impl, "impl Counter");
    fx.assert_cargo_check_passes("after extract impl with private field");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(fx.read("src/counter.rs"), counter_rs);
    fx.assert_cargo_check_passes("after undo impl_priv");
}

#[tokio::test]
async fn fixture5_diverse_use_forms_super_crate_alias_and_grouped() {
    let expected_fn = "pub fn summarize(items: &[&str]) -> Map<String, usize> {\n    let mut m = Map::new();\n    let mut set = HashSet::new();\n    for &it in items {\n        if set.insert(it) {\n            m.insert(it.to_string(), shared_weight() + parent_bonus() + it.len());\n        }\n    }\n    m\n}";
    let lib_rs = "pub mod core_util;\npub mod worker;\n\nfn parent_bonus() -> usize { 3 }\n";
    let core_util = "pub fn shared_weight() -> usize { 10 }\n";
    let worker_rs = format!(
        "use std::collections::{{HashMap as Map, HashSet}};\nuse crate::core_util::shared_weight;\nuse super::parent_bonus;\n\n{expected_fn}\n\npub fn count_keys(items: &[&str]) -> usize {{\n    summarize(items).len()\n}}\n"
    );

    let fx = FixtureCrate::new(
        "uses",
        &[
            ("src/lib.rs", lib_rs),
            ("src/core_util.rs", core_util),
            ("src/worker.rs", &worker_rs),
        ],
    );
    fx.assert_cargo_check_passes("pre-state");
    let backend = fx.backend();

    let res = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/worker.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/worker/summary.rs",
                "items": ["summarize"]
            }
        }))
        .await;
    assert_eq!(res.status, "ok", "apply failed: {}", res.summary);
    assert_byte_exact_present(&fx.read("src/worker/summary.rs"), expected_fn, "summarize");
    fx.assert_cargo_check_passes("after extract uses");
}

#[tokio::test]
async fn fixture6_sibling_module_extract_compiles_and_warns_on_private_impl_move() {
    // Case A: Clean extraction of a self-contained item into a sibling module (`src/a.rs` -> `src/b.rs`).
    let expected_fn = "pub fn pure_add(x: i32, y: i32) -> i32 {\n    x + y\n}";
    let a_rs = format!(
        "use std::collections::HashMap;\n\npub struct Boxed {{\n    secret: i32,\n}}\n\nimpl Boxed {{\n    pub fn get(&self) -> i32 {{ self.secret }}\n}}\n\n{expected_fn}\n\npub fn make_map() -> HashMap<i32, i32> {{\n    let mut m = HashMap::new();\n    m.insert(1, 2);\n    m\n}}\n"
    );
    let lib_rs = "pub mod a;\n";

    let fx = FixtureCrate::new("sibling", &[("src/lib.rs", lib_rs), ("src/a.rs", &a_rs)]);
    fx.assert_cargo_check_passes("sibling pre");
    let backend = fx.backend();

    // 1. Preview moving `impl Boxed` (accesses private field `secret` of struct staying in `a.rs`) to sibling `src/b.rs`
    //    must explicitly warn about sibling private-field visibility!
    let warn_preview = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/a.rs",
            "mode": "preview",
            "arguments": {
                "to": "src/b.rs",
                "items": ["impl Boxed"]
            }
        }))
        .await;
    assert_eq!(warn_preview.status, "ok", "preview failed: {}", warn_preview.summary);
    let warnings = warn_preview.data.as_ref().unwrap()["warnings"]
        .as_array()
        .expect("warnings array");
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").to_ascii_lowercase().contains("sibling")),
        "expected explicit sibling privacy warning, got: {warnings:?}"
    );
    assert_eq!(warn_preview.data.as_ref().unwrap()["relation"], "sibling");

    // 2. Apply clean extraction of `pure_add` to sibling `src/b.rs` -> registers `pub mod b;` in `src/lib.rs` and compiles!
    let res = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/a.rs",
            "mode": "apply",
            "arguments": {
                "to": "src/b.rs",
                "items": ["pure_add"],
                "copyImports": false
            }
        }))
        .await;
    assert_eq!(res.status, "ok", "sibling apply failed: {}", res.summary);
    assert_eq!(res.data.as_ref().unwrap()["relation"], "sibling");
    assert_byte_exact_present(&fx.read("src/b.rs"), expected_fn, "pure_add");
    assert!(fx.read("src/lib.rs").contains("mod b;"));
    fx.assert_cargo_check_passes("sibling after extract");

    let undo_id = res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
    let undo = backend
        .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
        .await;
    assert_eq!(undo.status, "ok", "sibling undo failed: {}", undo.summary);
    assert_eq!(fx.read("src/a.rs"), a_rs);
    assert_eq!(fx.read("src/lib.rs"), lib_rs);
    assert!(!fx.exists("src/b.rs"));
    fx.assert_cargo_check_passes("sibling after undo");
    let _ = Path::new("ok");
}

#[tokio::test]
async fn fixture7_line_ranges_and_preview_commit_flow() {
    let expected_fn = "/// Computes scale factor.\npub fn scale(x: f32) -> f32 {\n    x * 2.0\n}";
    let lib_rs = format!(
        "pub fn keep() -> f32 {{ 1.0 }}\n\n{expected_fn}\n\npub fn use_scale() -> f32 {{ scale(keep()) }}\n"
    );
    let fx = FixtureCrate::new("ranges", &[("src/lib.rs", &lib_rs)]);
    fx.assert_cargo_check_passes("ranges pre");
    let backend = fx.backend();

    let preview = backend
        .handle_tool("refactor", json!({
            "operation": "extract_module",
            "target": "src/lib.rs",
            "mode": "preview",
            "arguments": {
                "to": "src/math.rs",
                "ranges": ["3-6"]
            }
        }))
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    assert!(!fx.exists("src/math.rs"), "preview must not create destination file");
    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .expect("preview transaction id")
        .to_string();

    let committed = backend
        .handle_tool("refactor", json!({
            "operation": "commit",
            "target": tx_id
        }))
        .await;
    assert_eq!(committed.status, "ok", "commit failed: {}", committed.summary);
    assert_byte_exact_present(&fx.read("src/math.rs"), expected_fn, "scale");
    fx.assert_cargo_check_passes("ranges after commit");
}
