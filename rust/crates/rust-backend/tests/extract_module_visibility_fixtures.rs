//! Integration fixtures for `extract_module` visibility (`private`, `pub(super)`,
//! `pub(crate)`, `pub`, minimal default), struct-field visibility, grouped `use` pruning,
//! `#[cfg]`/`pub use` preservation, and `use super::*;` fallback reporting.

use std::path::{Path, PathBuf};
use std::process::Command;

use rust_backend::RustWorkspaceBackend;
use serde_json::json;

struct VisFixture {
    root: PathBuf,
    is_workspace: bool,
}

impl VisFixture {
    fn single(tag: &str, files: &[(&str, &str)]) -> Self {
        let root = std::env::temp_dir().join(format!(
            "semantic-extract-vis-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname = \"vis_{tag}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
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
            "semantic-extract-vis-ws-{tag}-{}",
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
        self.run_check(label, false);
    }

    fn assert_cargo_check_deny_warnings(&self, label: &str) {
        self.run_check(label, true);
    }

    fn run_check(&self, label: &str, deny_warnings: bool) {
        let mut cmd = Command::new("cargo");
        cmd.arg("check");
        if self.is_workspace {
            cmd.arg("--workspace");
        }
        cmd.arg("--all-targets")
            .env(
                "CARGO_TARGET_DIR",
                std::env::temp_dir().join("semantic-fixture-shared-target"),
            )
            .current_dir(&self.root);
        if deny_warnings {
            cmd.env("RUSTFLAGS", "-D warnings");
        }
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

    fn exists(&self, rel: &str) -> bool {
        self.root.join(rel).exists()
    }
}

impl Drop for VisFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn reported_symphonia_case_explicit_pub_super_and_unused_import_pruning() {
    let symphonia_toml = "[package]\nname = \"symphonia_stub\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    let symphonia_lib = "\
pub mod core {
    pub mod codecs {
        pub const CODEC_TYPE_MP3: u32 = 1;
    }
    pub mod probe {
        #[derive(Debug, Default)]
        pub struct Hint { pub ext: &'static str }
        impl Hint { pub fn new() -> Self { Self { ext: \"mp3\" } } }
    }
    pub mod formats {
        #[derive(Debug, Default)]
        pub struct FormatOptions { pub enable_gapless: bool }
    }
}
";
    let app_toml = "[package]\nname = \"audio_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nsymphonia_stub = { path = \"../symphonia_stub\" }\n";
    let app_lib = "pub mod audio;\n";
    let audio_mod = "\
use symphonia_stub::core::codecs::CODEC_TYPE_MP3;
use symphonia_stub::core::formats::FormatOptions;
use symphonia_stub::core::probe::Hint;

pub fn play_range() -> usize {
    let h = probe_symphonia();
    let opts = decode_symphonia_range();
    h.ext.len() + usize::from(opts.enable_gapless)
}

fn is_lossy_overlap_codec(codec: u32) -> bool {
    codec == CODEC_TYPE_MP3
}

fn probe_symphonia() -> Hint {
    let _ = is_lossy_overlap_codec(CODEC_TYPE_MP3);
    Hint::new()
}

fn decode_symphonia_range() -> FormatOptions {
    FormatOptions { enable_gapless: true }
}
";

    let fx = VisFixture::workspace(
        "symphonia_vis",
        &["crates/symphonia_stub", "crates/audio_app"],
        &[
            ("crates/symphonia_stub/Cargo.toml", symphonia_toml),
            ("crates/symphonia_stub/src/lib.rs", symphonia_lib),
            ("crates/audio_app/Cargo.toml", app_toml),
            ("crates/audio_app/src/lib.rs", app_lib),
            ("crates/audio_app/src/audio/mod.rs", audio_mod),
        ],
    );
    fx.assert_cargo_check_deny_warnings("symphonia pre");
    let backend = fx.backend();

    let preview = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "crates/audio_app/src/audio/mod.rs",
                "mode": "preview",
                "arguments": {
                    "to": "crates/audio_app/src/audio/symphonia.rs",
                    "items": ["is_lossy_overlap_codec", "probe_symphonia", "decode_symphonia_range"],
                    "visibility": "pub(super)"
                }
            }),
        )
        .await;
    assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
    assert!(
        !fx.exists("crates/audio_app/src/audio/symphonia.rs"),
        "preview must not create symphonia.rs"
    );
    assert_eq!(fx.read("crates/audio_app/src/audio/mod.rs"), audio_mod);
    let pdata = preview.data.as_ref().unwrap();
    let pdiffs = serde_json::to_string(&pdata["diffs"]).unwrap();
    assert!(
        pdiffs.contains("pub(super) fn is_lossy_overlap_codec")
            && pdiffs.contains("pub(super) fn probe_symphonia")
            && pdiffs.contains("pub(super) fn decode_symphonia_range")
            && pdiffs.contains("-use symphonia_stub::core::probe::Hint;"),
        "preview diff must show visibility and import changes:\n{pdiffs}"
    );

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "crates/audio_app/src/audio/mod.rs",
                "mode": "apply",
                "arguments": {
                    "to": "crates/audio_app/src/audio/symphonia.rs",
                    "items": ["is_lossy_overlap_codec", "probe_symphonia", "decode_symphonia_range"],
                    "visibility": "pub(super)"
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "apply failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();

    let mod_after = fx.read("crates/audio_app/src/audio/mod.rs");
    assert!(
        !mod_after.contains("symphonia_stub"),
        "unused symphonia_stub imports must be removed from mod.rs:\n{mod_after}"
    );
    assert!(
        mod_after.contains("mod symphonia;")
            && mod_after.contains("probe_symphonia")
            && mod_after.contains("decode_symphonia_range")
            && !mod_after.contains("is_lossy_overlap_codec"),
        "mod.rs must import only parent-referenced functions:\n{mod_after}"
    );

    let symphonia_after = fx.read("crates/audio_app/src/audio/symphonia.rs");
    assert!(
        symphonia_after.contains("pub(super) fn is_lossy_overlap_codec")
            && symphonia_after.contains("pub(super) fn probe_symphonia")
            && symphonia_after.contains("pub(super) fn decode_symphonia_range")
            && symphonia_after.contains("use symphonia_stub::core::codecs::CODEC_TYPE_MP3;")
            && symphonia_after.contains("use symphonia_stub::core::formats::FormatOptions;")
            && symphonia_after.contains("use symphonia_stub::core::probe::Hint;")
            && !symphonia_after.contains("use super::*;"),
        "symphonia.rs must have pub(super) on all 3 fns and precise imports:\n{symphonia_after}"
    );

    let promo = data["promotedVisibility"].as_array().unwrap();
    assert_eq!(promo.len(), 3, "expected 3 promoted fns: {promo:?}");
    let removed = data["removedImports"].as_array().unwrap();
    assert_eq!(removed.len(), 3, "expected 3 removed imports: {removed:?}");

    fx.assert_cargo_check_deny_warnings("symphonia after extract");
}

#[tokio::test]
async fn visibility_omitted_promotes_only_parent_referenced_items() {
    let audio_mod = "\
pub fn entry() -> i32 {
    probe_symphonia() + decode_symphonia_range()
}

fn is_lossy_overlap_codec(code: i32) -> bool {
    code == 1
}

fn probe_symphonia() -> i32 {
    if is_lossy_overlap_codec(1) { 10 } else { 20 }
}

fn decode_symphonia_range() -> i32 {
    32
}
";
    let fx = VisFixture::single(
        "min_vis",
        &[("src/lib.rs", "pub mod audio;\n"), ("src/audio/mod.rs", audio_mod)],
    );
    fx.assert_cargo_check_deny_warnings("min_vis pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "src/audio/mod.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/audio/symphonia.rs",
                    "items": ["is_lossy_overlap_codec", "probe_symphonia", "decode_symphonia_range"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "min_vis failed: {}", res.summary);
    let dst = fx.read("src/audio/symphonia.rs");
    assert!(
        dst.contains("fn is_lossy_overlap_codec(")
            && !dst.contains("pub(super) fn is_lossy_overlap_codec")
            && dst.contains("pub(super) fn probe_symphonia(")
            && dst.contains("pub(super) fn decode_symphonia_range("),
        "only parent-referenced fns may be promoted when visibility omitted:\n{dst}"
    );
    let promo = res.data.as_ref().unwrap()["promotedVisibility"]
        .as_array()
        .unwrap();
    assert_eq!(promo.len(), 2, "expected exactly 2 promoted fns: {promo:?}");
    fx.assert_cargo_check_deny_warnings("min_vis after extract");
}

#[tokio::test]
async fn grouped_use_pruned_partially_and_cfg_pub_use_untouched() {
    let a_rs = "pub struct X;\npub struct Y;\npub struct Extra;\npub struct ReExported;\n";
    let host_rs = "\
use crate::a::{X, Y};
pub use crate::a::ReExported;
#[cfg(target_os = \"freebsd\")]
use crate::a::Extra;

pub fn keep_x() -> X { X }
#[allow(dead_code)]
fn moved_y() -> Y { Y }
";
    let fx = VisFixture::single(
        "grp_use",
        &[
            ("src/lib.rs", "pub mod a;\npub mod host;\n"),
            ("src/a.rs", a_rs),
            ("src/host/mod.rs", host_rs),
        ],
    );
    fx.assert_cargo_check_deny_warnings("grp_use pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "src/host/mod.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/host/sub.rs",
                    "items": ["moved_y"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "grp_use failed: {}", res.summary);

    let host_after = fx.read("src/host/mod.rs");
    assert!(
        host_after.contains("use crate::a::X;")
            && !host_after.contains("use crate::a::{X, Y};")
            && host_after.contains("pub use crate::a::ReExported;")
            && host_after.contains("#[cfg(target_os = \"freebsd\")]\nuse crate::a::Extra;"),
        "grouped use must leave `use crate::a::X;` and keep pub/cfg imports untouched:\n{host_after}"
    );
    let sub_after = fx.read("src/host/sub.rs");
    assert!(
        sub_after.contains("use crate::a::Y;") && !sub_after.contains("X"),
        "sub.rs must import only Y:\n{sub_after}"
    );
    let removed = res.data.as_ref().unwrap()["removedImports"].as_array().unwrap();
    assert_eq!(removed, &vec![json!("crate::a::Y")]);
    fx.assert_cargo_check_deny_warnings("grp_use after extract");
}

#[tokio::test]
async fn struct_fields_promoted_only_when_accessed_outside_and_private_skipped_reported() {
    let mod_rs = "\
struct Frame {
    pts: u64,
    secret_buf: usize,
}

impl Frame {
    pub(super) fn new(pts: u64) -> Self {
        Self { pts, secret_buf: 8 }
    }
    pub(super) fn secret_len(&self) -> usize {
        self.secret_buf
    }
}

pub fn read_pts() -> u64 {
    let f = Frame::new(42);
    f.pts + f.secret_len() as u64
}
";
    let fx = VisFixture::single(
        "struct_fields",
        &[("src/lib.rs", "pub mod audio;\n"), ("src/audio/mod.rs", mod_rs)],
    );
    fx.assert_cargo_check_deny_warnings("struct_fields pre");
    let backend = fx.backend();

    let priv_prev = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "src/audio/mod.rs",
                "mode": "preview",
                "arguments": {
                    "to": "src/audio/frame.rs",
                    "items": ["Frame", "impl Frame"],
                    "visibility": "private"
                }
            }),
        )
        .await;
    assert_eq!(priv_prev.status, "ok");
    let skipped = priv_prev.data.as_ref().unwrap()["skippedStructFields"]
        .as_array()
        .expect("skippedStructFields must report skipped accessed fields");
    assert!(
        skipped.iter().any(|s| s == "Frame::pts"),
        "expected Frame::pts in skippedStructFields: {skipped:?}"
    );

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "src/audio/mod.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/audio/frame.rs",
                    "items": ["Frame", "impl Frame"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "struct_fields apply failed: {}", res.summary);
    let frame_after = fx.read("src/audio/frame.rs");
    assert!(
        frame_after.contains("pub(super) struct Frame")
            && frame_after.contains("pub(super) pts: u64,")
            && !frame_after.contains("pub(super) secret_buf"),
        "only accessed field `pts` should be promoted:\n{frame_after}"
    );
    fx.assert_cargo_check_deny_warnings("struct_fields after apply");
}

#[tokio::test]
async fn include_fallback_keeps_use_super_star_and_reports_reason() {
    let mod_rs = "\
include!(\"inc.rs\");

pub fn call_moved() -> i32 {
    moved_fn()
}

fn moved_fn() -> i32 {
    included_val()
}
";
    let inc_rs = "pub(super) fn included_val() -> i32 { 7 }\n";
    let fx = VisFixture::single(
        "inc_fallback",
        &[
            ("src/lib.rs", "pub mod m;\n"),
            ("src/m/mod.rs", mod_rs),
            ("src/m/inc.rs", inc_rs),
        ],
    );
    fx.assert_cargo_check_passes("inc_fallback pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "extract_module",
                "target": "src/m/mod.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/m/sub.rs",
                    "items": ["moved_fn"]
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "inc_fallback failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();
    assert_eq!(data["importFallback"], "use super::*;");
    assert!(fx.read("src/m/sub.rs").contains("use super::*;"));
    fx.assert_cargo_check_passes("inc_fallback after apply");
}

#[tokio::test]
async fn delegated_move_items_child_visibility_and_grouped_self_use_pruning() {
    let a_rs = "pub struct X;\npub struct Y;\npub fn base() -> i32 { 1 }\n";
    let mod_rs = "\
use crate::a::{self, X, Y};

pub fn keep() -> i32 {
    let _ = X;
    a::base() + moved_fn()
}

fn moved_fn() -> i32 {
    let _ = Y;
    priv_helper()
}

fn priv_helper() -> i32 {
    2
}
";
    let fx = VisFixture::single(
        "delegated_self",
        &[
            ("src/lib.rs", "pub mod a;\npub mod host;\n"),
            ("src/a.rs", a_rs),
            ("src/host/mod.rs", mod_rs),
        ],
    );
    fx.assert_cargo_check_deny_warnings("delegated_self pre");
    let backend = fx.backend();

    let res = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_items",
                "target": "src/host/mod.rs",
                "mode": "apply",
                "arguments": {
                    "to": "src/host/sub.rs",
                    "items": ["moved_fn", "priv_helper"],
                    "visibility": "pub(super)"
                }
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "delegated_self failed: {}", res.summary);

    let host_after = fx.read("src/host/mod.rs");
    assert!(
        host_after.contains("use crate::a::{self, X};")
            && !host_after.contains("Y")
            && host_after.contains("use sub::moved_fn;")
            && !host_after.contains("priv_helper"),
        "host/mod.rs must keep `a::{{self, X}}`, prune Y, and import only moved_fn:\n{host_after}"
    );
    let sub_after = fx.read("src/host/sub.rs");
    assert!(
        sub_after.contains("pub(super) fn moved_fn()")
            && sub_after.contains("pub(super) fn priv_helper()")
            && sub_after.contains("use crate::a::Y;"),
        "sub.rs must apply pub(super) to both moved fns and import Y:\n{sub_after}"
    );
    fx.assert_cargo_check_deny_warnings("delegated_self after apply");
}
