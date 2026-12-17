//! Tests for syntax-index Rust auto-import fallback while `rust-analyzer` is warming, unavailable, or busy.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};

use super::lsp_budget::scope_test_edit_lsp_budget_ms;
use crate::backend::{LspSlot, RustWorkspaceBackend};
use crate::lsp::RustLspClient;
use crate::protocol::{read_frame, write_frame};
use crate::uri::{normalize_path, path_to_uri};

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

enum MockLspBehavior {
    StallAfterWarm,
    CloseOnDiagnostic,
    PartialImportThenStall {
        file_uri: String,
        import_line: String,
        action_title: String,
    },
}

async fn attach_mock_warm_lsp(
    root: &Path,
    backend: &RustWorkspaceBackend,
    behavior: MockLspBehavior,
) -> tokio::task::JoinHandle<()> {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (client_r, client_w) = tokio::io::split(client_io);
    let (server_r, mut server_w): (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>) =
        tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_r);
        let mut diag_calls = 0usize;
        let mut action_calls = 0usize;
        while let Ok(Some(msg)) = read_frame(&mut reader).await {
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let id = msg.get("id").cloned();
            match method {
                "initialize" => {
                    if let Some(id) = id {
                        let _ = write_frame(
                            &mut server_w,
                            &json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } }),
                        )
                        .await;
                    }
                }
                "initialized" => {
                    let _ = write_frame(
                        &mut server_w,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "$/progress",
                            "params": { "token": "rustAnalyzer/cachePriming", "value": { "kind": "begin", "title": "Indexing" } }
                        }),
                    )
                    .await;
                    let _ = write_frame(
                        &mut server_w,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "$/progress",
                            "params": { "token": "rustAnalyzer/cachePriming", "value": { "kind": "end" } }
                        }),
                    )
                    .await;
                }
                "textDocument/diagnostic" => {
                    diag_calls += 1;
                    match &behavior {
                        MockLspBehavior::StallAfterWarm => {}
                        MockLspBehavior::CloseOnDiagnostic => break,
                        MockLspBehavior::PartialImportThenStall { .. } => {
                            if diag_calls == 1 {
                                if let Some(id) = id {
                                    let _ = write_frame(
                                        &mut server_w,
                                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "kind": "full", "items": [] } }),
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
                "textDocument/codeAction" => {
                    action_calls += 1;
                    if let MockLspBehavior::PartialImportThenStall {
                        file_uri,
                        import_line,
                        action_title,
                    } = &behavior
                    {
                        if action_calls == 1 {
                            if let Some(id) = id {
                                let _ = write_frame(
                                    &mut server_w,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": id,
                                        "result": [{
                                            "title": action_title,
                                            "edit": {
                                                "changes": {
                                                    file_uri: [{
                                                        "range": { "start": { "line": 2, "character": 0 }, "end": { "line": 2, "character": 0 } },
                                                        "newText": format!("{import_line}\n")
                                                    }]
                                                }
                                            }
                                        }]
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                }
                "shutdown" => {
                    if let Some(id) = id {
                        let _ = write_frame(
                            &mut server_w,
                            &json!({ "jsonrpc": "2.0", "id": id, "result": null }),
                        )
                        .await;
                    }
                    break;
                }
                _ => {}
            }
        }
    });

    let client = RustLspClient::start_with_streams(root.to_path_buf(), client_r, client_w, false)
        .await
        .expect("start mock LSP");
    assert!(
        client.wait_for_warm(Duration::from_secs(2)).await,
        "mock LSP must become warm"
    );
    *backend.inner.lsp.write().expect("lsp write lock") = LspSlot::Running(client);
    server_task
}

fn mock_warm_ra_binary() -> String {
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| {
        let base_dir = std::env::temp_dir();
        let exe = base_dir.join(format!(
            "semantic-test-syntax-ai-mock-ra-v1{}",
            std::env::consts::EXE_SUFFIX
        ));
        if exe.is_file() {
            return exe.to_string_lossy().into_owned();
        }
        let pid = std::process::id();
        let src = base_dir.join(format!("semantic-test-syntax-ai-mock-ra-{pid}.rs"));
        let tmp_exe = base_dir.join(format!(
            "semantic-test-syntax-ai-mock-ra-{pid}{}",
            std::env::consts::EXE_SUFFIX
        ));
        let mock_src = r###"use std::io::{self, BufRead, BufReader, Read, Write};
fn write_msg(out: &mut impl Write, body: &str) {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let _ = out.write_all(header.as_bytes());
    let _ = out.write_all(body.as_bytes());
    let _ = out.flush();
}
fn extract_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let start = json.find(&pat)? + pat.len();
    let end = json[start..].find('"')?;
    Some(&json[start..start + end])
}
fn extract_id(json: &str) -> Option<&str> {
    let head = json.split("\"params\":").next().unwrap_or(json);
    let start = head.find("\"id\":")? + 5;
    let rest = head[start..].trim_start();
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim())
}
fn main() {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    loop {
        let mut content_len: Option<usize> = None;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let t = line.trim();
            if t.is_empty() { break; }
            if let Some((k, v)) = t.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().ok();
                }
            }
        }
        let Some(len) = content_len else { continue; };
        let mut buf = vec![0u8; len];
        if reader.read_exact(&mut buf).is_err() { return; }
        let msg = String::from_utf8_lossy(&buf);
        let method = extract_str(&msg, "method").unwrap_or("");
        let id = extract_id(&msg);
        match method {
            "initialize" => if let Some(id) = id {
                write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"capabilities":{{}}}}}}"#));
            },
            "initialized" => {
                write_msg(&mut out, r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"rustAnalyzer/cachePriming","value":{"kind":"begin","title":"Indexing"}}}"#);
                write_msg(&mut out, r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"rustAnalyzer/cachePriming","value":{"kind":"end"}}}"#);
            }
            "shutdown" => if let Some(id) = id {
                write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":null}}"#));
            },
            "exit" => return,
            _ => {}
        }
    }
}
"###;
        fs::write(&src, mock_src).expect("write mock_ra");
        let status = std::process::Command::new("rustc")
            .args([
                "--edition",
                "2021",
                src.to_str().unwrap(),
                "-o",
                tmp_exe.to_str().unwrap(),
            ])
            .status()
            .expect("compile mock_ra with rustc");
        let _ = fs::remove_file(&src);
        assert!(status.success(), "rustc failed building mock_ra: {status}");
        if !exe.is_file() {
            let _ = fs::rename(&tmp_exe, &exe);
        } else {
            let _ = fs::remove_file(&tmp_exe);
        }
        if exe.is_file() { exe } else { tmp_exe }
            .to_string_lossy()
            .into_owned()
    })
    .clone()
}

#[tokio::test]
async fn syntax_auto_import_busy_fallback_adds_crate_import_without_busy_skip_note() {
    let dir = make_temp_crate("busy-skip");
    let root = dir.path();
    fs::write(
        root.join("src/models.rs"),
        "pub struct Widget {\n    pub id: u32,\n}\nimpl Widget {\n    pub fn new(id: u32) -> Self { Self { id } }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/extra.rs"),
        "pub struct Gadget {\n    pub id: u32,\n}\nimpl Gadget {\n    pub fn new(id: u32) -> Self { Self { id } }\n}\n",
    )
    .unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(
        &lib_rs,
        "pub mod extra;\npub mod models;\n\npub fn make_thing() -> u32 {\n    1\n}\n\npub fn make_second() -> u32 {\n    2\n}\n",
    )
    .unwrap();

    let backend =
        RustWorkspaceBackend::new_with_test_lsp_binary(root.join("Cargo.toml"), mock_warm_ra_binary());
    backend.start_warmup();
    assert!(
        backend.wait_until_warm(Duration::from_secs(10)).await,
        "mock RA must become warm"
    );

    let res_fast = scope_test_edit_lsp_budget_ms(
        Some(0),
        backend.handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn make_thing() -> u32 {\n    1\n}",
                    "newText": "pub fn make_thing() -> Widget {\n    Widget::new(7)\n}"
                }
            }),
        ),
    )
    .await;
    assert_eq!(res_fast.status, "ok", "busy fast edit failed: {}", res_fast.summary);
    assert!(
        res_fast
            .summary
            .contains("auto-import (syntax index, RA busy): added use crate::models::Widget."),
        "expected RA busy label, got: {}",
        res_fast.summary
    );
    assert!(
        !res_fast.summary.contains("auto-import skipped (LSP busy)")
            && !res_fast.summary.contains("RA warming"),
        "unexpected skipped/warming wording: {}",
        res_fast.summary
    );
    let data_fast = res_fast.data.as_ref().expect("data");
    assert_eq!(data_fast["addedImports"], json!(["use crate::models::Widget"]));
    assert!(
        data_fast.get("checksSkipped").is_none(),
        "must not emit checksSkipped when syntax fallback resolved everything: {data_fast}"
    );

    let res_cargo = scope_test_edit_lsp_budget_ms(
        Some(0),
        backend.handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "verify": "cargo",
                    "oldText": "pub fn make_second() -> u32 {\n    2\n}",
                    "newText": "pub fn make_second() -> Gadget {\n    Gadget::new(8)\n}"
                }
            }),
        ),
    )
    .await;
    assert_eq!(res_cargo.status, "ok", "busy cargo edit failed: {}", res_cargo.summary);
    assert!(
        res_cargo
            .summary
            .contains("auto-import (syntax index, RA busy): added use crate::extra::Gadget."),
        "expected RA busy label on cargo verify edit, got: {}",
        res_cargo.summary
    );
    let data_cargo = res_cargo.data.as_ref().expect("data");
    assert_eq!(data_cargo["errors"], 0, "cargo verify must pass: {data_cargo}");
    let skipped = data_cargo["checksSkipped"].as_array().expect("LSP diag skipped");
    assert!(
        skipped.iter().any(|v| v.as_str() == Some("LSP diagnostics skipped (LSP busy)")),
        "LSP diagnostics skipped (LSP busy) must remain unchanged: {skipped:?}"
    );
    assert!(
        !skipped.iter().any(|v| v.as_str() == Some("auto-import skipped (LSP busy)")),
        "must not push auto-import skipped (LSP busy): {skipped:?}"
    );
    let final_lib = fs::read_to_string(&lib_rs).unwrap();
    assert_eq!(final_lib.matches("use crate::models::Widget;").count(), 1);
    assert_eq!(final_lib.matches("use crate::extra::Gadget;").count(), 1);
    backend.shutdown().await;
}

#[tokio::test]
async fn syntax_auto_import_busy_partial_combines_ra_and_syntax_without_duplicates() {
    let dir = make_temp_crate("busy-partial");
    let root = dir.path();
    fs::write(root.join("src/a.rs"), "pub struct Alpha { pub n: i32 }\n").unwrap();
    fs::write(root.join("src/b.rs"), "pub struct Beta { pub n: i32 }\n").unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(&lib_rs, "pub mod a;\npub mod b;\n\npub fn sum() -> i32 {\n    0\n}\n").unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));
    let file_uri = path_to_uri(&normalize_path(&lib_rs));
    let server_task = attach_mock_warm_lsp(
        root,
        &backend,
        MockLspBehavior::PartialImportThenStall {
            file_uri,
            import_line: "use crate::a::Alpha;".to_string(),
            action_title: "Import crate::a::Alpha".to_string(),
        },
    )
    .await;

    let res = scope_test_edit_lsp_budget_ms(
        Some(400),
        backend.handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "verify": "cargo",
                    "oldText": "pub fn sum() -> i32 {\n    0\n}",
                    "newText": "pub fn sum() -> i32 {\n    let x = Alpha { n: 2 };\n    let y = Beta { n: 3 };\n    x.n + y.n\n}"
                }
            }),
        ),
    )
    .await;
    assert_eq!(res.status, "ok", "partial busy edit failed: {}", res.summary);
    assert!(
        res.summary
            .contains("Auto-imported: Import crate::a::Alpha (syntax index, RA busy: added use crate::b::Beta)."),
        "expected combined RA + syntax RA busy note, got: {}",
        res.summary
    );
    assert!(
        !res.summary.contains("auto-import partial (LSP busy)")
            && !res.summary.contains("auto-import skipped (LSP busy)")
            && !res.summary.contains("RA warming"),
        "unexpected skipped/warming wording: {}",
        res.summary
    );

    let data = res.data.as_ref().expect("data");
    assert_eq!(
        data["addedImports"],
        json!(["Import crate::a::Alpha", "use crate::b::Beta"])
    );
    assert_eq!(data["errors"], 0, "cargo verify must pass: {data}");

    let updated = fs::read_to_string(&lib_rs).unwrap();
    assert_eq!(
        updated.matches("use crate::a::Alpha;").count(),
        1,
        "RA import must appear exactly once:\n{updated}"
    );
    assert_eq!(
        updated.matches("use crate::b::Beta;").count(),
        1,
        "syntax import must appear exactly once:\n{updated}"
    );

    server_task.abort();
}

#[tokio::test]
async fn syntax_auto_import_busy_keeps_unresolved_external_note() {
    let dir = make_temp_crate("busy-external");
    let root = dir.path();
    fs::write(root.join("src/models.rs"), "pub struct Widget { pub id: u32 }\n").unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(&lib_rs, "pub mod models;\n\npub fn demo() -> i32 {\n    1\n}\n").unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));
    let server_task = attach_mock_warm_lsp(root, &backend, MockLspBehavior::StallAfterWarm).await;

    let res = scope_test_edit_lsp_budget_ms(
        Some(0),
        backend.handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn demo() -> i32 {\n    1\n}",
                    "newText": "pub fn demo(_w: Widget) -> HashMap<String, u32> {\n    todo!()\n}"
                }
            }),
        ),
    )
    .await;
    assert_eq!(res.status, "ok", "busy external edit failed: {}", res.summary);
    assert!(
        res.summary
            .contains("auto-import (syntax index, RA busy): added use crate::models::Widget."),
        "expected RA busy import note, got: {}",
        res.summary
    );
    let skipped = res
        .data
        .as_ref()
        .and_then(|d| d.get("checksSkipped"))
        .and_then(Value::as_array)
        .expect("expected checksSkipped for unresolved external HashMap");
    assert!(
        skipped.iter().any(|v| {
            v.as_str()
                == Some("auto-import (syntax index, RA busy): external symbol(s) not indexed (HashMap)")
        }),
        "expected RA busy unresolved external note, got: {skipped:?}"
    );
    assert!(
        !skipped
            .iter()
            .any(|v| v.as_str() == Some("auto-import skipped (LSP busy)")),
        "must not push misleading auto-import skipped (LSP busy): {skipped:?}"
    );

    server_task.abort();
}

#[tokio::test]
async fn syntax_auto_import_unavailable_and_warming_keep_ra_warming_label_regression() {
    // 1. Warm RA closes on diagnostic pull -> `auto-import skipped (LSP unavailable)` -> keeps `RA warming` label.
    let dir = make_temp_crate("unavail-reg");
    let root = dir.path();
    fs::write(root.join("src/models.rs"), "pub struct Widget;\n").unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(&lib_rs, "pub mod models;\n\npub fn make() -> i32 {\n    1\n}\n").unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));
    let server_task =
        attach_mock_warm_lsp(root, &backend, MockLspBehavior::CloseOnDiagnostic).await;

    let res = scope_test_edit_lsp_budget_ms(
        Some(1_000),
        backend.handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn make() -> i32 {\n    1\n}",
                    "newText": "pub fn make() -> Widget {\n    Widget\n}"
                }
            }),
        ),
    )
    .await;
    assert_eq!(res.status, "ok", "unavailable edit failed: {}", res.summary);
    assert!(
        res.summary
            .contains("auto-import (syntax index, RA warming): added use crate::models::Widget."),
        "unavailable outcome must keep RA warming label, got: {}",
        res.summary
    );
    assert!(
        !res.summary.contains("RA busy")
            && !res.summary.contains("auto-import skipped (LSP unavailable)"),
        "unexpected busy/skipped note: {}",
        res.summary
    );
    assert!(
        res.data.as_ref().and_then(|d| d.get("checksSkipped")).is_none(),
        "must not emit checksSkipped when fallback resolved everything: {:?}",
        res.data
    );
    server_task.abort();

    // 2. Unstarted RA (`new_without_ra_for_test`) keeps `RA warming` label.
    let dir2 = make_temp_crate("warming-reg");
    let root2 = dir2.path();
    fs::write(root2.join("src/models.rs"), "pub struct Widget;\n").unwrap();
    fs::write(
        root2.join("src/lib.rs"),
        "pub mod models;\n\npub fn make() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    let backend2 = RustWorkspaceBackend::new_without_ra_for_test(root2.join("Cargo.toml"));
    let res2 = backend2
        .handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "verify": false,
                    "oldText": "pub fn make() -> i32 {\n    1\n}",
                    "newText": "pub fn make() -> Widget {\n    Widget\n}"
                }
            }),
        )
        .await;
    assert_eq!(res2.status, "ok", "warming edit failed: {}", res2.summary);
    assert!(
        res2.summary
            .contains("auto-import (syntax index, RA warming): added use crate::models::Widget."),
        "warming outcome must keep RA warming label, got: {}",
        res2.summary
    );
    assert!(!res2.summary.contains("RA busy"), "{}", res2.summary);
}
