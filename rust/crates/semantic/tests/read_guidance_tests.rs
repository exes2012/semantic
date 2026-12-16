use std::fs;
use std::path::Path;

use semantic::client_budget::current_budget;
use semantic::hub::Hub;
use semantic::investigate::views::{index_refresh_count, refresh_workspace_index};
use semantic::mcp::handle_tool_call_with_cache;
use semantic::session_cache::SessionWorkingSet;
use serde_json::{json, Value};

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvResetGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvResetGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, val);
        Self { key, prev }
    }
}

impl Drop for EnvResetGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.prev {
            std::env::set_var(self.key, p);
        } else {
            std::env::remove_var(self.key);
        }
    }
}

fn create_guidance_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("Views")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"guidance_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("settings.json"),
        "{\n  \"retry_limit\": 5,\n  \"batch_window_ms\": 250,\n  \"strict_mode\": true\n}\n",
    )
    .unwrap();

    // >240-line Rust file (>11 KB total so view="content" exceeds the 10240-byte Antigravity spill threshold).
    let mut big = String::from(
        "use std::collections::HashMap;\n\n\
         pub struct Engine {\n    pub limit: usize,\n}\n\n\
         impl Engine {\n    pub fn process_items(&self, cfg: &HashMap<String, i32>) -> usize {\n\
             let _a = cfg.get(\"retry_limit\");\n\
             let _b = cfg.get(\"batch_window_ms\");\n\
             self.limit + 1\n    }\n}\n\n",
    );
    big.push_str("pub fn parse_header_block(input: &str) -> usize {\n");
    for i in 0..55 {
        big.push_str(&format!(
            "    let _header_step_{i:02}_accumulator = input.len() + {i} * 3 + 17;\n"
        ));
    }
    big.push_str("    input.len()\n}\n\n");

    big.push_str("pub fn validate_middle_stage(val: usize) -> usize {\n");
    for i in 0..65 {
        big.push_str(&format!(
            "    let _middle_validation_{i:02}_state = val + {i} * 5 + 29;\n"
        ));
    }
    big.push_str("    val * 2\n}\n\n");

    big.push_str("pub fn finalize_tail_stage(val: usize) -> usize {\n");
    for i in 0..65 {
        big.push_str(&format!(
            "    let _final_tail_{i:02}_output = val + {i} * 7 + 41;\n"
        ));
    }
    big.push_str("    val + 3\n}\n\n");

    for idx in 1..=20 {
        big.push_str(&format!(
            "pub fn helper_num_{idx:02}(x: usize) -> usize {{\n    x + {idx}\n}}\n"
        ));
    }
    assert!(
        big.lines().count() > 210 && big.len() > 11_000,
        "fixture src/big.rs must be >200 lines and >11 KB (lines={}, bytes={})",
        big.lines().count(),
        big.len()
    );
    fs::write(root.join("src/big.rs"), &big).unwrap();

    // Small Rust file (<200 lines)
    let mut small = String::from("pub fn tiny_alpha(x: i32) -> i32 {\n    x + 1\n}\n\n");
    for i in 1..=30 {
        small.push_str(&format!("pub fn tiny_item_{i:02}() -> i32 {{ {i} }}\n"));
    }
    assert!(small.lines().count() < 200);
    fs::write(root.join("src/small.rs"), &small).unwrap();

    fs::write(
        root.join("src/lib.rs"),
        "pub mod big;\npub mod small;\npub mod caller;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/caller.rs"),
        "use std::collections::HashMap;\n\
         use crate::big::{Engine, parse_header_block, validate_middle_stage};\n\n\
         pub fn run_entry(e: &Engine, cfg: &HashMap<String, i32>) -> usize {\n\
             let a = e.process_items(cfg);\n\
             let b = parse_header_block(\"demo\");\n\
             validate_middle_stage(a + b)\n\
         }\n\n\
         pub fn secondary_entry() -> usize {\n\
             parse_header_block(\"other\")\n\
         }\n",
    )
    .unwrap();

    // Non-code >200-line files (>11 KB)
    let mut md = String::from("# Notes\n");
    let mut cshtml = String::from("@page\n<div>\n");
    for i in 1..=260 {
        md.push_str(&format!(
            "Line {i:03}: documentation detail padding so content exceeds spill limit\n"
        ));
        cshtml.push_str(&format!(
            "  <p>Row {i:03}: template detail padding so content exceeds spill</p>\n"
        ));
    }
    cshtml.push_str("</div>\n");
    fs::write(root.join("NOTES.md"), &md).unwrap();
    fs::write(root.join("Views/Home.cshtml"), &cshtml).unwrap();
}

async fn call_read(
    hub: &Hub,
    cache: &SessionWorkingSet,
    id: u64,
    args: Value,
) -> (Value, String) {
    let resp = handle_tool_call_with_cache(
        hub,
        Some(cache),
        json!(id),
        json!({ "name": "read", "arguments": args }),
    )
    .await;
    assert_eq!(resp["result"]["isError"], false, "read failed: {resp}");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    (resp, text)
}

#[tokio::test]
async fn narrow_reads_have_no_passport_spilled_content_has_passport_and_third_has_paging() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_guidance_fixture(root);

    refresh_workspace_index(root).await.unwrap();
    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    // 1. First narrow read of a >200-line file MUST have NO PASSPORT and NO PAGING.
    let (_, t1) = call_read(
        &hub,
        &cache,
        1,
        json!({ "target": "src/big.rs:1-40", "view": "range", "session": "s1" }),
    )
    .await;
    assert!(
        !t1.contains("PASSPORT ") && !t1.contains("PAGING:"),
        "first narrow read must have no PASSPORT or PAGING:\n{t1}"
    );

    // 2. Second narrow read -> NO PASSPORT, NO PAGING.
    let (_, t2) = call_read(
        &hub,
        &cache,
        2,
        json!({ "target": "src/big.rs:41-80", "view": "range", "session": "s1" }),
    )
    .await;
    assert!(
        !t2.contains("PASSPORT ") && !t2.contains("PAGING:"),
        "second narrow read must have no PASSPORT or PAGING:\n{t2}"
    );

    // 3. Third raw read -> HAS PAGING <= 1000 UTF-8 bytes and total response <= min(inline_read, 9000) bytes.
    let (_, t3) = call_read(
        &hub,
        &cache,
        3,
        json!({ "target": "src/big.rs:81-130", "view": "range", "session": "s1" }),
    )
    .await;
    assert!(!t3.contains("PASSPORT "), "3rd range read must not emit PASSPORT:\n{t3}");
    let paging_line = t3
        .lines()
        .find(|l| l.starts_with("PAGING: 3rd raw read of src/big.rs."))
        .expect("3rd raw read must emit PAGING");
    assert!(
        paging_line.len() <= 1_000,
        "PAGING exceeded 1000 UTF-8 bytes ({}): {paging_line}",
        paging_line.len()
    );
    let paging_cap = current_budget().inline_read.min(9_000);
    assert!(
        t3.len() <= paging_cap,
        "3rd raw read response exceeded min(inline_read, 9000) = {paging_cap}: {} bytes",
        t3.len()
    );
    assert!(
        paging_line.contains("validate_middle_stage")
            && paging_line.contains("view=\"body\"")
            && paging_line.contains("refactor(edit, target=\"src/big.rs::"),
        "PAGING missing nearest symbol or guidance actions:\n{paging_line}"
    );
    println!("SAMPLE_PAGING: {paging_line}");

    // 4. Content read that exceeds the spill threshold (>10240 bytes) HAS PASSPORT at top (even after narrow reads!).
    let (_, spilled_t) = call_read(
        &hub,
        &cache,
        4,
        json!({ "target": "src/big.rs", "view": "content", "session": "s1" }),
    )
    .await;
    assert!(
        spilled_t.len() > 10_240,
        "test fixture content read must exceed 10240 bytes, got {}",
        spilled_t.len()
    );
    let passport_line = spilled_t
        .lines()
        .find(|l| l.starts_with("PASSPORT src/big.rs "))
        .expect("spilled content read of >200-line file must include PASSPORT");
    assert!(
        passport_line.len() <= 700,
        "PASSPORT exceeded 700 UTF-8 bytes ({}): {passport_line}",
        passport_line.len()
    );
    assert!(
        passport_line.contains("defs ")
            && passport_line.contains("top:")
            && passport_line.contains("entry points:")
            && passport_line.contains("parse_header_block(")
            && passport_line.contains("config keys:")
            && passport_line.contains("retry_limit"),
        "PASSPORT missing expected sections:\n{passport_line}"
    );
    println!("SAMPLE_PASSPORT: {passport_line}");

    // 5. Repeat spilled read in same session does NOT duplicate PASSPORT.
    let (_, spilled_again) = call_read(
        &hub,
        &cache,
        5,
        json!({ "target": "src/big.rs", "view": "content", "force": true, "session": "s1" }),
    )
    .await;
    assert!(
        !spilled_again.contains("PASSPORT "),
        "repeat spilled read in same session must not duplicate PASSPORT:\n{spilled_again}"
    );

    // 6. view="outline" emits entry points and config keys in the outline header within outline budget.
    let (_, outline_t) = call_read(
        &hub,
        &cache,
        6,
        json!({ "target": "src/big.rs", "view": "outline", "session": "s1" }),
    )
    .await;
    assert!(
        outline_t.contains("entry points: parse_header_block(2)")
            && outline_t.contains("config keys: retry_limit, batch_window_ms")
            && !outline_t.contains("PASSPORT "),
        "outline must include entry points and config keys lines (without PASSPORT):\n{outline_t}"
    );
    assert!(
        outline_t.len() <= current_budget().outline,
        "outline exceeded outline budget ({}): {}",
        current_budget().outline,
        outline_t.len()
    );
    let outline_preview: String = outline_t.lines().take(4).collect::<Vec<_>>().join("\n");
    println!("SAMPLE_OUTLINE:\n{outline_preview}");

    hub.shutdown().await;
}

#[tokio::test]
async fn paging_reserve_near_budget_skip_and_utf8_byte_caps_work() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_guidance_fixture(root);

    // Wide >200-line Rust file with multi-byte UTF-8 comments (Cyrillic: 2 bytes/char!) so UTF-8 bytes > chars.
    let mut wide = String::new();
    for i in 1..=220 {
        wide.push_str(&format!(
            "pub fn wide_worker_{i:03}(arg_alpha: usize, arg_beta: usize) -> usize {{ /* Проверка байтов */ arg_alpha + arg_beta + {i} }}\n"
        ));
    }
    fs::write(root.join("src/wide.rs"), &wide).unwrap();

    // Near-budget file: 180 lines totaling ~8.6 KB (fits below 9000 bytes, leaving no room for PAGING).
    let mut near = String::new();
    for i in 1..=180 {
        near.push_str(&format!(
            "pub fn nf_{i:03}(x: usize) -> usize {{ x + {i:03} }}\n"
        ));
    }
    fs::write(root.join("src/near.rs"), &near).unwrap();

    refresh_workspace_index(root).await.unwrap();
    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();
    let paging_cap = current_budget().inline_read.min(9_000);

    // 1. Wide truncated 3rd raw read reserves PAGING space up front and stays <= min(inline_read, 9000) UTF-8 bytes.
    let (_, w1) = call_read(
        &hub,
        &cache,
        1,
        json!({ "target": "src/wide.rs:1-160", "view": "range", "session": "wide-s" }),
    )
    .await;
    assert!(
        !w1.contains("PASSPORT "),
        "normal truncated inline read (<= spill threshold) must NOT emit PASSPORT:\n{w1}"
    );
    let _ = call_read(
        &hub,
        &cache,
        2,
        json!({ "target": "src/wide.rs:1-120", "view": "range", "session": "wide-s" }),
    )
    .await;
    let (_, w3) = call_read(
        &hub,
        &cache,
        3,
        json!({ "target": "src/wide.rs:121-220", "view": "range", "session": "wide-s" }),
    )
    .await;
    assert!(
        w3.len() <= paging_cap,
        "3rd wide UTF-8 read exceeded {paging_cap} bytes: {} bytes ({} chars)",
        w3.len(),
        w3.chars().count()
    );
    assert!(
        w3.contains("PAGING: 3rd raw read of src/wide.rs."),
        "3rd wide read must fit PAGING via up-front reserve:\n{w3}"
    );

    // 2. Near-budget range read (~8.6 KB): 3rd read MUST skip PAGING if appending it would cross 9000 UTF-8 bytes!
    let _ = call_read(
        &hub,
        &cache,
        4,
        json!({ "target": "src/near.rs:1-40", "view": "range", "session": "near-s" }),
    )
    .await;
    let _ = call_read(
        &hub,
        &cache,
        5,
        json!({ "target": "src/near.rs:41-80", "view": "range", "session": "near-s" }),
    )
    .await;
    let (_, near3) = call_read(
        &hub,
        &cache,
        6,
        json!({ "target": "src/near.rs:1-180", "view": "range", "session": "near-s" }),
    )
    .await;
    assert!(
        near3.len() > 8_500 && near3.len() <= 9_000,
        "fixture near.rs:1-180 must be ~8.6-8.9 KB, got {} bytes",
        near3.len()
    );
    assert!(
        !near3.contains("PAGING:"),
        "near-budget (~8.6 KB) range read must skip PAGING instead of crossing 9000 bytes:\n{near3}"
    );
    // Explicit budget=8800 near-budget range read (~8.6 KB) must also skip PAGING.
    let (_, near_explicit) = call_read(
        &hub,
        &cache,
        61,
        json!({ "target": "src/near.rs:1-175", "view": "range", "budget": 8800, "session": "near-s" }),
    )
    .await;
    assert!(
        near_explicit.len() > 8_400 && near_explicit.len() <= 9_000 && !near_explicit.contains("PAGING:"),
        "near-budget explicit range read must skip PAGING (len={}):\n{near_explicit}",
        near_explicit.len()
    );

    // 3. Tiny explicit budget with no room skips PAGING.
    for (id, rng) in [(7u64, "1-20"), (8, "21-40"), (9, "41-60")] {
        let (_, tight) = call_read(
            &hub,
            &cache,
            id,
            json!({ "target": format!("src/wide.rs:{rng}"), "view": "range", "budget": 500, "session": "tight-s" }),
        )
        .await;
        assert!(!tight.contains("PAGING:") && !tight.contains("PASSPORT "));
    }

    hub.shutdown().await;
}

#[tokio::test]
async fn cold_index_non_code_batch_json_env_opt_out_and_polyglot_outlines_work() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_guidance_fixture(root);

    // C# and TS files for outline entry points check
    fs::create_dir_all(root.join("dotnet")).unwrap();
    fs::write(root.join("dotnet/App.csproj"), "<Project Sdk=\"Microsoft.NET.Sdk\" />\n").unwrap();
    fs::write(
        root.join("dotnet/BillingService.cs"),
        "namespace Demo;\npublic class BillingService {\n    public int ComputeTotal(int x) => x + 1;\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("dotnet/Runner.cs"),
        "namespace Demo;\npublic class Runner {\n    public int Go(BillingService s) => s.ComputeTotal(5);\n}\n",
    )
    .unwrap();

    fs::create_dir_all(root.join("web/src")).unwrap();
    fs::write(root.join("web/package.json"), "{\"name\":\"web\"}\n").unwrap();
    fs::write(root.join("web/tsconfig.json"), "{}\n").unwrap();
    fs::write(
        root.join("web/src/billing.ts"),
        "export function computePrice(qty: number): number { return qty * 2; }\n",
    )
    .unwrap();
    fs::write(
        root.join("web/src/main.ts"),
        "import { computePrice } from './billing';\nexport function run() { return computePrice(3); }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    // 1. Cold FactIndex: first spilled content read skips PASSPORT and never blocks synchronously,
    //    while kicking off non-blocking background FactIndex warm-up.
    let before = index_refresh_count(root);
    let (_, cold_content) = call_read(
        &hub,
        &cache,
        1,
        json!({ "target": "src/big.rs", "view": "content", "session": "cold" }),
    )
    .await;
    assert!(!cold_content.contains("PASSPORT "), "first cold content read must not block or emit PASSPORT:\n{cold_content}");

    // Poll up to 10s for background warm-up to finish (no manual refresh_workspace_index call).
    let mut warmed_outline = String::new();
    for _ in 0..200 {
        let (_, outline_try) = call_read(
            &hub,
            &cache,
            2,
            json!({ "target": "src/big.rs", "view": "outline", "force": true, "session": "cold" }),
        )
        .await;
        if outline_try.contains("entry points:") {
            warmed_outline = outline_try;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        index_refresh_count(root) > before && warmed_outline.contains("entry points:"),
        "background FactIndex warm-up must populate outline entry points within 10s (refreshes={}):\n{warmed_outline}",
        index_refresh_count(root)
    );

    // 2. C# and TS outlines get entry points line too.
    let (_, cs_out) = call_read(
        &hub,
        &cache,
        3,
        json!({ "target": "dotnet/BillingService.cs", "view": "outline", "session": "poly" }),
    )
    .await;
    let (_, ts_out) = call_read(
        &hub,
        &cache,
        4,
        json!({ "target": "web/src/billing.ts", "view": "outline", "session": "poly" }),
    )
    .await;
    assert!(cs_out.contains("entry points:") && cs_out.contains("ComputeTotal("), "{cs_out}");
    assert!(ts_out.contains("entry points:") && ts_out.contains("computePrice("), "{ts_out}");

    // 3. Non-code >200-line spilled files never emit PASSPORT or PAGING.
    for (file, sess) in [("NOTES.md", "md-s"), ("Views/Home.cshtml", "cs-s")] {
        let (_, sp) = call_read(
            &hub,
            &cache,
            10,
            json!({ "target": file, "view": "content", "session": sess }),
        )
        .await;
        assert!(!sp.contains("PASSPORT ") && !sp.contains("PAGING:"), "{sp}");
    }

    // 4. Batch read of 3 narrow slices has NO PASSPORT, emits ONE PAGING <= batch budget & <= 9000 bytes.
    let (_, batch_txt) = call_read(
        &hub,
        &cache,
        20,
        json!({
            "targets": ["src/big.rs:1-20", "src/big.rs:21-40", "src/big.rs:41-65"],
            "view": "range",
            "session": "batch-s"
        }),
    )
    .await;
    assert!(!batch_txt.contains("PASSPORT "), "narrow batch must not emit PASSPORT:\n{batch_txt}");
    assert_eq!(
        batch_txt.matches("PAGING: 3rd raw read of src/big.rs.").count(),
        1,
        "batch 3rd raw read must emit ONE PAGING block:\n{batch_txt}"
    );
    assert!(batch_txt.len() <= current_budget().batch_read.min(9_000));

    // 5. format=json never emits guidance in data payload (spilled content, outline, and 3rd range).
    let (_, json_spilled) = call_read(
        &hub,
        &cache,
        30,
        json!({ "target": "src/big.rs", "view": "content", "format": "json", "session": "json-s" }),
    )
    .await;
    let (_, json_outline) = call_read(
        &hub,
        &cache,
        31,
        json!({ "target": "src/big.rs", "view": "outline", "format": "json", "session": "json-s" }),
    )
    .await;
    for raw_json in [json_spilled, json_outline] {
        let parsed: Value = serde_json::from_str(&raw_json).unwrap();
        let data_str = parsed["data"].to_string();
        assert!(
            !data_str.contains("PASSPORT")
                && !data_str.contains("PAGING:")
                && !data_str.contains("_readGuidance"),
            "format=json data must never contain guidance:\n{data_str}"
        );
    }

    // 6. Env opt-out SEMANTIC_READ_GUIDANCE=0 disables PASSPORT, outline extras, and PAGING.
    {
        let _env = EnvResetGuard::set("SEMANTIC_READ_GUIDANCE", "0");
        let (_, opt_content) = call_read(
            &hub,
            &cache,
            40,
            json!({ "target": "src/big.rs", "view": "content", "session": "opt-s" }),
        )
        .await;
        let (_, opt_outline) = call_read(
            &hub,
            &cache,
            41,
            json!({ "target": "src/big.rs", "view": "outline", "session": "opt-s" }),
        )
        .await;
        let _ = call_read(
            &hub,
            &cache,
            42,
            json!({ "target": "src/big.rs:1-20", "view": "range", "session": "opt-s" }),
        )
        .await;
        let (_, opt_3rd) = call_read(
            &hub,
            &cache,
            43,
            json!({ "target": "src/big.rs:21-40", "view": "range", "session": "opt-s" }),
        )
        .await;
        assert!(
            !opt_content.contains("PASSPORT ")
                && !opt_outline.contains("entry points:")
                && !opt_3rd.contains("PAGING:"),
            "SEMANTIC_READ_GUIDANCE=0 must disable all guidance"
        );
    }

    // 7. Bounded LRU 512 check.
    let lru_cache = SessionWorkingSet::new();
    for i in 0..520 {
        let (first, count) =
            lru_cache.record_file_guidance("s", "ws", &format!("src/f{i}.rs"), true, true);
        assert!(first && count == 1);
    }
    assert_eq!(lru_cache.peek_file_guidance("s", "ws", "src/f0.rs"), (false, 0));
    assert_eq!(lru_cache.peek_file_guidance("s", "ws", "src/f519.rs"), (true, 1));

    hub.shutdown().await;
}

#[tokio::test]
async fn background_fact_index_warmup_is_single_flight_and_triggered_by_read_or_search() {
    let _guard = ENV_LOCK.lock().await;

    // 1. Reading only a non-code file must NOT trigger FactIndex build.
    let dir_non_code = tempfile::tempdir().unwrap();
    create_guidance_fixture(dir_non_code.path());
    let hub_nc = Hub::discover(Some(dir_non_code.path()), None).unwrap();
    let cache_nc = SessionWorkingSet::new();
    let _ = call_read(
        &hub_nc,
        &cache_nc,
        1,
        json!({ "target": "NOTES.md", "view": "range", "startLine": 1, "endLine": 10, "session": "nc" }),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(index_refresh_count(dir_non_code.path()), 0);
    hub_nc.shutdown().await;

    // 2. Concurrent first reads on a fresh workspace -> single-flight build (refresh_count == 1)
    //    and polling outline within 10s returns `entry points:`.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_guidance_fixture(root);
    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    let (_, first_read) = call_read(
        &hub,
        &cache,
        10,
        json!({ "target": "src/caller.rs", "view": "content", "session": "w1" }),
    )
    .await;
    assert!(first_read.contains("run_entry"));
    let _ = tokio::join!(
        call_read(&hub, &cache, 11, json!({ "target": "src/small.rs", "view": "content", "session": "w2" })),
        call_read(&hub, &cache, 12, json!({ "target": "src/big.rs:1-15", "view": "range", "session": "w3" })),
    );

    let mut outline_with_entries = String::new();
    for _ in 0..200 {
        let (_, txt) = call_read(
            &hub,
            &cache,
            13,
            json!({ "target": "src/big.rs", "view": "outline", "force": true, "session": "w1" }),
        )
        .await;
        if txt.contains("entry points:") {
            outline_with_entries = txt;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        outline_with_entries.contains("entry points: parse_header_block(2)"),
        "expected entry points after warm-up:\n{outline_with_entries}"
    );
    assert_eq!(
        index_refresh_count(root),
        1,
        "background warm-up must be single-flight (refresh_count == 1)"
    );
    hub.shutdown().await;

    // 3. First search on a fresh workspace also starts background warm-up.
    let dir_s = tempfile::tempdir().unwrap();
    let root_s = dir_s.path();
    create_guidance_fixture(root_s);
    let hub_s = Hub::discover(Some(root_s), None).unwrap();
    let cache_s = SessionWorkingSet::new();
    let s_resp = handle_tool_call_with_cache(
        &hub_s,
        Some(&cache_s),
        json!(20),
        json!({ "name": "search", "arguments": { "query": "parse_header_block", "kind": "symbol" } }),
    )
    .await;
    assert_eq!(s_resp["result"]["isError"], false, "search failed: {s_resp}");

    let mut search_warmed_outline = String::new();
    for _ in 0..200 {
        let (_, txt) = call_read(
            &hub_s,
            &cache_s,
            21,
            json!({ "target": "src/big.rs", "view": "outline", "force": true, "session": "s-warm" }),
        )
        .await;
        if txt.contains("entry points:") {
            search_warmed_outline = txt;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        search_warmed_outline.contains("entry points:"),
        "expected entry points after first search warm-up:\n{search_warmed_outline}"
    );
    hub_s.shutdown().await;
}
