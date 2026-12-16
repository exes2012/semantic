use std::fs;
use std::path::Path;

use serde_json::json;

use semantic::client_budget::{configure_from_client, current_budget, ClientBudget};
use semantic::fast_search::is_strict_test_path;
use semantic::hub::Hub;
use semantic::mcp::handle_tool_call_with_cache;

#[tokio::test]
async fn wave8_zero_unit_cache_recovers_on_reload_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("README.md"), "# fresh repo\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    assert!(hub.units().is_empty(), "pre-condition: starts with 0 units");

    // Create Cargo.toml + crate AFTER initial open (mirrors rust-daw startup bug).
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fresh_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn hello_world() -> i32 { 42 }\n").unwrap();

    // 1. workspace(action="reload") must re-discover the newly created Rust unit.
    let reload_res = hub
        .dispatch("workspace", json!({ "action": "reload" }))
        .await;
    assert_eq!(reload_res.status, "ok", "reload failed: {}", reload_res.summary);
    assert_eq!(hub.units().len(), 1, "unit must be discovered after reload");

    // 2. Also verify a second directory cached with 0 units via workspace param recovers automatically.
    let dir2 = tempfile::tempdir().unwrap();
    let root2 = dir2.path();
    fs::write(root2.join("README.md"), "# second repo\n").unwrap();
    let status0 = hub
        .dispatch(
            "workspace",
            json!({ "action": "status", "workspace": root2.to_string_lossy() }),
        )
        .await;
    assert!(status0.summary.contains("0 unit(s)"), "unexpected: {}", status0.summary);

    fs::write(
        root2.join("Cargo.toml"),
        "[package]\nname = \"second_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root2.join("src")).unwrap();
    fs::write(root2.join("src/lib.rs"), "pub fn second_fn() -> i32 { 7 }\n").unwrap();

    let status1 = hub
        .dispatch(
            "workspace",
            json!({ "action": "status", "workspace": root2.to_string_lossy() }),
        )
        .await;
    assert!(
        status1.summary.contains("1 unit(s)"),
        "0-unit cached context must re-discover Cargo.toml automatically: {}",
        status1.summary
    );
    hub.shutdown().await;
}

#[tokio::test]
async fn wave8_batch_read_objects_mod_rs_hint_and_mcp_normalization() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"norm_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/dsp.rs"),
        "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    2\n}\n",
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod dsp;\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. read(targets=[{target, startLine, endLine, view}]) must work without dropping objects.
    let batch = hub
        .dispatch(
            "read",
            json!({
                "targets": [
                    { "target": "src/dsp.rs", "view": "range", "startLine": 1, "endLine": 3 },
                    { "target": "src/dsp.rs", "view": "range", "startLine": 5, "endLine": 7 }
                ]
            }),
        )
        .await;
    assert_eq!(batch.status, "ok", "batch object read failed: {}", batch.summary);
    let items = batch.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert!(items[0]["data"]["content"].as_str().unwrap().contains("fn alpha"));
    assert!(items[1]["data"]["content"].as_str().unwrap().contains("fn beta"));

    // 2. Requesting missing `src/dsp/mod.rs` auto-resolves to sibling `src/dsp.rs` with provenance tag.
    let resolved = hub
        .dispatch("read", json!({ "target": "src/dsp/mod.rs", "view": "range" }))
        .await;
    assert_eq!(
        resolved.status, "ok",
        "expected auto-resolve to src/dsp.rs, got: {}",
        resolved.summary
    );
    assert!(
        resolved.summary.contains("src/dsp.rs") && resolved.summary.contains("resolved from"),
        "expected resolved-from provenance, got: {}",
        resolved.summary
    );
    assert!(
        resolved.data.as_ref().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("fn alpha"),
        "expected actual file contents of src/dsp.rs"
    );

    // 3. Stringified JSON arguments in MCP tools/call refactor(edit) succeed cleanly.
    let rpc = handle_tool_call_with_cache(
        &hub,
        None,
        json!(1),
        json!({
            "name": "refactor",
            "arguments": {
                "operation": "edit",
                "target": "src/dsp.rs",
                "mode": "apply",
                "arguments": "{\"oldText\":\"    1\",\"newText\":\"    101\",\"verify\":false}"
            }
        }),
    )
    .await;
    let text = rpc["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        text.starts_with("OK:"),
        "stringified arguments must be unwrapped cleanly, got: {text}"
    );
    assert!(fs::read_to_string(root.join("src/dsp.rs")).unwrap().contains("101"));

    // 4. Single-colon file.rs:symbol normalizes to file.rs::symbol through MCP entry.
    let sym_rpc = handle_tool_call_with_cache(
        &hub,
        None,
        json!(2),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/dsp.rs:beta",
                "view": "body"
            }
        }),
    )
    .await;
    let sym_text = sym_rpc["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        sym_text.contains("fn beta"),
        "single-colon file.rs:symbol should resolve symbol body, got: {sym_text}"
    );

    // 5. Rust src/**/tests.rs classified as test path.
    assert!(is_strict_test_path("crates/rdaw-engine/src/exec/tests.rs"));
    assert!(is_strict_test_path("crates/rdaw-engine/src/graph/test.rs"));
    assert!(!is_strict_test_path("crates/rdaw-engine/src/contest.rs"));

    // 6. Client budget switches cleanly between Claude Code and Antigravity.
    let claude = configure_from_client(Some("claude-code"));
    assert_eq!(claude.inline_read, 22_000);
    assert_eq!(current_budget().profile, "claude");
    let agy = configure_from_client(Some("antigravity-cli"));
    assert_eq!(agy.inline_read, 8_500);
    assert_eq!(current_budget().profile, "antigravity");
    let _ = ClientBudget::resolve(Some("claude"), None);
    let _ = Path::new("ok");

    hub.shutdown().await;
}

#[tokio::test]
async fn wave8_compact_read_exclude_tests_compact_line_numbers_and_one_line_outline() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"compact_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn compute_wide(\n    alpha: i32,\n    beta: i32,\n) -> i32 {\n    alpha + beta\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn test_hidden_in_prod_read() {\n        assert_eq!(compute_wide(1, 2), 3);\n    }\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Compact `{ln}:` numbering + `excludeTests: true` skips #[cfg(test)] mod tests.
    let read_prod = hub
        .dispatch(
            "read",
            json!({
                "target": "src/lib.rs",
                "view": "content",
                "arguments": { "excludeTests": true }
            }),
        )
        .await;
    assert_eq!(read_prod.status, "ok");
    let content = read_prod.data.as_ref().unwrap()["content"].as_str().unwrap();
    assert!(content.contains("1:pub fn compute_wide("), "expected compact line prefix: {content}");
    assert!(!content.contains("test_hidden_in_prod_read"), "cfg(test) body must be omitted: {content}");
    assert!(content.contains("#[cfg(test)]"), "must show omission marker: {content}");

    // 2. Outline with `excludeTests: true` omits test declarations and renders compact 1-line signature.
    let outline_res = hub
        .dispatch(
            "read",
            json!({
                "target": "src/lib.rs",
                "view": "outline",
                "arguments": { "excludeTests": true }
            }),
        )
        .await;
    assert_eq!(outline_res.status, "ok");
    let rendered = semantic::format::render_compact("read", &outline_res);
    assert!(rendered.contains("pub fn compute_wide(alpha: i32, beta: i32) -> i32"), "rendered={rendered}");
    assert!(!rendered.contains("test_hidden_in_prod_read"), "rendered={rendered}");

    hub.shutdown().await;
}

#[tokio::test]
async fn wave9_bg_cargo_check_attaches_errors_and_ok_to_next_tool_call() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"bg_hook_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn compute() -> i32 {\n    10\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Introduce a real type error under default fast lsp-only verify -> must NOT block,
    //    must report honest `VERIFY: lsp-only` AND schedule background `cargo check -p bg_hook_demo`.
    let edit_bad = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "oldText": "    10",
                    "newText": "    \"oops_string\""
                }
            }),
        )
        .await;
    assert_eq!(edit_bad.status, "ok", "edit failed: {}", edit_bad.summary);
    assert!(
        edit_bad.summary.contains("VERIFY: lsp-only, compile not checked"),
        "missing honest lsp-only tag: {}",
        edit_bad.summary
    );
    assert!(
        edit_bad.data.as_ref().unwrap().get("bgVerifyScheduled").is_some(),
        "expected bgVerifyScheduled in data: {:?}",
        edit_bad.data
    );

    // 2. Wait for background cargo check to complete, then call `workspace(action="status")`
    //    (proves bgVerify attaches to workspace calls AND errors are deduplicated under --all-targets!).
    assert!(
        hub.wait_bg_verify_for_root(root, std::time::Duration::from_secs(30))
            .await,
        "bg cargo check did not finish in time"
    );
    let status_res = hub
        .dispatch("workspace", json!({ "action": "status" }))
        .await;
    assert_eq!(status_res.status, "ok");
    let bg = status_res
        .data
        .as_ref()
        .unwrap()
        .get("bgVerify")
        .expect("bgVerify must attach to workspace(action=status) response");
    assert_eq!(bg["status"], "failed", "expected failed bgVerify: {bg:?}");
    assert_eq!(
        bg["errorCount"].as_u64().unwrap_or(0),
        1,
        "E0308 must be deduplicated across lib + test targets (not emitted twice): {bg:?}"
    );
    let rendered = semantic::format::render_compact("workspace", &status_res);
    assert!(
        rendered.contains("BG CARGO CHECK FAILED") && rendered.contains("E0308"),
        "rendered workspace(status) response must surface E0308 cleanly:\n{rendered}"
    );
    assert_eq!(
        rendered.matches("E0308").count(),
        1,
        "E0308 must appear once (no duplicates):\n{rendered}"
    );

    // 3. One-shot drain: subsequent call must NOT repeat the already-delivered report.
    let second_read = hub
        .dispatch("read", json!({ "target": "src/lib.rs:1-3" }))
        .await;
    assert!(second_read.data.as_ref().unwrap().get("bgVerify").is_none());

    // 4. Fix the type error -> next call receives BG CARGO CHECK OK (0 error(s)).
    let edit_fix = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "oldText": "    \"oops_string\"",
                    "newText": "    42"
                }
            }),
        )
        .await;
    assert_eq!(edit_fix.status, "ok", "fix failed: {}", edit_fix.summary);
    assert!(
        hub.wait_bg_verify_for_root(root, std::time::Duration::from_secs(30))
            .await
    );
    let after_fix = hub
        .dispatch("read", json!({ "target": "src/lib.rs:1-3" }))
        .await;
    let bg_ok = after_fix
        .data
        .as_ref()
        .unwrap()
        .get("bgVerify")
        .expect("bgVerify OK must attach to next call");
    assert_eq!(bg_ok["status"], "ok", "expected ok bgVerify: {bg_ok:?}");
    assert_eq!(bg_ok["errorCount"], 0);
    let rendered_ok = semantic::format::render_compact("read", &after_fix);
    assert!(
        rendered_ok.contains("BG CARGO CHECK OK"),
        "rendered={rendered_ok}"
    );

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn wave9_unread_symbol_map_large_content_and_honest_macro_zero() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"read_macro_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();

    // 1. Large Rust file (~24 KB, 260 lines) with distinct symbols in the tail.
    let mut big = String::new();
    for i in 1..=220 {
        big.push_str(&format!(
            "pub fn filler_item_{i:03}() -> usize {{ {i} }} // padding line to exceed inline 8.5KB budget cleanly\n"
        ));
    }
    big.push_str("\npub fn compute_latencies(x: usize) -> usize {\n    x * 2\n}\n\npub struct GraphEngine;\n");
    fs::write(root.join("src/big.rs"), &big).unwrap();

    // 2. Macro-generated symbol (`define_id!(TrackId)`), invisible to cold tree-sitter declarations.
    fs::write(
        root.join("src/lib.rs"),
        "macro_rules! define_id {\n    ($($name:ident),*) => { $(pub struct $name(pub u64);)* };\n}\n\ndefine_id!(\n    TrackId,\n    ClipId\n);\n\npub mod big;\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // A) Truncated `read(range)` with inline budget stays < 9.5 KB AND surfaces UNREAD SYMBOLS + view="body" + 1-shot read_file tip.
    let range_res = hub
        .dispatch("read", json!({ "target": "src/big.rs:1-260", "view": "range", "budget": 8500 }))
        .await;
    assert_eq!(range_res.status, "ok");
    let rendered_range = semantic::format::render_compact("read", &range_res);
    assert!(
        rendered_range.len() < 9_500,
        "truncated range + unread map must stay < 9.5KB, got {} chars",
        rendered_range.len()
    );
    assert!(
        rendered_range.contains("UNREAD SYMBOLS")
            && rendered_range.contains("filler_item_")
            && rendered_range.contains("view=\"body\"")
            && rendered_range.contains("read_file("),
        "expected UNREAD SYMBOLS map + jump & 1-shot read_file tips:\n{rendered_range}"
    );

    // B) Explicit `view="content"` on the same 24 KB file returns the FULL file without 8.5 KB truncation.
    let content_res = hub
        .dispatch("read", json!({ "target": "src/big.rs", "view": "content" }))
        .await;
    assert_eq!(content_res.status, "ok");
    assert_eq!(content_res.data.as_ref().unwrap()["truncated"], json!(false));
    let full_text = content_res.data.as_ref().unwrap()["content"].as_str().unwrap();
    assert!(
        full_text.contains("compute_latencies") && full_text.contains("GraphEngine"),
        "explicit view=content must deliver tail symbols in 1 shot"
    );

    // C) Cold symbol search for macro-generated `TrackId` never returns a silent `0 of 0`.
    let macro_search = hub
        .dispatch("search", json!({ "query": "TrackId", "kind": "symbol" }))
        .await;
    assert_eq!(macro_search.status, "ok");
    assert!(macro_search.degraded, "cold macro search must be marked degraded");
    let data = macro_search.data.as_ref().unwrap();
    assert_eq!(data["macroBlind"], json!(true));
    let macro_hits = data["macroTextHits"]
        .as_array()
        .expect("macroTextHits must surface macro invocation site");
    assert!(
        macro_hits
            .iter()
            .any(|h| h["file"] == "src/lib.rs" && h["line"] == 6 && h["inMacro"] == true),
        "expected src/lib.rs:6 [macro] hit, got: {macro_hits:?}"
    );
    let rendered_search = semantic::format::render_compact("search", &macro_search);
    assert!(
        rendered_search.contains("MACRO / TEXT CANDIDATES") && rendered_search.contains("src/lib.rs:6 [macro]"),
        "rendered cold search must expose macro candidate:\n{rendered_search}"
    );

    // D) MCP inline feedback hint appears ONLY on error / degraded responses, never on clean calls,
    //    and server instructions do not discourage feedback with "auto-logged".
    assert!(
        !semantic::mcp::SERVER_INSTRUCTIONS.contains("auto-logged"),
        "instructions must not say auto-logged: {}",
        semantic::mcp::SERVER_INSTRUCTIONS
    );

    let err_rpc = handle_tool_call_with_cache(
        &hub,
        None,
        json!(1),
        json!({ "name": "read", "arguments": { "target": "src/does_not_exist.rs" } }),
    )
    .await;
    let err_text = err_rpc["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        err_text.contains("If you work around this, note why: workspace(action=\"feedback\""),
        "error response must include inline feedback prompt: {err_text}"
    );

    let deg_rpc = handle_tool_call_with_cache(
        &hub,
        None,
        json!(2),
        json!({ "name": "search", "arguments": { "query": "TrackId", "kind": "symbol" } }),
    )
    .await;
    let deg_text = deg_rpc["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        deg_text.contains("If you work around this, note why: workspace(action=\"feedback\""),
        "degraded response must include inline feedback prompt: {deg_text}"
    );

    let ok_rpc = handle_tool_call_with_cache(
        &hub,
        None,
        json!(3),
        json!({ "name": "read", "arguments": { "target": "src/lib.rs:1-3" } }),
    )
    .await;
    let ok_text = ok_rpc["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        !ok_text.contains("If you work around this"),
        "clean response must not append feedback noise: {ok_text}"
    );

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn wave10_explicit_large_ranges_content_800_map_and_text_pipe_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"large_range_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();

    // 920-line file (~34 bytes/line => 800 lines ~ 28 KB < 44 KB) with a distinct symbol right past line 800.
    let mut huge = String::from("pub fn early_symbol_001() -> usize { 1 }\n");
    for i in 2..=804 {
        huge.push_str(&format!("pub fn row_{i:04}() -> usize {{ {i} }}\n"));
    }
    huge.push_str("pub fn tail_symbol_805() -> usize {\n    805\n}\n");
    for i in 808..=920 {
        huge.push_str(&format!("pub fn after_{i:04}() -> usize {{ {i} }}\n"));
    }
    fs::write(root.join("src/lib.rs"), &huge).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. All 3 explicit large range forms (`startLine`/`endLine` with view="range", without view, and `file:1-700`)
    //    must deliver all 700 lines (~25 KB) instead of truncating at ~183 lines / 8.5 KB!
    for (label, params) in [
        (
            "view=range + startLine/endLine",
            json!({ "target": "src/lib.rs", "view": "range", "startLine": 1, "endLine": 700 }),
        ),
        (
            "no view + startLine/endLine",
            json!({ "target": "src/lib.rs", "startLine": 1, "endLine": 700 }),
        ),
        (
            "target file:1-700",
            json!({ "target": "src/lib.rs:1-700" }),
        ),
    ] {
        let res = hub.dispatch("read", params).await;
        assert_eq!(res.status, "ok", "[{label}] failed: {}", res.summary);
        let data = res.data.as_ref().unwrap();
        assert_eq!(data["endLine"], json!(700), "[{label}] must reach line 700, got: {}", res.summary);
        assert_eq!(data["truncated"], json!(false), "[{label}] must not truncate at 8.5 KB");
        let rendered = semantic::format::render_compact("read", &res);
        assert!(
            rendered.len() > 15_000,
            "[{label}] expected >15 KB output, got {} bytes",
            rendered.len()
        );
    }

    // 2. `view="content"` on a 920-line file stops at line 800 AND emits nextStartLine=801 + UNREAD SYMBOLS!
    let content_res = hub
        .dispatch("read", json!({ "target": "src/lib.rs", "view": "content" }))
        .await;
    assert_eq!(content_res.status, "ok");
    let cdata = content_res.data.as_ref().unwrap();
    assert_eq!(cdata["endLine"], json!(800));
    assert_eq!(cdata["truncated"], json!(true));
    assert_eq!(cdata["nextStartLine"], json!(801));
    assert!(cdata["totalLines"].as_u64().unwrap_or(0) >= 920);
    let rendered_content = semantic::format::render_compact("read", &content_res);
    assert!(
        rendered_content.contains("startLine=801")
            && rendered_content.contains("UNREAD SYMBOLS")
            && rendered_content.contains("tail_symbol_805"),
        "view=content cut at 800 lines must emit continuation hint + UNREAD SYMBOLS:\n{}",
        &rendered_content[rendered_content.len().saturating_sub(800)..]
    );

    // 3. `search(kind="text", query="tail_symbol_805|early_symbol_001")` auto-retries as regex instead of returning 0 of 0!
    let pipe_res = hub
        .dispatch(
            "search",
            json!({ "query": "tail_symbol_805|early_symbol_001", "kind": "text" }),
        )
        .await;
    assert_eq!(pipe_res.status, "ok");
    let pdata = pipe_res.data.as_ref().unwrap();
    assert_eq!(pdata["regexFallback"], json!(true), "expected regexFallback=true: {pdata:?}");
    assert!(
        pdata["total"].as_u64().unwrap_or(0) >= 2,
        "expected >=2 hits from pipe fallback, got: {pdata:?}"
    );
    assert!(
        pipe_res.summary.contains("kind=\"regex\"") && pipe_res.summary.contains("'|'"),
        "summary must explain regex fallback: {}",
        pipe_res.summary
    );

    hub.shutdown().await;
}
