use std::fs;
use std::path::Path;

use semantic::client_budget::current_budget;
use semantic::format::render_compact;
use semantic::hub::Hub;
use serde_json::{json, Value};
use tempfile::tempdir;
use tokio::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct EnvReset(&'static str, Option<String>);

impl EnvReset {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: serialized via ENV_LOCK across tests in this test binary.
        unsafe { std::env::set_var(key, val) };
        Self(key, prev)
    }
}

impl Drop for EnvReset {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => unsafe { std::env::set_var(self.0, v) },
            None => unsafe { std::env::remove_var(self.0) },
        }
    }
}

fn write_rust_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"auto_body_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let mut lib = String::from(
        "pub fn short_calc(a: i32, b: i32) -> i32 {\n    let sum = a + b;\n    sum * 2\n}\n\n",
    );
    lib.push_str("pub fn long_calc(mut acc: i32) -> i32 {\n");
    for i in 1..=28 {
        lib.push_str(&format!("    acc += {i};\n"));
    }
    lib.push_str("    acc\n}\n\n");

    // 5 short functions for max-3-bodies cap.
    for idx in 1..=5 {
        lib.push_str(&format!(
            "pub fn mini_op_{idx}(x: i32) -> i32 {{\n    x + {idx}\n}}\n\n"
        ));
    }

    // 4 short (~22 line) wide functions exceeding 9000 UTF-8 bytes when all 3 bodies are included.
    let pad = "a".repeat(220);
    for idx in 1..=4 {
        lib.push_str(&format!("pub fn wide_short_{idx}() -> usize {{\n"));
        for line in 1..=18 {
            lib.push_str(&format!("    let _s{line} = \"{pad}\";\n"));
        }
        lib.push_str(&format!("    {idx}\n}}\n\n"));
    }

    fs::write(root.join("src/lib.rs"), lib).unwrap();
}

fn items_array(res: &semantic::types::AgentResult) -> &[Value] {
    res.data
        .as_ref()
        .and_then(|d| d.get("items"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

#[tokio::test]
async fn search_attaches_bodies_for_short_fns_omits_long_and_caps_at_3_or_9000_bytes() {
    rust_backend::scope_test_disable_ra(true, async {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    write_rust_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Short fn (4 lines <= 25) gets body attached automatically.
    let short_res = hub
        .dispatch("search", json!({ "query": "short_calc", "kind": "symbol" }))
        .await;
    assert_eq!(short_res.status, "ok", "{}", short_res.summary);
    let short_items = items_array(&short_res);
    let short_hit = short_items
        .iter()
        .find(|it| it.get("name").and_then(Value::as_str) == Some("short_calc"))
        .expect("short_calc hit missing");
    let snip = short_hit
        .get("snippet")
        .and_then(Value::as_str)
        .expect("expected auto body snippet on short_calc");
    assert!(snip.contains("let sum = a + b;"), "snippet={snip}");
    let rendered_short = render_compact("search", &short_res);
    assert!(rendered_short.contains("let sum = a + b;"), "compact={rendered_short}");

    // 2. Long fn (> 25 lines) does NOT get auto body.
    let long_res = hub
        .dispatch("search", json!({ "query": "long_calc", "kind": "symbol" }))
        .await;
    assert_eq!(long_res.status, "ok", "{}", long_res.summary);
    let long_hit = items_array(&long_res)
        .iter()
        .find(|it| it.get("name").and_then(Value::as_str) == Some("long_calc"))
        .expect("long_calc hit missing");
    assert!(
        long_hit.get("snippet").is_none(),
        "long fn (>25 lines) should not get auto body: {long_hit:?}"
    );

    // 3. Five short matches -> at most 3 bodies attached.
    let mini_res = hub
        .dispatch("search", json!({ "query": "mini_op_", "kind": "symbol", "limit": 10 }))
        .await;
    assert_eq!(mini_res.status, "ok", "{}", mini_res.summary);
    let mini_items = items_array(&mini_res);
    assert_eq!(mini_items.len(), 5);
    let with_body = mini_items
        .iter()
        .filter(|it| it.get("snippet").is_some())
        .count();
    assert_eq!(with_body, 3, "expected exactly 3 auto bodies, got {with_body}");

    // 4. Wide short hits -> total compact response stays <= 9000 UTF-8 bytes.
    let wide_res = hub
        .dispatch("search", json!({ "query": "wide_short_", "kind": "symbol", "limit": 10 }))
        .await;
    assert_eq!(wide_res.status, "ok", "{}", wide_res.summary);
    let compact_wide = render_compact("search", &wide_res);
    let expected_cap = current_budget().search.min(9000);
    assert!(
        compact_wide.len() <= expected_cap,
        "response exceeded min(budget, 9000)={expected_cap} bytes: {} bytes",
        compact_wide.len()
    );

    // 5. Tight explicit search budget stops even earlier.
    let capped_res = hub
        .dispatch(
            "search",
            json!({ "query": "mini_op_", "kind": "symbol", "limit": 10, "budget": 520 }),
        )
        .await;
    assert_eq!(capped_res.status, "ok");
    let compact_capped = render_compact("search", &capped_res);
    assert!(
        compact_capped.len() <= 520,
        "response exceeded tight search budget 520: {} bytes",
        compact_capped.len()
    );

    // 6. Explicit include disables auto-body enrichment; text/regex/file searches stay untouched.
    let explicit_inc = hub
        .dispatch(
            "search",
            json!({ "query": "short_calc", "kind": "symbol", "include": "signature" }),
        )
        .await;
    assert!(
        items_array(&explicit_inc)
            .iter()
            .all(|it| it.get("snippet").is_none()),
        "explicit include should skip auto-body"
    );

    let text_res = hub
        .dispatch("search", json!({ "query": "short_calc", "kind": "text" }))
        .await;
    assert_eq!(text_res.status, "ok");
    assert!(
        !render_compact("search", &text_res).contains("sum * 2"),
        "text search should not attach full fn bodies"
    );

    let file_res = hub
        .dispatch("search", json!({ "query": "lib.rs", "kind": "file" }))
        .await;
    assert_eq!(file_res.status, "ok");

    hub.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn search_auto_body_respects_env_opt_out_and_works_for_typescript() {
    rust_backend::scope_test_disable_ra(true, async {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("package.json"),
        "{ \"name\": \"ts-auto-body-fx\", \"private\": true, \"devDependencies\": { \"typescript\": \"^5.5.0\" } }\n",
    )
    .unwrap();
    fs::write(
        root.join("tsconfig.json"),
        "{ \"compilerOptions\": { \"target\": \"ES2022\" }, \"include\": [\"src/**/*\"] }\n",
    )
    .unwrap();
    let mut ts = String::from("export function shortTs(n: number): number {\n  return n + 1;\n}\n\n");
    ts.push_str("export function longTs(n: number): number {\n  let x = n;\n");
    for i in 1..=28 {
        ts.push_str(&format!("  x += {i};\n"));
    }
    ts.push_str("  return x;\n}\n");
    fs::write(root.join("src/funcs.ts"), ts).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // TS short fn gets body via endLine populated in ts-backend; long fn does not.
    let ts_res = hub
        .dispatch("search", json!({ "query": "shortTs", "kind": "symbol" }))
        .await;
    assert_eq!(ts_res.status, "ok", "{}", ts_res.summary);
    let ts_hit = items_array(&ts_res)
        .iter()
        .find(|it| it.get("name").and_then(Value::as_str) == Some("shortTs"))
        .expect("shortTs hit missing");
    assert!(
        ts_hit
            .get("snippet")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("return n + 1;")),
        "expected TS short fn auto body: {ts_hit:?}"
    );

    let ts_long = hub
        .dispatch("search", json!({ "query": "longTs", "kind": "symbol" }))
        .await;
    let long_hit = items_array(&ts_long)
        .iter()
        .find(|it| it.get("name").and_then(Value::as_str) == Some("longTs"))
        .expect("longTs hit missing");
    assert!(
        long_hit.get("snippet").is_none(),
        "expected longTs (>25 lines) to omit body: {long_hit:?}"
    );

    // Opt-out via SEMANTIC_SEARCH_AUTO_BODY=0 disables auto body.
    {
        let _guard = ENV_LOCK.lock().await;
        let _reset = EnvReset::set("SEMANTIC_SEARCH_AUTO_BODY", "0");
        let disabled_res = hub
            .dispatch("search", json!({ "query": "shortTs", "kind": "symbol" }))
            .await;
        let hit = items_array(&disabled_res)
            .iter()
            .find(|it| it.get("name").and_then(Value::as_str) == Some("shortTs"))
            .expect("shortTs hit missing with env opt-out");
        assert!(
            hit.get("snippet").is_none(),
            "SEMANTIC_SEARCH_AUTO_BODY=0 should disable auto-body: {hit:?}"
        );
    }

    hub.shutdown().await;
    })
    .await;
}
