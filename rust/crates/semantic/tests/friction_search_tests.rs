use std::fs;
use std::path::Path;

use serde_json::json;

use semantic::format::render_compact;
use semantic::hub::Hub;
use semantic::mcp::{handle_tool_call, tool_schemas};
use semantic::types::AgentResult;

fn create_rust_fixture(root: &Path, pkg_name: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn auto_search_routes_text_regex_keywords_and_wholeword_symbol_fallback() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_fixture(root, "f1_auto_search");
    fs::write(
        root.join("src/lib.rs"),
        r#"pub mod extract_module;

pub const APP_MODE: &str = "partial";
pub const NS_KEY: &str = "BSRA_MCP_NAMESPACE";
pub const NS_KEY_OTHER: &str = "BSRA_MCP_NAMESPACE_EXTRA";

pub fn handle_workspace(flag: bool) -> &'static str {
    // query has spaces marker
    if flag {
        "BSRA_MCP_NAMESPACE"
    } else {
        "partial"
    }
}

pub fn alpha_only() -> i32 { 1 }
pub fn beta_only() -> i32 { 2 }
"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("src/extract_module")).unwrap();
    fs::write(
        root.join("src/extract_module/mod.rs"),
        "pub fn run_extract() -> i32 { 42 }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Declaration keyword + identifier -> symbol search for `handle_workspace`.
    let kw_res = hub
        .dispatch("search", json!({ "query": "fn handle_workspace" }))
        .await;
    assert_eq!(kw_res.status, "ok", "kw search failed: {}", kw_res.summary);
    let kw_data = kw_res.data.as_ref().unwrap();
    assert_eq!(kw_data["kind"], "symbol");
    assert_eq!(kw_data["autoKind"], true);
    assert!(
        kw_res.summary.contains("auto: symbol"),
        "expected auto line in summary: {}",
        kw_res.summary
    );
    let kw_items = kw_data["items"].as_array().unwrap();
    assert!(
        kw_items.iter().any(|it| it["shortName"] == "handle_workspace"),
        "expected handle_workspace symbol hit: {kw_items:?}"
    );

    // 2. Quotes -> auto text search.
    let quote_res = hub
        .dispatch("search", json!({ "query": "\"partial\"" }))
        .await;
    assert_eq!(quote_res.status, "ok");
    let q_data = quote_res.data.as_ref().unwrap();
    assert_eq!(q_data["kind"], "text");
    assert_eq!(q_data["autoKind"], true);
    assert!(quote_res.summary.contains("auto: text"));
    assert!(
        q_data["total"].as_u64().unwrap_or(0) >= 2,
        "expected literal \"partial\" hits: {q_data:?}"
    );

    // 3. Spaces -> auto text search (`auto: text (query has spaces)`).
    let space_res = hub
        .dispatch("search", json!({ "query": "query has spaces" }))
        .await;
    assert_eq!(space_res.status, "ok");
    assert!(
        space_res.summary.contains("auto: text (query has spaces)"),
        "expected explicit spaces reason: {}",
        space_res.summary
    );
    assert_eq!(space_res.data.as_ref().unwrap()["total"], 1);

    // 4. Unescaped `|` -> auto regex search.
    let regex_res = hub
        .dispatch("search", json!({ "query": "alpha_only|beta_only" }))
        .await;
    assert_eq!(regex_res.status, "ok");
    let r_data = regex_res.data.as_ref().unwrap();
    assert_eq!(r_data["kind"], "regex");
    assert_eq!(r_data["autoKind"], true);
    assert!(regex_res.summary.contains("auto: regex"));
    assert!(r_data["total"].as_u64().unwrap_or(0) >= 2);

    // 5. Identifier with 0 symbol hits (even while cold/degraded) -> wholeWord=true text fallback.
    let fb_res = hub
        .dispatch("search", json!({ "query": "BSRA_MCP_NAMESPACE" }))
        .await;
    assert_eq!(fb_res.status, "ok", "fallback failed: {}", fb_res.summary);
    let fb_data = fb_res.data.as_ref().unwrap();
    assert_eq!(fb_data["kind"], "text");
    assert_eq!(fb_data["autoKind"], true);
    assert!(
        fb_res
            .summary
            .contains("No symbol named BSRA_MCP_NAMESPACE in the index; 2 text match(es):"),
        "expected exact fallback header: {}",
        fb_res.summary
    );
    let fb_items = fb_data["items"].as_array().unwrap();
    // DERIVATION: wholeWord=true matches NS_KEY + flag branch (2 lines), NOT BSRA_MCP_NAMESPACE_EXTRA.
    assert_eq!(fb_items.len(), 2, "wholeWord must exclude _EXTRA: {fb_items:?}");
    assert!(
        fb_items
            .iter()
            .all(|it| !it["text"].as_str().unwrap_or("").contains("BSRA_MCP_NAMESPACE_EXTRA"))
    );

    // 5b. Also prove auto wholeWord fallback triggers when symbol index is cold/degraded (first call).
    let cold_fb_hub = Hub::discover(Some(root), None).unwrap();
    let cold_fb = cold_fb_hub
        .dispatch("search", json!({ "query": "BSRA_MCP_NAMESPACE" }))
        .await;
    assert_eq!(cold_fb.status, "ok", "cold fallback failed: {}", cold_fb.summary);
    assert_eq!(cold_fb.data.as_ref().unwrap()["kind"], "text");
    assert_eq!(cold_fb.data.as_ref().unwrap()["autoKind"], true);
    assert!(cold_fb
        .summary
        .contains("No symbol named BSRA_MCP_NAMESPACE in the index; 2 text match(es):"));
    cold_fb_hub.shutdown().await;

    // 6. Explicit kind="symbol" keeps current behaviour + adds hint line on 0 hits (cold & warm).
    let cold_hub = Hub::discover(Some(root), None).unwrap();
    let exp_sym = cold_hub
        .dispatch("search", json!({ "query": "BSRA_MCP_NAMESPACE", "kind": "symbol" }))
        .await;
    assert_eq!(exp_sym.status, "ok");
    assert!(exp_sym.degraded, "first call on cold hub must keep degraded=true");
    assert_eq!(exp_sym.data.as_ref().unwrap()["macroBlind"], true);
    assert!(
        exp_sym.summary.contains("hint:") && exp_sym.summary.contains("kind=\"text\""),
        "expected hint line on explicit 0-hit symbol search: {}",
        exp_sym.summary
    );
    cold_hub.shutdown().await;

    // 7. CLI sync fast-path (`try_dispatch_sync`) applies the same auto classification for text/regex.
    let sync_text = hub
        .try_dispatch_sync("search", &json!({ "query": "query has spaces" }))
        .expect("spaces query must use sync fast-path");
    assert_eq!(sync_text.data.as_ref().unwrap()["kind"], "text");
    assert_eq!(sync_text.data.as_ref().unwrap()["autoKind"], true);
    assert!(sync_text.summary.contains("auto: text (query has spaces)"));

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn batch_search_mixed_kinds_auto_routing_and_schema() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_fixture(root, "f1_batch_mixed");
    fs::write(
        root.join("src/lib.rs"),
        r#"pub fn handle_workspace() -> i32 {
    // "partial" literal
    let tag = "BSRA_MCP_NAMESPACE";
    let _ = tag;
    1
}
pub fn foo_alpha() {}
pub fn foo_beta() {}
"#,
    )
    .unwrap();

    let schemas = tool_schemas();
    let search_schema = schemas
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "search")
        .unwrap();
    let q_schema = &search_schema["inputSchema"]["properties"]["queries"];
    assert_eq!(q_schema["items"]["type"], "string");
    let q_desc = q_schema["description"].as_str().unwrap();
    let item_desc = q_schema["items"]["description"].as_str().unwrap();
    assert!(!q_desc.contains("{query, kind"), "schema description: {q_desc}");
    assert!(!item_desc.contains("{query, kind"), "items description: {item_desc}");
    assert!(q_desc.contains("text:HasExited"), "schema description: {q_desc}");

    let hub = Hub::discover(Some(root), None).unwrap();

    // Mix strings (per-query auto) and `{query, kind?}` objects (including same query with two kinds).
    let res = hub
        .dispatch(
            "search",
            json!({
                "queries": [
                    "fn handle_workspace",
                    "\"partial\"",
                    "foo_alpha|foo_beta",
                    "BSRA_MCP_NAMESPACE",
                    { "query": "handle_workspace", "kind": "symbol" },
                    { "query": "handle_workspace", "kind": "text" }
                ]
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "batch search failed: {}", res.summary);
    let data = res.data.as_ref().unwrap();
    assert_eq!(data["total"], 6);
    assert_eq!(data["succeeded"], 6);
    let items = data["items"].as_array().unwrap();

    assert_eq!(items[0]["data"]["kind"], "symbol");
    assert_eq!(items[0]["data"]["autoKind"], true);
    assert_eq!(items[1]["data"]["kind"], "text");
    assert_eq!(items[1]["data"]["autoKind"], true);
    assert_eq!(items[2]["data"]["kind"], "regex");
    assert_eq!(items[2]["data"]["autoKind"], true);
    assert_eq!(items[3]["data"]["kind"], "text");
    assert_eq!(items[3]["data"]["autoKind"], true);
    assert!(items[3]["summary"]
        .as_str()
        .unwrap()
        .contains("No symbol named BSRA_MCP_NAMESPACE in the index; 1 text match(es):"));
    // Explicit objects keep both symbol & text for the same query string.
    assert!(items[4]["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|it| it["shortName"] == "handle_workspace"));
    assert!(items[5]["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|it| it["text"].is_string()));

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn batch_search_per_query_kind_prefixes_override_top_kind_and_avoid_false_positives() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_fixture(root, "f1_batch_prefixes");
    fs::write(
        root.join("src/lib.rs"),
        r#"// std::fs Type::method C:\path\to\file
pub fn handle_workspace() -> &'static str { "partial" }
pub fn foo_alpha() {}
pub fn foo_beta() {}
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. All 4 prefixes + case-insensitive + single space trim + unprefixed verbatim false-positive checks.
    let res = hub
        .dispatch(
            "search",
            json!({
                "queries": [
                    "symbol:handle_workspace",
                    "TEXT: handle_workspace",
                    "ReGeX:foo_alpha|foo_beta",
                    "FILE:*.rs",
                    "std::fs",
                    "Type::method",
                    r"C:\path\to\file"
                ]
            }),
        )
        .await;
    assert_eq!(res.status, "ok", "prefix batch failed: {}", res.summary);
    let items = res.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(items.len(), 7);
    assert_eq!(items[0]["query"], "handle_workspace");
    assert_eq!(items[0]["kind"], "symbol");
    assert!(items[0]["data"]["items"].as_array().unwrap().iter().any(|it| it["shortName"] == "handle_workspace"));
    assert_eq!(items[1]["query"], "handle_workspace");
    assert_eq!(items[1]["kind"], "text");
    assert!(items[1]["data"]["items"].as_array().unwrap().iter().any(|it| it["text"].is_string()));
    assert_eq!(items[2]["query"], "foo_alpha|foo_beta");
    assert_eq!(items[2]["kind"], "regex");
    assert!(items[2]["data"]["total"].as_u64().unwrap_or(0) >= 2);
    assert_eq!(items[3]["query"], "*.rs");
    assert_eq!(items[3]["kind"], "file");
    assert!(items[3]["data"]["items"].as_array().unwrap().iter().any(|it| it.as_str() == Some("src/lib.rs")));
    assert_eq!(items[4]["query"], "std::fs");
    assert_eq!(items[5]["query"], "Type::method");
    assert_eq!(items[6]["query"], r"C:\path\to\file");

    let compact = render_compact("search", &res);
    assert!(compact.contains("=== [1] handle_workspace [symbol]"), "compact:\n{compact}");
    assert!(compact.contains("=== [2] handle_workspace [text]"), "compact:\n{compact}");
    assert!(compact.contains("=== [3] foo_alpha|foo_beta [regex]"), "compact:\n{compact}");
    assert!(compact.contains("=== [4] *.rs [file]"), "compact:\n{compact}");

    // 2. Per-query prefix wins over top-level `kind`.
    let override_res = hub
        .dispatch(
            "search",
            json!({
                "kind": "text",
                "queries": ["symbol:handle_workspace", "regex:foo_alpha|foo_beta", "partial"]
            }),
        )
        .await;
    assert_eq!(override_res.status, "ok", "override batch failed: {}", override_res.summary);
    let o_items = override_res.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(o_items[0]["kind"], "symbol");
    assert!(o_items[0]["data"]["items"].as_array().unwrap().iter().any(|it| it["shortName"] == "handle_workspace"));
    assert_eq!(o_items[1]["kind"], "regex");
    assert!(o_items[1]["data"]["total"].as_u64().unwrap_or(0) >= 2);
    assert_eq!(o_items[2]["kind"], "text");
    assert!(o_items[2]["data"]["total"].as_u64().unwrap_or(0) >= 1);

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn rust_module_lookup_finds_mod_decls_and_module_files_as_module_kind() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_fixture(root, "f1_modules");
    fs::write(
        root.join("src/lib.rs"),
        "pub mod extract_module;\npub fn refactor_extract_module() {}\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src/extract_module")).unwrap();
    fs::write(
        root.join("src/extract_module/mod.rs"),
        "pub fn inner() -> i32 { 7 }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/orphan_leaf.rs"),
        "pub fn leaf_helper() -> i32 { 9 }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Default symbol search for `extract_module` returns a module hit (no text fallback!).
    let res = hub
        .dispatch("search", json!({ "query": "extract_module" }))
        .await;
    assert_eq!(res.status, "ok");
    let items = res.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        items.iter().any(|it| {
            let k = it["kind"].as_str().unwrap_or("");
            (k == "mod" || k == "module") && it["shortName"] == "extract_module"
        }),
        "expected module hit for extract_module: {items:?}"
    );

    // 2. Querying with symbolKinds=["module"] triggers hub-side lookup of `mod <name>` and `<name>/mod.rs` as `kind="module"`.
    let mod_only = hub
        .dispatch(
            "search",
            json!({
                "query": "extract_module",
                "kind": "symbol",
                "arguments": { "symbolKinds": ["module"] }
            }),
        )
        .await;
    assert_eq!(mod_only.status, "ok");
    let m_items = mod_only.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        m_items
            .iter()
            .any(|it| it["kind"] == "module" && it["file"] == "src/lib.rs" && it["moduleFile"] == "src/extract_module/mod.rs"),
        "expected mod decl with moduleFile: {m_items:?}"
    );
    assert!(
        m_items
            .iter()
            .any(|it| it["kind"] == "module" && it["file"] == "src/extract_module/mod.rs"),
        "expected extract_module/mod.rs file hit: {m_items:?}"
    );

    // 3. Unlisted `<name>.rs` file is still found as a `kind="module"` symbol!
    let leaf = hub
        .dispatch("search", json!({ "query": "orphan_leaf" }))
        .await;
    assert_eq!(leaf.status, "ok");
    assert_eq!(leaf.data.as_ref().unwrap()["kind"], "symbol");
    let l_items = leaf.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert!(
        l_items
            .iter()
            .any(|it| it["kind"] == "module" && it["file"] == "src/orphan_leaf.rs"),
        "expected orphan_leaf.rs as kind=module: {l_items:?}"
    );

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn batch_read_partial_error_status_per_item_degraded_and_degraded_wording() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_fixture(root, "f1_batch_read");
    fs::write(
        root.join("src/lib.rs"),
        "pub struct WarmupTarget {\n    pub count: usize,\n}\n\npub fn helper() -> usize { 1 }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. All-failed batch read -> status == "error" (was previously "ok").
    let all_err = hub
        .dispatch(
            "read",
            json!({ "targets": ["src/nope1.rs", "src/nope2.rs"] }),
        )
        .await;
    assert_eq!(all_err.status, "error", "0/2 batch must be error: {}", all_err.summary);
    assert_eq!(all_err.data.as_ref().unwrap()["succeeded"], 0);
    assert_eq!(all_err.data.as_ref().unwrap()["failed"], 2);

    // 2. Partial batch read (one cold degraded symbol signature + one missing file) -> status == "partial", per-item degraded preserved!
    let partial = hub
        .dispatch(
            "read",
            json!({ "targets": ["WarmupTarget", "src/missing_file.rs"], "view": "signature" }),
        )
        .await;
    assert_eq!(partial.status, "partial", "1/2 batch must be partial: {}", partial.summary);
    assert!(partial.degraded, "first call on cold hub must reflect degraded item");
    let p_items = partial.data.as_ref().unwrap()["items"].as_array().unwrap();
    assert_eq!(p_items[0]["status"], "ok");
    assert_eq!(p_items[0]["degraded"], true);
    assert_eq!(p_items[1]["status"], "error");
    assert_eq!(p_items[1]["degraded"], false);

    // Partial degraded answer keeps `[degraded]` tag in compact output.
    let partial_txt = render_compact("read", &partial);
    assert!(
        partial_txt.starts_with("PARTIAL:") && partial_txt.contains("[degraded]"),
        "partial degraded batch must keep [degraded]:\n{partial_txt}"
    );

    // 3. Non-empty cold symbol search renders `syntax index (rust-analyzer warming, compiler-exact results in ~Ns)` without `[degraded]`.
    let cold_hub1 = Hub::discover(Some(root), None).unwrap();
    let cold_sym = cold_hub1
        .dispatch("search", json!({ "query": "WarmupTarget", "kind": "symbol" }))
        .await;
    assert!(cold_sym.degraded, "first call on cold hub must be degraded");
    let cold_sym_txt = render_compact("search", &cold_sym);
    assert!(
        cold_sym_txt.contains("syntax index (rust-analyzer warming, compiler-exact results in ~15s)")
            && !cold_sym_txt.contains("[degraded]"),
        "non-empty syntax search must not emit bare [degraded]:\n{cold_sym_txt}"
    );
    cold_hub1.shutdown().await;

    // 4. Non-empty cold symbol signature read renders `syntax index (...)` without `[degraded]`.
    let cold_hub2 = Hub::discover(Some(root), None).unwrap();
    let cold_sig = cold_hub2
        .dispatch("read", json!({ "target": "WarmupTarget", "view": "signature" }))
        .await;
    assert!(cold_sig.degraded, "first call on cold hub must be degraded");
    let cold_sig_txt = render_compact("read", &cold_sig);
    assert!(
        cold_sig_txt.contains("syntax index (rust-analyzer warming, compiler-exact results in ~15s)")
            && !cold_sig_txt.contains("[degraded]"),
        "non-empty syntax signature read must not emit bare [degraded]:\n{cold_sig_txt}"
    );
    cold_hub2.shutdown().await;

    // 5. Empty cold symbol search keeps `[degraded]`.
    let cold_hub3 = Hub::discover(Some(root), None).unwrap();
    let empty_sym = cold_hub3
        .dispatch("search", json!({ "query": "DoesNotExistAtAll", "kind": "symbol" }))
        .await;
    assert!(empty_sym.degraded, "first call on cold hub must be degraded");
    let empty_sym_txt = render_compact("search", &empty_sym);
    assert!(
        empty_sym_txt.contains("[degraded]"),
        "empty cold search must keep [degraded]:\n{empty_sym_txt}"
    );
    cold_hub3.shutdown().await;

    // 6. Fake syntax outline result also renders `syntax index (...)` cleanly.
    let fake_outline = AgentResult::ok(
        "Outline of 'src/lib.rs' (5 lines, 5 prod, 1 declaration(s), mode=syntax).",
        json!({ "mode": "syntax", "declarations": [{ "name": "helper", "kind": "fn", "lines": "5-5" }] }),
    )
    .with_degraded(true);
    let out_txt = render_compact("read", &fake_outline);
    assert!(
        out_txt.contains("syntax index (rust-analyzer warming, compiler-exact results in ~15s)")
            && !out_txt.contains("[degraded]"),
        "non-empty syntax outline must render warmup note:\n{out_txt}"
    );

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn hub_read_file_symbol_miss_resolves_single_and_lists_multiple_candidates() {
    rust_backend::scope_test_disable_ra(true, async {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_fixture(root, "f1_file_sym_miss");
    fs::write(
        root.join("src/lib.rs"),
        "pub mod app;\npub mod blob;\npub mod dup1;\npub mod dup2;\n",
    )
    .unwrap();
    fs::write(root.join("src/app.rs"), "pub fn init_app() -> i32 { 1 }\n").unwrap();
    fs::write(
        root.join("src/blob.rs"),
        "pub fn active_blob_store() -> &'static str {\n    \"REAL_BLOB\"\n}\n",
    )
    .unwrap();
    fs::write(root.join("src/dup1.rs"), "pub fn shared_fn() -> i32 { 1 }\n").unwrap();
    fs::write(root.join("src/dup2.rs"), "pub fn shared_fn() -> i32 { 2 }\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // Single candidate via MCP handle_tool_call resolves cleanly with note.
    let single_rpc = handle_tool_call(
        &hub,
        json!(1),
        json!({
            "name": "read",
            "arguments": { "target": "src/app.rs::active_blob_store" }
        }),
    )
    .await;
    assert_eq!(single_rpc["result"]["isError"], false);
    let single_text = single_rpc["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        single_text.contains("active_blob_store is not declared in src/app.rs; using src/blob.rs:1")
            && single_text.contains("REAL_BLOB"),
        "unexpected single miss text:\n{single_text}"
    );

    // Multiple candidates via Hub returns error with path:line candidates.
    let multi = hub
        .dispatch("read", json!({ "target": "src/app.rs::shared_fn" }))
        .await;
    assert_eq!(multi.status, "error");
    assert!(
        multi.summary.contains("shared_fn is not declared in src/app.rs")
            && multi.summary.contains("src/dup1.rs:1")
            && multi.summary.contains("src/dup2.rs:1"),
        "unexpected multi candidate summary: {}",
        multi.summary
    );

    hub.shutdown().await;
    })
    .await;
}
