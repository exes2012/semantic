use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::BufReader;

use rust_backend::lsp::{LspError, RustLspClient};
use rust_backend::protocol::{
    apply_lsp_edits, read_frame, write_frame, LspTextEdit,
};
use rust_backend::syntax::{is_reexport_line, parse_declarations};
use rust_backend::uri::{
    canonicalize_windows_uri_drive, path_to_uri, strip_verbatim_prefix, uri_to_path,
};
use rust_backend::RustWorkspaceBackend;

// =============================================================================
// 1. Windows URI casing & verbatim path stripping
// =============================================================================
#[test]
fn windows_uri_lowercases_drive_letter_and_strips_verbatim_prefix() {
    assert_eq!(
        canonicalize_windows_uri_drive("file:///C:/foo/bar.rs"),
        "file:///c:/foo/bar.rs"
    );
    assert_eq!(
        canonicalize_windows_uri_drive("file:///D%3A/My%20Repo/src/lib.rs"),
        "file:///d:/My%20Repo/src/lib.rs"
    );
    assert_eq!(
        canonicalize_windows_uri_drive("file:///c:/already/lower.rs"),
        "file:///c:/already/lower.rs"
    );
    assert_eq!(
        canonicalize_windows_uri_drive("file:///usr/local/lib.rs"),
        "file:///usr/local/lib.rs"
    );
    // Multi-byte UTF-8 non-file strings must never panic on byte-index slicing.
    assert_eq!(
        canonicalize_windows_uri_drive("привет_мир_123456"),
        "привет_мир_123456"
    );
    assert_eq!(canonicalize_windows_uri_drive("🦀🦀🦀🦀🦀"), "🦀🦀🦀🦀🦀");

    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\C:\Users\dev\crate\src\lib.rs")),
        PathBuf::from(r"C:\Users\dev\crate\src\lib.rs")
    );
    assert_eq!(
        strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\lib.rs")),
        PathBuf::from(r"\\server\share\lib.rs")
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("space dir").join("test.rs");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "pub fn ok() {}\n").unwrap();

    let uri = path_to_uri(&file);
    assert!(uri.starts_with("file:///"), "unexpected uri: {uri}");
    #[cfg(windows)]
    {
        let drive_byte = uri.as_bytes()[8];
        assert!(
            drive_byte.is_ascii_lowercase(),
            "Windows drive letter MUST be lowercase in URI, got: {uri}"
        );
        assert_eq!(uri.as_bytes()[9], b':', "URI should use literal ':', got: {uri}");
    }
    let roundtrip = uri_to_path(&uri).expect("uri_to_path");
    assert!(
        roundtrip.exists(),
        "roundtripped path should exist: {}",
        roundtrip.display()
    );
}

// =============================================================================
// 2. JSON-RPC Content-Length framing (multi-byte UTF-8, extra headers, EOF)
// =============================================================================
#[tokio::test]
async fn json_rpc_framing_roundtrip_with_utf8_and_extra_headers() {
    let (mut client_side, server_side) = tokio::io::duplex(4096);
    let msg1 = json!({ "jsonrpc": "2.0", "id": 1, "method": "test", "params": { "text": "Привет 🦀 rust" } });
    let msg2 = json!({ "jsonrpc": "2.0", "method": "notify", "params": { "n": 42 } });

    let writer_task = tokio::spawn(async move {
        write_frame(&mut client_side, &msg1).await.unwrap();
        // Also send a raw frame with an extra Content-Type header before Content-Length.
        let body = serde_json::to_vec(&msg2).unwrap();
        let raw = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        tokio::io::AsyncWriteExt::write_all(&mut client_side, raw.as_bytes())
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut client_side, &body)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::flush(&mut client_side)
            .await
            .unwrap();
        drop(client_side);
    });

    let mut reader = BufReader::new(server_side);
    let got1 = read_frame(&mut reader).await.unwrap().expect("frame 1");
    assert_eq!(got1["params"]["text"], "Привет 🦀 rust");

    let got2 = read_frame(&mut reader).await.unwrap().expect("frame 2");
    assert_eq!(got2["params"]["n"], 42);

    let eof = read_frame(&mut reader).await.unwrap();
    assert!(eof.is_none(), "expected clean EOF");
    writer_task.await.unwrap();
}

// =============================================================================
// 3. LSP -32801 (ContentModified) auto-retry + server request handling
// =============================================================================
#[tokio::test]
async fn lsp_content_modified_32801_auto_retries_and_replies_to_server_requests() {
    let (c2s_write, c2s_read) = tokio::io::duplex(16 * 1024);
    let (s2c_write, s2c_read) = tokio::io::duplex(16 * 1024);

    let symbol_attempts = Arc::new(AtomicUsize::new(0));
    let hover_attempts = Arc::new(AtomicUsize::new(0));
    let saw_config_reply = Arc::new(AtomicUsize::new(0));
    let saw_progress_create_reply = Arc::new(AtomicUsize::new(0));

    let sym_cnt = Arc::clone(&symbol_attempts);
    let hov_cnt = Arc::clone(&hover_attempts);
    let cfg_cnt = Arc::clone(&saw_config_reply);
    let prog_cnt = Arc::clone(&saw_progress_create_reply);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(c2s_read);
        let mut writer = s2c_write;

        while let Ok(Some(msg)) = read_frame(&mut reader).await {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").cloned();

            match method {
                Some("initialize") => {
                    // Verify initializationOptions and codeActionLiteralSupport capabilities.
                    let opts = &msg["params"]["initializationOptions"];
                    assert_eq!(opts["workspace"]["symbol"]["search"]["kind"], "all_symbols");
                    assert_eq!(opts["diagnostics"]["experimental"]["enable"], true);
                    assert_eq!(opts["checkOnSave"], false);
                    assert_eq!(opts["cargo"]["targetDir"], true);
                    let ca_cap = &msg["params"]["capabilities"]["textDocument"]["codeAction"];
                    assert_eq!(ca_cap["dataSupport"], true);
                    assert!(
                        ca_cap["codeActionLiteralSupport"]["codeActionKind"]["valueSet"]
                            .as_array()
                            .is_some_and(|a| a.iter().any(|v| v == "quickfix")),
                        "initialize must declare codeActionLiteralSupport with quickfix"
                    );

                    write_frame(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } }),
                    )
                    .await
                    .unwrap();
                }
                Some("initialized") => {
                    // Server initiates workspace/configuration and window/workDoneProgress/create.
                    write_frame(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 9001,
                            "method": "workspace/configuration",
                            "params": { "items": [{ "section": "rust-analyzer" }] }
                        }),
                    )
                    .await
                    .unwrap();
                    write_frame(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": 9002,
                            "method": "window/workDoneProgress/create",
                            "params": { "token": "rustAnalyzer/cachePriming" }
                        }),
                    )
                    .await
                    .unwrap();
                }
                Some("workspace/symbol") => {
                    let n = sym_cnt.fetch_add(1, Ordering::SeqCst) + 1;
                    if n <= 2 {
                        write_frame(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32801, "message": "content modified" }
                            }),
                        )
                        .await
                        .unwrap();
                    } else {
                        write_frame(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": [{ "name": "RecoveredSymbol" }]
                            }),
                        )
                        .await
                        .unwrap();
                    }
                }
                Some("textDocument/hover") => {
                    hov_cnt.fetch_add(1, Ordering::SeqCst);
                    write_frame(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32801, "message": "always modified" }
                        }),
                    )
                    .await
                    .unwrap();
                }
                Some("shutdown") => {
                    write_frame(&mut writer, &json!({ "jsonrpc": "2.0", "id": id, "result": null }))
                        .await
                        .unwrap();
                    break;
                }
                None => {
                    // Client response to server-initiated request!
                    if msg.get("id").and_then(Value::as_u64) == Some(9001) {
                        let arr = msg["result"].as_array().expect("config array");
                        assert_eq!(arr.len(), 1);
                        assert_eq!(arr[0]["workspace"]["symbol"]["search"]["kind"], "all_symbols");
                        assert_eq!(arr[0]["diagnostics"]["experimental"]["enable"], true);
                        assert_eq!(arr[0]["checkOnSave"], false);
                        cfg_cnt.fetch_add(1, Ordering::SeqCst);
                    } else if msg.get("id").and_then(Value::as_u64) == Some(9002) {
                        assert!(msg["result"].is_null());
                        prog_cnt.fetch_add(1, Ordering::SeqCst);
                    }
                }
                _ => {}
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let client = RustLspClient::start_with_streams(
        tmp.path().to_path_buf(),
        s2c_read,
        c2s_write,
        false,
    )
    .await
    .expect("mock client start");

    // Trigger workspace/symbol -> should fail twice with -32801 and succeed on 3rd try!
    let res = client
        .send_request("workspace/symbol", Some(json!({ "query": "Rec" })))
        .await
        .expect("should recover from two -32801 errors");
    assert_eq!(res[0]["name"], "RecoveredSymbol");
    assert_eq!(symbol_attempts.load(Ordering::SeqCst), 3);

    // Trigger textDocument/hover -> 1 initial + 3 retries = 4 total attempts, then returns Rpc(-32801).
    let err = client
        .send_request("textDocument/hover", Some(json!({})))
        .await
        .expect_err("should fail after 3 retries");
    match err {
        LspError::Rpc { code, .. } => assert_eq!(code, -32801),
        other => panic!("expected Rpc(-32801), got: {other}"),
    }
    assert_eq!(hover_attempts.load(Ordering::SeqCst), 4);
    assert_eq!(saw_config_reply.load(Ordering::SeqCst), 1);
    assert_eq!(saw_progress_create_reply.load(Ordering::SeqCst), 1);

    client.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
}

// =============================================================================
// 4. $/progress cachePriming warm-up gating
// =============================================================================
#[tokio::test]
async fn lsp_warmup_gates_strictly_on_cache_priming_end() {
    let (c2s_write, c2s_read) = tokio::io::duplex(16 * 1024);
    let (s2c_write, s2c_read) = tokio::io::duplex(16 * 1024);
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel::<()>();
    let mut gate_rx = Some(gate_rx);

    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(c2s_read);
        let mut writer = s2c_write;

        while let Ok(Some(msg)) = read_frame(&mut reader).await {
            let method = msg.get("method").and_then(Value::as_str);
            let id = msg.get("id").cloned();
            if method == Some("initialize") {
                write_frame(
                    &mut writer,
                    &json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } }),
                )
                .await
                .unwrap();
            } else if method == Some("initialized") {
                // Begin cachePriming + another progress token that ends early.
                write_frame(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "token": "rustAnalyzer/cachePriming", "value": { "kind": "begin", "title": "Indexing" } }
                    }),
                )
                .await
                .unwrap();
                write_frame(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "token": "rustAnalyzer/Fetching", "value": { "kind": "begin", "title": "Fetching" } }
                    }),
                )
                .await
                .unwrap();
                write_frame(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "token": "rustAnalyzer/Fetching", "value": { "kind": "end" } }
                    }),
                )
                .await
                .unwrap();

                // Wait for test signal before ending cachePriming.
                if let Some(rx) = gate_rx.take() {
                    let _ = rx.await;
                }
                write_frame(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "token": "rustAnalyzer/cachePriming", "value": { "kind": "end" } }
                    }),
                )
                .await
                .unwrap();
            } else if method == Some("shutdown") {
                write_frame(&mut writer, &json!({ "jsonrpc": "2.0", "id": id, "result": null }))
                    .await
                    .unwrap();
                break;
            }
        }
    });

    let tmp = tempfile::tempdir().unwrap();
    let client = RustLspClient::start_with_streams(
        tmp.path().to_path_buf(),
        s2c_read,
        c2s_write,
        false,
    )
    .await
    .unwrap();

    // Give reader loop a moment to process `begin` + `Fetching end`.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !client.is_warm(),
        "must NOT be warm while rustAnalyzer/cachePriming is still in progress"
    );

    // Now end cachePriming.
    let _ = gate_tx.send(());
    assert!(
        client.wait_for_warm(Duration::from_secs(2)).await,
        "must flip warm immediately when cachePriming ends"
    );
    assert!(client.is_warm());
    assert_eq!(client.status_detail(), "warm");

    client.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
}

// =============================================================================
// 5. Missing file hint (`foo.rs` -> `foo/mod.rs` and `foo/*.rs`)
// =============================================================================
#[tokio::test]
async fn missing_file_read_returns_actionable_module_directory_hint() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"hint_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src/parser")).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub mod parser;\n").unwrap();
    std::fs::write(
        dir.path().join("src/parser/mod.rs"),
        "pub mod lexer;\npub mod ast;\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("src/parser/lexer.rs"), "pub fn lex() {}\n").unwrap();
    std::fs::write(dir.path().join("src/parser/ast.rs"), "pub struct Node;\n").unwrap();

    let backend = RustWorkspaceBackend::new(dir.path().join("Cargo.toml"));
    let res = backend
        .handle_tool("read", json!({ "target": "src/parser.rs" }))
        .await;

    assert_eq!(res.status, "error");
    assert!(
        res.summary.contains("src/parser/mod.rs"),
        "summary should mention mod.rs: {}",
        res.summary
    );
    let data = res.data.expect("hint data");
    assert_eq!(data["modFile"], "src/parser/mod.rs");
    let subs: Vec<&str> = data["submodules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(subs.contains(&"src/parser/mod.rs"), "subs={subs:?}");
    assert!(subs.contains(&"src/parser/lexer.rs"), "subs={subs:?}");
    assert!(subs.contains(&"src/parser/ast.rs"), "subs={subs:?}");
    assert!(res.next.is_some(), "should suggest next read commands");
}

// =============================================================================
// 6. Struct fields & enum variants: NO 40-field / 50-variant silent cap + paging
// =============================================================================
#[tokio::test]
async fn struct_60_fields_and_enum_60_variants_no_silent_cap_with_paging() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"big_types\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();

    let mut code = String::from("pub struct BigStruct {\n");
    for i in 0..60 {
        code.push_str(&format!("    pub field_{i:02}: i32,\n"));
    }
    code.push_str("}\n\npub enum BigEnum {\n");
    for i in 0..60 {
        code.push_str(&format!("    Var{i:02}(u32),\n"));
    }
    code.push_str("}\n");
    std::fs::write(dir.path().join("src/lib.rs"), &code).unwrap();

    // Verify syntax parser directly has zero cap.
    let decls = parse_declarations(&code);
    assert_eq!(decls[0].members.as_ref().unwrap().len(), 60);
    assert_eq!(decls[1].members.as_ref().unwrap().len(), 60);

    let backend = RustWorkspaceBackend::new(dir.path().join("Cargo.toml"));

    // Unpaged signature read returns ALL 60 fields!
    let sig = backend
        .handle_tool(
            "read",
            json!({ "target": "BigStruct", "view": "signature" }),
        )
        .await;
    assert_eq!(sig.status, "ok");
    let data = sig.data.expect("sig data");
    assert_eq!(data["totalMembers"], 60);
    assert_eq!(data["truncated"], false);
    assert_eq!(data["members"].as_array().unwrap().len(), 60);
    assert_eq!(data["members"][59], "field_59: i32");

    // Explicit offset/limit paging works cleanly!
    let paged = backend
        .handle_tool(
            "read",
            json!({ "target": "BigStruct", "view": "signature", "offset": 10, "limit": 15 }),
        )
        .await;
    let pdata = paged.data.expect("paged data");
    assert_eq!(pdata["membersPage"]["total"], 60);
    assert_eq!(pdata["membersPage"]["returned"], 15);
    assert_eq!(pdata["membersPage"]["truncated"], true);
    assert_eq!(pdata["membersPage"]["nextOffset"], 25);
    assert_eq!(pdata["members"][0], "field_10: i32");

    // Enum variants also uncapped!
    let enum_sig = backend
        .handle_tool("read", json!({ "target": "BigEnum", "view": "signature" }))
        .await;
    assert_eq!(enum_sig.data.unwrap()["members"].as_array().unwrap().len(), 60);
}

// =============================================================================
// 7. Re-export detection + Type::method / file::symbol / file:line targeting
// =============================================================================
#[tokio::test]
async fn reexport_detection_and_qualified_symbol_targeting() {
    let reexport_src = "\
pub use alpha::Widget;
pub(crate) use beta::{
    Gadget,
    Gizmo,
};
pub struct RealType { pub x: i32 }
";
    assert!(is_reexport_line(reexport_src, 1));
    assert!(is_reexport_line(reexport_src, 2));
    assert!(is_reexport_line(reexport_src, 3));
    assert!(is_reexport_line(reexport_src, 4));
    assert!(!is_reexport_line(reexport_src, 6));

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"targeting\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(
        dir.path().join("src/engine.rs"),
        "pub struct Engine;\nimpl Engine {\n    pub fn compute(&self) -> i32 {\n        42\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("src/other.rs"),
        "pub struct Other;\nimpl Other {\n    pub fn compute(&self) -> i32 {\n        7\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("src/lib.rs"),
        "pub mod engine;\npub mod other;\npub use engine::Engine;\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new(dir.path().join("Cargo.toml"));

    // Type::method targeting
    let r1 = backend
        .handle_tool("read", json!({ "target": "Other::compute", "view": "body" }))
        .await;
    assert_eq!(r1.status, "ok");
    let d1 = r1.data.unwrap();
    assert_eq!(d1["file"], "src/other.rs");
    assert!(d1["content"].as_str().unwrap().contains("7"));

    // file.rs::Type::method targeting
    let r2 = backend
        .handle_tool(
            "read",
            json!({ "target": "src/engine.rs::Engine::compute", "view": "body" }),
        )
        .await;
    assert_eq!(r2.status, "ok");
    assert!(r2.data.unwrap()["content"].as_str().unwrap().contains("42"));

    // file.rs:line targeting
    let r3 = backend
        .handle_tool("read", json!({ "target": "src/engine.rs:3", "view": "signature" }))
        .await;
    assert_eq!(r3.status, "ok");
    assert_eq!(r3.data.unwrap()["name"], "compute");
}

// =============================================================================
// 8. UTF-16 WorkspaceEdit application
// =============================================================================
#[test]
fn apply_lsp_edits_handles_utf16_surrogates_and_multiple_edits() {
    // 🦀 is 4 UTF-8 bytes and 2 UTF-16 code units.
    // "let s = \"🦀\"; let x = 1;" -> `x` starts at UTF-16 col 18!
    let src = "let s = \"🦀\"; let x = 1;\nlet y = x + 2;\n";
    let x_utf16 = "let s = \"🦀\"; let ".encode_utf16().count() as u32;
    let y_x_utf16 = "let y = ".encode_utf16().count() as u32;

    let edits = vec![
        LspTextEdit {
            start_line: 0,
            start_char: x_utf16,
            end_line: 0,
            end_char: x_utf16 + 1,
            new_text: "count".to_string(),
        },
        LspTextEdit {
            start_line: 1,
            start_char: y_x_utf16,
            end_line: 1,
            end_char: y_x_utf16 + 1,
            new_text: "count".to_string(),
        },
    ];
    let updated = apply_lsp_edits(src, &edits);
    assert_eq!(updated, "let s = \"🦀\"; let count = 1;\nlet y = count + 2;\n");
}

// =============================================================================
// 9. Live end-to-end rust-analyzer smoke test against a real temp Cargo crate
// =============================================================================
#[tokio::test]
async fn live_rust_analyzer_smoke_test_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cargo_toml = dir.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "mini_smoke"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();

    std::fs::create_dir_all(dir.path().join("src")).unwrap();

    // 50-field struct + trait impl in src/model.rs to verify >40 fields & implementations with real rust-analyzer!
    let mut model_rs = String::from("pub trait Summarizable {\n    fn summary_value(&self) -> i32;\n}\n\npub struct BigRecord {\n");
    for i in 0..50 {
        model_rs.push_str(&format!("    pub f_{i:02}: i32,\n"));
    }
    model_rs.push_str("}\n\nimpl BigRecord {\n    pub fn first_field(&self) -> i32 {\n        self.f_00\n    }\n}\n\nimpl Summarizable for BigRecord {\n    fn summary_value(&self) -> i32 {\n        self.f_00\n    }\n}\n");
    std::fs::write(dir.path().join("src/model.rs"), &model_rs).unwrap();

    // src/lib.rs with pub use re-export + caller invoking helper_fn 8 times (>5 callSites!) + unit test.
    let clean_lib_rs = r#"pub mod model;
pub use model::BigRecord;

pub fn helper_fn(x: i32) -> i32 {
    x + 1
}

pub fn caller_many(v: i32) -> i32 {
    let mut acc = 0;
    acc += helper_fn(v + 1);
    acc += helper_fn(v + 2);
    acc += helper_fn(v + 3);
    acc += helper_fn(v + 4);
    acc += helper_fn(v + 5);
    acc += helper_fn(v + 6);
    acc += helper_fn(v + 7);
    acc += helper_fn(v + 8);
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn works() {
        assert_eq!(caller_many(0), 44);
    }
}
"#;
    let lib_rs_path = dir.path().join("src/lib.rs");
    std::fs::write(&lib_rs_path, clean_lib_rs).unwrap();

    // Non-blocking construction
    let backend = RustWorkspaceBackend::new(cargo_toml);
    assert!(!backend.is_warm());

    // Idempotent warmup
    backend.start_warmup();
    backend.start_warmup();

    assert!(
        backend.wait_until_warm(Duration::from_secs(60)).await,
        "rust-analyzer did not become warm within 60s"
    );
    let pid = backend.lsp_pid().expect("rust-analyzer should have a PID");

    // 1. workspace(status) & workspace(crates)
    let status = backend
        .handle_tool("workspace", json!({ "action": "status" }))
        .await;
    assert_eq!(status.status, "ok");
    assert!(!status.degraded);
    assert_eq!(status.data.as_ref().unwrap()["isWarm"], true);

    let crates = backend
        .handle_tool("workspace", json!({ "action": "crates" }))
        .await;
    assert_eq!(crates.status, "ok");
    assert_eq!(crates.data.as_ref().unwrap()["crates"][0]["name"], "mini_smoke");

    // 2. search(symbol): finds real definition in src/model.rs, filters out `pub use` re-export in src/lib.rs!
    let search = backend
        .handle_tool("search", json!({ "query": "BigRecord", "kind": "symbol" }))
        .await;
    assert_eq!(search.status, "ok");
    let search_items = search.data.unwrap()["items"].as_array().unwrap().clone();
    assert!(!search_items.is_empty(), "expected BigRecord match");
    assert_eq!(search_items[0]["file"], "src/model.rs");
    assert!(
        search_items.iter().all(|it| it["file"] != "src/lib.rs"),
        "pub use re-export in src/lib.rs should be filtered when real definition exists: {search_items:?}"
    );

    // 3. Semantic outline + 50-field signature
    let outline = backend
        .handle_tool(
            "read",
            json!({ "target": "src/model.rs", "view": "outline" }),
        )
        .await;
    assert_eq!(outline.status, "ok");
    assert_eq!(outline.data.as_ref().unwrap()["mode"], "semantic");

    let sig = backend
        .handle_tool(
            "read",
            json!({ "target": "BigRecord", "view": "signature" }),
        )
        .await;
    assert_eq!(sig.status, "ok");
    assert_eq!(sig.data.unwrap()["members"].as_array().unwrap().len(), 50);

    // 4. Callers: >5 callSites ALL returned (NO 5-callSite silent cap!)
    let callers = backend
        .handle_tool(
            "read",
            json!({ "target": "src/lib.rs::helper_fn", "view": "callers" }),
        )
        .await;
    assert_eq!(callers.status, "ok");
    let caller_items = callers.data.unwrap()["items"].as_array().unwrap().clone();
    let cm = caller_items
        .iter()
        .find(|c| c["name"] == "caller_many")
        .expect("caller_many should be in callers");
    let call_sites = cm["callSites"].as_array().expect("callSites array");
    assert_eq!(
        call_sites.len(),
        8,
        "all 8 callSites must be returned (no 5-cap!): {call_sites:?}"
    );

    // 4b. Callees: caller_many -> helper_fn with all 8 callSites (snippets from caller's file!)
    let callees = backend
        .handle_tool(
            "read",
            json!({ "target": "src/lib.rs::caller_many", "view": "callees" }),
        )
        .await;
    assert_eq!(callees.status, "ok");
    let callee_items = callees.data.unwrap()["items"].as_array().unwrap().clone();
    let hf = callee_items
        .iter()
        .find(|c| c["name"] == "helper_fn")
        .expect("helper_fn should be in callees");
    assert_eq!(hf["callSites"].as_array().unwrap().len(), 8);

    // 4c. Implementations of trait Summarizable -> finds BigRecord impl in src/model.rs
    let impls = backend
        .handle_tool(
            "read",
            json!({ "target": "src/model.rs::Summarizable", "view": "implementations" }),
        )
        .await;
    assert_eq!(impls.status, "ok");
    assert!(
        impls.data.as_ref().unwrap()["total"].as_u64().unwrap_or(0) >= 1,
        "expected >= 1 implementation of Summarizable: {:?}",
        impls
    );

    // 4d. Context package bounded by budget
    let ctx = backend
        .handle_tool(
            "context",
            json!({ "task": "Inspect BigRecord and helper_fn", "budget": 3000 }),
        )
        .await;
    assert_eq!(ctx.status, "ok");
    assert!(
        !ctx.data.as_ref().unwrap()["symbols"].as_array().unwrap().is_empty(),
        "context should find symbols"
    );

    // 4e. Cleanup format preview
    let fmt = backend
        .handle_tool(
            "cleanup",
            json!({ "target": "src/lib.rs", "profile": "format", "mode": "preview" }),
        )
        .await;
    assert!(
        fmt.status == "ok" || fmt.status == "unchanged",
        "cleanup format preview failed: {:?}",
        fmt
    );

    // 5. External disk edit sync -> verify catches injected compile error immediately!
    let broken_lib_rs = format!(
        "{clean_lib_rs}\npub fn broken_fn() -> i32 {{ undefined_symbol_abc() }}\n"
    );
    std::fs::write(&lib_rs_path, &broken_lib_rs).unwrap();

    let verify_err = backend
        .handle_tool("verify", json!({ "target": "src/lib.rs" }))
        .await;
    assert_eq!(verify_err.status, "ok");
    let err_count = verify_err.data.as_ref().unwrap()["errors"]
        .as_u64()
        .unwrap_or(0);
    assert!(
        err_count >= 1,
        "verify MUST catch freshly edited external compile error (checks lowercase Windows URI + disk sync): {:?}",
        verify_err
    );

    // Restore clean file -> verify returns 0 errors!
    std::fs::write(&lib_rs_path, clean_lib_rs).unwrap();
    let verify_clean = backend
        .handle_tool("verify", json!({ "target": "src/lib.rs" }))
        .await;
    assert_eq!(verify_clean.status, "ok");
    assert_eq!(
        verify_clean.data.as_ref().unwrap()["errors"],
        0,
        "expected 0 errors after reverting: {:?}",
        verify_clean
    );

    // 6. Refactor rename: preview (isolated!) -> commit -> undo!
    let preview = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "rename",
                "target": "src/lib.rs::helper_fn",
                "mode": "preview",
                "arguments": { "newName": "compute_helper" }
            }),
        )
        .await;
    assert_eq!(preview.status, "ok", "rename preview failed: {:?}", preview);
    let tx_id = preview.data.as_ref().unwrap()["transaction"]
        .as_str()
        .expect("transaction id")
        .to_string();
    // Preview MUST NOT touch disk!
    let disk_after_preview = std::fs::read_to_string(&lib_rs_path).unwrap();
    assert!(disk_after_preview.contains("pub fn helper_fn"));
    assert!(!disk_after_preview.contains("compute_helper"));

    let committed = backend
        .handle_tool(
            "refactor",
            json!({ "operation": "commit", "target": tx_id }),
        )
        .await;
    assert_eq!(committed.status, "ok", "commit failed: {:?}", committed);
    assert_eq!(committed.data.as_ref().unwrap()["errors"], 0);
    let undo_id = committed.data.as_ref().unwrap()["undoId"]
        .as_str()
        .expect("undoId")
        .to_string();
    let disk_after_commit = std::fs::read_to_string(&lib_rs_path).unwrap();
    assert!(disk_after_commit.contains("pub fn compute_helper"));

    let undone = backend
        .handle_tool(
            "refactor",
            json!({ "operation": "undo", "target": undo_id }),
        )
        .await;
    assert_eq!(undone.status, "ok", "undo failed: {:?}", undone);
    assert_eq!(undone.data.as_ref().unwrap()["errors"], 0);
    let disk_after_undo = std::fs::read_to_string(&lib_rs_path).unwrap();
    assert!(disk_after_undo.contains("pub fn helper_fn"));

    // 7. Cargo verify + cargo build(test)
    let cargo_verify = backend
        .handle_tool("verify", json!({ "level": "cargo" }))
        .await;
    assert_eq!(cargo_verify.status, "ok");
    assert_eq!(cargo_verify.data.as_ref().unwrap()["errors"], 0);

    let cargo_test = backend
        .handle_tool("build", json!({ "action": "test" }))
        .await;
    assert_eq!(cargo_test.status, "ok", "cargo test failed: {:?}", cargo_test);
    assert_eq!(cargo_test.data.as_ref().unwrap()["passed"], 1);
    assert_eq!(cargo_test.data.as_ref().unwrap()["failed"], 0);

    // 8. Shutdown must cleanly terminate rust-analyzer (no orphan!)
    backend.shutdown().await;
    assert!(
        poll_process_dead(pid, Duration::from_secs(3)).await,
        "rust-analyzer PID {pid} should be dead after shutdown!"
    );
}

// =============================================================================
// 10. Dropping RustWorkspaceBackend without shutdown() kills rust-analyzer via Job Object
// =============================================================================
#[tokio::test]
async fn dropping_backend_without_shutdown_terminates_rust_analyzer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cargo_toml = dir.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        "[package]\nname = \"drop_kill\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn ping() -> u32 { 1 }\n").unwrap();

    let pid = {
        let backend = RustWorkspaceBackend::new_with_test_lsp_binary(cargo_toml, mock_ra_binary());
        backend.start_warmup();
        // Wait briefly until mock rust-analyzer has spawned and completed initialize.
        let mut found_pid = None;
        for _ in 0..100 {
            if let Some(p) = backend.lsp_pid() {
                found_pid = Some(p);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid = found_pid.expect("mock rust-analyzer should have started");
        assert!(is_process_alive(pid), "mock rust-analyzer should be alive before drop");
        pid
        // `backend` drops here WITHOUT calling `shutdown()`!
    };

    assert!(
        poll_process_dead(pid, Duration::from_secs(3)).await,
        "rust-analyzer PID {pid} must be terminated when RustWorkspaceBackend is dropped!"
    );
}

// =============================================================================
// 11. Cold syntax outliner indexes nested `mod a { mod b { ... } }` without fn locals
// =============================================================================
#[tokio::test]
async fn nested_mod_syntax_outliner_indexes_deep_declarations_without_fn_locals() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"nested_mods\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let code = r#"
pub mod outer_mod {
    pub fn outer_fn() {}
    pub mod inner_mod {
        pub struct DeepStruct {
            pub v: i32,
        }
        impl DeepStruct {
            pub fn deep_method(&self) -> i32 {
                fn hidden_local_fn() -> i32 { 1 }
                self.v + hidden_local_fn()
            }
        }
    }
}
"#;
    std::fs::write(dir.path().join("src/lib.rs"), code).unwrap();

    let decls = parse_declarations(code);
    assert!(decls.iter().any(|d| d.name == "DeepStruct" && d.kind == "struct"));
    assert!(
        decls
            .iter()
            .any(|d| d.name == "deep_method" && d.container.as_deref() == Some("DeepStruct")),
        "expected DeepStruct::deep_method in nested mod: {decls:?}"
    );
    assert!(
        !decls.iter().any(|d| d.name == "hidden_local_fn"),
        "local fn inside function body must not leak into declarations: {decls:?}"
    );

    let backend = RustWorkspaceBackend::new(dir.path().join("Cargo.toml"));
    let r1 = backend
        .handle_tool("search", json!({ "query": "DeepStruct", "kind": "symbol" }))
        .await;
    let r1_items = r1.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(!r1_items.is_empty(), "expected DeepStruct hit");
    assert_eq!(r1_items[0]["shortName"], "DeepStruct");
    assert_eq!(r1_items[0]["kind"], "struct");

    let r2 = backend
        .handle_tool("search", json!({ "query": "DeepStruct::deep_method", "kind": "symbol" }))
        .await;
    assert_eq!(r2.data.as_ref().unwrap()["total"], 1);
    assert_eq!(r2.data.as_ref().unwrap()["items"][0]["name"], "DeepStruct::deep_method");
}

// =============================================================================
// 12. Live auto_import (4 sources), test filter, symbol ranking, outline, & crash respawn
// =============================================================================
#[tokio::test]
async fn live_auto_import_test_filter_ranking_outline_and_crash_respawn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // Workspace manifest with 2 member crates + 1 external path dependency.
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core_lib\", \"crates/app_lib\"]\n",
    )
    .unwrap();

    // External path dependency outside workspace members.
    std::fs::create_dir_all(root.join("vendor/ext_dep/src")).unwrap();
    std::fs::write(
        root.join("vendor/ext_dep/Cargo.toml"),
        "[package]\nname = \"ext_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("vendor/ext_dep/src/lib.rs"),
        "pub struct ExtToken { pub id: u32 }\nimpl ExtToken { pub fn make(id: u32) -> Self { Self { id } } }\n",
    )
    .unwrap();

    // crates/core_lib: workspace crate + 2 distinct tests + fn containing local const.
    std::fs::create_dir_all(root.join("crates/core_lib/src")).unwrap();
    std::fs::write(
        root.join("crates/core_lib/Cargo.toml"),
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/core_lib/src/lib.rs"),
        r#"pub struct AlphaWidget {
    pub value: i32,
}

impl AlphaWidget {
    pub fn new(value: i32) -> Self {
        Self { value }
    }
}

pub fn with_local_const() -> i32 {
    const INNER_LOCAL_CONST: i32 = 42;
    INNER_LOCAL_CONST
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alpha_only() {
        assert_eq!(AlphaWidget::new(1).value, 1);
    }

    #[test]
    fn test_beta_only() {
        assert_eq!(with_local_const(), 42);
    }
}
"#,
    )
    .unwrap();

    // crates/app_lib: depends on core_lib & ext_dep; has submod & symbols for ranking tests.
    std::fs::create_dir_all(root.join("crates/app_lib/src")).unwrap();
    std::fs::write(
        root.join("crates/app_lib/Cargo.toml"),
        "[package]\nname = \"app_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore_lib = { path = \"../core_lib\" }\next_dep = { path = \"../../vendor/ext_dep\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/app_lib/src/submod.rs"),
        "pub struct LocalHelper { pub n: usize }\nimpl LocalHelper { pub fn create(n: usize) -> Self { Self { n } } }\n",
    )
    .unwrap();
    let app_lib_path = root.join("crates/app_lib/src/lib.rs");
    let baseline_app = r#"pub mod submod;

pub fn validate_safe_project_id() -> bool { true }
pub fn my_test_helper() -> i32 { 1 }
pub fn test_prefix_case() -> i32 { 2 }
"#;
    std::fs::write(&app_lib_path, baseline_app).unwrap();

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));
    backend.start_warmup();
    assert!(
        backend.wait_until_warm(Duration::from_secs(60)).await,
        "rust-analyzer did not become warm"
    );

    // 1. P0-1: Live auto_import & code_action across ALL 4 import sources!
    let cases = [
        (
            "workspace_crate",
            "pub mod submod;\n\npub fn make_w() -> AlphaWidget {\n    AlphaWidget::new(1)\n}\n",
            "core_lib::AlphaWidget",
        ),
        (
            "same_crate_submod",
            "pub mod submod;\n\npub fn make_l() -> LocalHelper {\n    LocalHelper::create(1)\n}\n",
            "LocalHelper",
        ),
        (
            "std_collections",
            "pub mod submod;\n\npub fn make_q() -> VecDeque<i32> {\n    VecDeque::new()\n}\n",
            "std::collections::VecDeque",
        ),
        (
            "external_dep",
            "pub mod submod;\n\npub fn make_e() -> ExtToken {\n    ExtToken::make(7)\n}\n",
            "ext_dep::ExtToken",
        ),
    ];

    for (label, code, expected_import) in cases {
        std::fs::write(&app_lib_path, code).unwrap();

        // Listing code actions at line 3 must surface the `Import ...` action!
        let list_res = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "code_action",
                    "target": "crates/app_lib/src/lib.rs:3",
                }),
            )
            .await;
        assert_eq!(list_res.status, "ok", "{label} code_action failed: {list_res:?}");
        let titles: Vec<&str> = list_res.data.as_ref().unwrap()["actions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["title"].as_str())
            .collect();
        assert!(
            titles.iter().any(|t| t.contains("Import ") && t.contains(expected_import)),
            "{label}: expected Import action for '{expected_import}', got: {titles:?}"
        );

        // Apply auto_import and verify the file updates with 0 post-edit errors!
        let apply_res = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "auto_import",
                    "target": "crates/app_lib/src/lib.rs:3",
                    "mode": "apply",
                }),
            )
            .await;
        assert_eq!(apply_res.status, "ok", "{label} auto_import failed: {apply_res:?}");
        assert_eq!(
            apply_res.data.as_ref().unwrap()["errors"],
            0,
            "{label} post-import errors: {apply_res:?}"
        );
        let updated = std::fs::read_to_string(&app_lib_path).unwrap();
        assert!(
            updated.contains("use ") && updated.contains(expected_import),
            "{label}: expected `use ...{expected_import}` in:\n{updated}"
        );
    }

    // Also verify explicit `file:line:col` + `arguments.symbol` targeting on VecDeque.
    std::fs::write(
        &app_lib_path,
        "pub mod submod;\n\npub fn make_q() -> VecDeque<i32> {\n    VecDeque::new()\n}\n",
    )
    .unwrap();
    let col_preview = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "auto_import",
                "target": "crates/app_lib/src/lib.rs:3:20",
                "mode": "preview",
                "arguments": { "symbol": "VecDeque" }
            }),
        )
        .await;
    assert_eq!(
        col_preview.status, "ok",
        "file:line:col auto_import preview failed: {col_preview:?}"
    );

    // Restore baseline app_lib for ranking test.
    std::fs::write(&app_lib_path, baseline_app).unwrap();
    let _ = backend
        .handle_tool("verify", json!({ "target": "crates/app_lib/src/lib.rs" }))
        .await;

    // 2. P1-3: build(action="test") test filtering!
    let t_target = backend
        .handle_tool("build", json!({ "action": "test", "target": "test_alpha_only" }))
        .await;
    assert_eq!(t_target.status, "ok", "filtered test by target failed: {t_target:?}");
    assert_eq!(
        t_target.data.as_ref().unwrap()["passed"],
        1,
        "target='test_alpha_only' must run only 1 test, got: {t_target:?}"
    );

    let t_arg = backend
        .handle_tool(
            "build",
            json!({
                "action": "test",
                "target": "core_lib",
                "arguments": { "filter": "test_beta_only" }
            }),
        )
        .await;
    assert_eq!(t_arg.status, "ok", "filtered test by arguments.filter failed: {t_arg:?}");
    assert_eq!(
        t_arg.data.as_ref().unwrap()["passed"],
        1,
        "arguments.filter='test_beta_only' must run only 1 test, got: {t_arg:?}"
    );

    // 3. P1-6: search(symbol) ranks prefix > substring and drops fuzzy-only noise!
    let ranked = backend
        .handle_tool("search", json!({ "query": "test_", "kind": "symbol", "limit": 10 }))
        .await;
    assert_eq!(ranked.status, "ok");
    let ranked_names: Vec<&str> = ranked.data.as_ref().unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["shortName"].as_str())
        .collect();
    assert!(
        ranked_names.iter().all(|n| n.to_ascii_lowercase().contains("test_")),
        "fuzzy-only symbols like validate_safe_project_id must be filtered when substring hits exist: {ranked_names:?}"
    );
    let pos_prefix = ranked_names
        .iter()
        .position(|&n| n == "test_prefix_case")
        .expect("test_prefix_case missing");
    let pos_sub = ranked_names
        .iter()
        .position(|&n| n == "my_test_helper")
        .expect("my_test_helper missing");
    assert!(
        pos_prefix < pos_sub,
        "prefix match must outrank substring match: {ranked_names:?}"
    );

    // 4. P2: Semantic read(outline) must NOT recurse into fn bodies (no INNER_LOCAL_CONST)!
    let core_outline = backend
        .handle_tool(
            "read",
            json!({ "target": "crates/core_lib/src/lib.rs", "view": "outline" }),
        )
        .await;
    assert_eq!(core_outline.status, "ok");
    assert_eq!(core_outline.data.as_ref().unwrap()["mode"], "semantic");
    let outline_names: Vec<&str> = core_outline.data.as_ref().unwrap()["declarations"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["name"].as_str())
        .collect();
    assert!(outline_names.contains(&"with_local_const"), "outline={outline_names:?}");
    assert!(
        !outline_names.iter().any(|n| n.contains("INNER_LOCAL_CONST")),
        "semantic outline must not leak local consts inside fn bodies: {outline_names:?}"
    );

    let real_pid = backend.lsp_pid().expect("initial live rust-analyzer PID");
    backend.shutdown().await;
    assert!(
        poll_process_dead(real_pid, Duration::from_secs(3)).await,
        "real rust-analyzer PID {real_pid} should be dead after shutdown"
    );

    // 5. P1-4: Kill LSP mid-session -> search(symbol) triggers automatic respawn!
    // Uses a real OS child mock LSP process so Job Object kill & process respawn run in <0.5s.
    let crash_backend =
        RustWorkspaceBackend::new_with_test_lsp_binary(root.join("Cargo.toml"), mock_ra_binary());
    crash_backend.start_warmup();
    assert!(
        crash_backend.wait_until_warm(Duration::from_secs(10)).await,
        "mock rust-analyzer did not become warm: {}",
        crash_backend.status_detail()
    );
    let pid1 = crash_backend.lsp_pid().expect("initial mock rust-analyzer PID");
    kill_pid_force(pid1);
    assert!(
        poll_backend_stopped(&crash_backend, pid1, Duration::from_secs(3)).await,
        "killed PID {pid1} should be dead and marked stopped (status={})",
        crash_backend.status_detail()
    );

    // Calling search(symbol) after crash must trigger non-blocking background respawn!
    let after_crash_search = crash_backend
        .handle_tool("search", json!({ "query": "AlphaWidget", "kind": "symbol" }))
        .await;
    assert_eq!(after_crash_search.status, "ok");

    // Wait for the background respawn triggered by search(symbol) to become warm!
    let mut respawned = false;
    for _ in 0..120 {
        if crash_backend.is_warm() {
            respawned = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        respawned,
        "search(symbol) after crash must trigger background respawn to warm state! status={}",
        crash_backend.status_detail()
    );
    let pid2 = crash_backend.lsp_pid().expect("respawned rust-analyzer PID");
    assert_ne!(pid1, pid2, "respawned PID must differ from killed PID");

    // Kill AGAIN and fire 3 concurrent verify calls -> must recover cleanly with single PID!
    kill_pid_force(pid2);
    assert!(
        poll_backend_stopped(&crash_backend, pid2, Duration::from_secs(3)).await,
        "killed PID {pid2} should be dead and marked stopped"
    );
    let (v1, v2, v3) = tokio::join!(
        crash_backend.handle_tool("verify", json!({ "target": "crates/core_lib/src/lib.rs" })),
        crash_backend.handle_tool("verify", json!({ "target": "crates/core_lib/src/lib.rs" })),
        crash_backend.handle_tool("verify", json!({ "target": "crates/app_lib/src/lib.rs" })),
    );
    assert_eq!(v1.status, "ok");
    assert_eq!(v2.status, "ok");
    assert_eq!(v3.status, "ok");
    let pid3 = crash_backend.lsp_pid().expect("concurrent respawn PID");
    assert_ne!(pid2, pid3);

    crash_backend.shutdown().await;
    assert!(
        poll_process_dead(pid3, Duration::from_secs(3)).await,
        "rust-analyzer PID {pid3} must be dead after shutdown"
    );
}

async fn poll_process_dead(pid: u32, max_wait: Duration) -> bool {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline {
        if !is_process_alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    !is_process_alive(pid)
}

async fn poll_backend_stopped(
    backend: &RustWorkspaceBackend,
    pid: u32,
    max_wait: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + max_wait;
    while std::time::Instant::now() < deadline {
        if !is_process_alive(pid) && backend.status_detail().contains("stopped") {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    !is_process_alive(pid) && backend.status_detail().contains("stopped")
}

fn mock_ra_binary() -> String {
    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| {
        let base_dir = option_env!("CARGO_TARGET_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&base_dir);
        let exe = base_dir.join(format!("semantic-test-mock-ra-v1{}", std::env::consts::EXE_SUFFIX));
        if exe.is_file() {
            return exe.to_string_lossy().into_owned();
        }
        let pid = std::process::id();
        let src = base_dir.join(format!("semantic-test-mock-ra-{pid}.rs"));
        let tmp_exe = base_dir.join(format!(
            "semantic-test-mock-ra-{pid}{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::write(&src, MOCK_RA_SOURCE).expect("write mock_ra.rs");
        let status = std::process::Command::new("rustc")
            .args([
                "--edition",
                "2021",
                src.to_str().unwrap(),
                "-o",
                tmp_exe.to_str().unwrap(),
            ])
            .status()
            .expect("compile mock_ra.rs with rustc");
        let _ = std::fs::remove_file(&src);
        assert!(status.success(), "rustc failed building mock_ra: {status}");
        if !exe.is_file() {
            let _ = std::fs::rename(&tmp_exe, &exe);
        } else {
            let _ = std::fs::remove_file(&tmp_exe);
        }
        let chosen = if exe.is_file() { exe } else { tmp_exe };
        chosen.to_string_lossy().into_owned()
    })
    .clone()
}

const MOCK_RA_SOURCE: &str = r###"use std::io::{self, BufRead, BufReader, Read, Write};

fn write_msg(out: &mut impl Write, body: &str) {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    let _ = out.write_all(header.as_bytes());
    let _ = out.write_all(body.as_bytes());
    let _ = out.flush();
}

fn extract_str_field<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let start = json.find(&pat)? + pat.len();
    let end = json[start..].find('"')?;
    Some(&json[start..start + end])
}

fn extract_id_token(json: &str) -> Option<&str> {
    let head = match json.find("\"params\":") {
        Some(idx) => &json[..idx],
        None => json,
    };
    let pat = "\"id\":";
    let start = head.find(pat)? + pat.len();
    let rest = head[start..].trim_start();
    if let Some(after_q) = rest.strip_prefix('"') {
        let end = after_q.find('"')?;
        Some(&rest[..end + 2])
    } else {
        let end = rest.find([',', '}']).unwrap_or(rest.len());
        Some(rest[..end].trim())
    }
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
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().ok();
                }
            }
        }
        let Some(len) = content_len else { continue; };
        let mut buf = vec![0u8; len];
        if reader.read_exact(&mut buf).is_err() {
            return;
        }
        let msg = String::from_utf8_lossy(&buf);
        let method = extract_str_field(&msg, "method").unwrap_or("");
        let id = extract_id_token(&msg);
        match method {
            "initialize" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"capabilities":{{}}}}}}"#));
                }
            }
            "initialized" => {
                write_msg(&mut out, r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"rustAnalyzer/cachePriming","value":{"kind":"begin","title":"Indexing"}}}"#);
                write_msg(&mut out, r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"rustAnalyzer/cachePriming","value":{"kind":"end"}}}"#);
            }
            "workspace/symbol" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":[]}}"#));
                }
            }
            "textDocument/diagnostic" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"kind":"full","items":[]}}}}"#));
                }
            }
            "shutdown" => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":null}}"#));
                }
            }
            "exit" => return,
            _ => {
                if let Some(id) = id {
                    write_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":null}}"#));
                }
            }
        }
    }
}
"###;

#[cfg(windows)]
fn kill_pid_force(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .output();
}

#[cfg(not(windows))]
fn kill_pid_force(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .output();
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output();
    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            text.contains(&pid.to_string())
        }
        Err(_) => false,
    }
}

#[cfg(not(windows))]
fn is_process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}
