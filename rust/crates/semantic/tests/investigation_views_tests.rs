use std::fs;
use std::path::Path;

use serde_json::{json, Value};

use semantic::format::render_compact;
use semantic::hub::Hub;
use semantic::mcp::{handle_tool_call_with_cache, tool_schemas};
use semantic::session_cache::SessionWorkingSet;
use semantic::types::AgentResultExt;

fn create_views_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"views_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    fs::write(
        root.join("src/models.rs"),
        r#"pub trait Validatable {
    fn validate(&self) -> bool;
}

#[derive(Debug, Clone)]
pub struct ReadRequest {
    #[serde(rename = "startLine", default)]
    pub start_line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_tag: Option<String>,
    pub unique_flag: bool,
}

#[derive(Debug, Clone)]
pub struct OtherPayload {
    pub shared_tag: Option<String>,
}

impl Validatable for ReadRequest {
    fn validate(&self) -> bool {
        self.unique_flag
    }
}

impl ReadRequest {
    pub fn build_default() -> Self {
        Self {
            start_line: 1,
            shared_tag: Some("ok".to_string()),
            unique_flag: true,
        }
    }

    pub fn touch_self(&mut self) -> Option<String> {
        self.shared_tag = Some("updated".to_string());
        self.shared_tag.clone()
    }
}

impl OtherPayload {
    pub fn own_tag(&mut self) -> Option<String> {
        self.shared_tag = Some("other".to_string());
        self.shared_tag.clone()
    }
}

pub enum JobPhase {
    Queued { priority: u8 },
    Idle,
}

pub struct RequestHolder<'a> {
    pub req: &'a ReadRequest,
}

impl<'a> RequestHolder<'a> {
    pub fn read_via_field(&self) -> bool {
        self.req.unique_flag
    }
}

fn make_untyped() -> OtherPayload {
    OtherPayload { shared_tag: None }
}

pub fn use_types(mut r: ReadRequest, mut o: OtherPayload, h: RequestHolder<'_>, p: JobPhase) -> bool {
    let _built = ReadRequest {
        start_line: 10,
        shared_tag: None,
        unique_flag: false,
    };
    let _other = OtherPayload {
        shared_tag: Some("x".to_string()),
    };
    r.shared_tag = Some("ext_write".to_string());
    let _t1 = r.shared_tag.as_ref();
    let _t2 = o.shared_tag.as_ref();
    let _t3 = r.shared_tag.is_some();
    let _t4 = h.req.shared_tag.as_deref();
    let _u = r.unique_flag;
    let _ambig = &make_untyped().shared_tag;
    let ReadRequest { start_line, .. } = r;
    let _ = start_line;
    let _q = JobPhase::Queued { priority: 2 };
    let _idle = JobPhase::Idle;
    match p {
        JobPhase::Queued { priority } => priority > 0,
        JobPhase::Idle => false,
    }
}

pub struct C1 { pub common_flag: bool }
pub struct C2 { pub common_flag: bool }
pub struct C3 { pub common_flag: bool }
pub struct C4 { pub common_flag: bool }
pub struct C5 { pub common_flag: bool }
pub struct C6 { pub common_flag: bool }
pub struct C7 { pub common_flag: bool }
pub struct C8 { pub common_flag: bool }
pub struct C9 { pub common_flag: bool }

pub struct BigSpec {
    pub f1: u32,
    pub f2: u32,
    pub f3: u32,
    pub f4: u32,
    pub f5: u32,
    pub f6: u32,
    pub f7: u32,
    pub f8: u32,
    pub f9: u32,
    #[serde(default)]
    pub common_flag: bool,
}

impl BigSpec {
    pub fn check(&self) -> bool {
        self.common_flag
    }
}

fn unknown_common_source() -> C1 { C1 { common_flag: false } }

pub fn use_big_spec(big: &BigSpec) -> bool {
    let _a = unknown_common_source().common_flag;
    big.common_flag && big.f1 > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_test_usage() {
        let _r = ReadRequest {
            start_line: 99,
            shared_tag: None,
            unique_flag: false,
        };
    }
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/handlers.rs"),
        r#"use std::collections::HashMap;

pub struct DummyCache;
impl DummyCache {
    pub fn try_hit(&self, _k: &str) -> Option<String> { None }
    pub fn record_read(&self, _k: &str, _v: &str) {}
}

pub struct BatchTaskSet;
impl BatchTaskSet {
    pub fn spawn<F>(&mut self, _fut: F) {}
    pub async fn join_next(&mut self) -> Option<Result<(&'static str, usize), ()>> { None }
}

pub struct HandlerState {
    pub last_line: usize,
    pub mode: String,
}

pub fn shared_helper() {}
pub fn only_a_helper() {}
pub fn only_b_helper() {}

pub fn parse_read_explicit_range(
    map: &HashMap<String, HashMap<String, usize>>,
    state: &mut HandlerState,
    limit: usize,
) -> Option<usize> {
    shared_helper();
    only_a_helper();
    state.last_line = limit;
    let _m = state.mode.len();
    let _top = map.get("topKey");
    if _top.is_none() {
        return None;
    }
    let nested = map
        .get("arguments")
        .and_then(|a| a.get("startLine"))
        .copied();
    let direct = map.get("startLine").and_then(|_| None::<usize>);
    let _ = map.get("sharedKey");
    let _closure = || -> Option<usize> {
        return Some(1);
    };
    let val = nested.or(direct)?;
    Some(val)
}

pub fn parse_read_request(
    map: &HashMap<String, usize>,
    state: &HandlerState,
) -> Option<usize> {
    shared_helper();
    only_b_helper();
    let _m = state.mode.len();
    let _ = map.get("sharedKey");
    map.get("startLine").copied()
}

pub async fn handle_read_batch_demo(
    items: Vec<&'static str>,
    cache: &DummyCache,
    mut set: BatchTaskSet,
    budget: usize,
) -> Vec<(&'static str, &'static str)> {
    for item in items {
        set.spawn(async move {
            if let Some(hit) = cache.try_hit(item) {
                return (item, hit.len());
            }
            cache.record_read(item, "ok");
            (item, 1)
        });
    }

    let mut ordered = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(entry) = joined {
            ordered.push(entry);
        }
    }

    let mut results = Vec::new();
    let mut used = 0usize;
    for (target, size) in ordered {
        if !results.is_empty() && used + size > budget {
            results.push((target, stringify!({ "budgetSkipped": true })));
            continue;
        }
        used += size;
        results.push((target, "ok"));
    }
    results
}

pub fn control_showcase(flag: bool, items: Vec<i32>, st: &mut HandlerState) -> Result<i32, &'static str> {
    let mut acc = 0;
    if flag {
        acc += 1;
    } else if items.is_empty() {
        return Err("empty");
    } else {
        acc += 2;
    }
    loop {
        if acc > 10 {
            break;
        }
        acc += 1;
    }
    for v in items {
        acc += v;
    }
    while acc < 0 {
        acc += 1;
    }
    let _f = |x: i32| x + 1;
    st.last_line = acc as usize;
    let _long = very_verbose_function_name_with_many_characters("first_argument_exceeding_eighty_chars_total_length", 123456);
    let parsed = check_fallible(acc)?;
    if parsed < 0 {
        panic!("negative");
    }
    Ok(parsed)
}

fn very_verbose_function_name_with_many_characters(_s: &str, _n: usize) -> i32 { 0 }

fn check_fallible(v: i32) -> Result<i32, &'static str> {
    Ok(v)
}

struct PipelineStep;
impl PipelineStep {
    fn and_custom(&self, _s: &str) -> &Self { self }
    fn finish_step(&self) -> String { String::new() }
}
fn parse_payload(_s: &str) -> Result<String, &'static str> { Ok(String::new()) }
fn step_one(_s: &str) -> PipelineStep { PipelineStep }

pub fn chain_and_trivial_showcase(
    map: &HashMap<String, String>,
    p: &str,
    opt: Option<&str>,
) -> Result<String, &'static str> {
    let strict = map
        .get("strict")
        .and_then(|s| s.get(..1))
        .unwrap_or("default");
    let parsed = parse_payload(p)
        .map_err(|e| format!("err: {e}"))
        .unwrap_or_default();
    let chained = step_one(p).and_custom(strict).finish_step();
    let _d = opt.as_deref();
    let _r = opt.as_ref();
    let _e = opt.ok_or("missing").ok_or_else(|| "fallback");
    let _msg = format!("{strict}:{parsed}:{chained}");
    let _pb = std::path::PathBuf::from(p).to_string();
    let _s1: Result<(), &str> = Ok(());
    let _s2: Result<(), &str> = Err("nope");
    let checked = check_fallible(
        parsed.len() as i32,
    )?;
    let _ = checked;
    Ok(chained.to_owned())
}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/lib.rs"),
        "pub mod models;\npub mod handlers;\n",
    )
    .unwrap();

    fs::write(
        root.join("cs/BatchRunner.cs"),
        r#"using System;
using System.Collections.Generic;
using System.Threading.Tasks;

namespace Demo;

public interface IBatchRunner
{
    Task<int> RunAsync(List<string> items);
}

public class BatchRunner : IBatchRunner
{
    [System.Text.Json.Serialization.JsonPropertyName("run_count")]
    public int Count { get; set; }

    public async Task<int> RunAsync(List<string> items)
    {
        if (items.Count == 0)
        {
            throw new ArgumentException("empty");
        }
        foreach (var item in items)
        {
            await Task.Run(async () =>
            {
                await ProcessItemAsync(item);
            });
        }
        this.Count = items.Count;
        return this.Count;
    }

    public string ReadOptionA(Dictionary<string, Dictionary<string, string>> cfg)
    {
        if (cfg.TryGetValue("arguments", out var nested) && nested.TryGetValue("startLine", out var v))
        {
            return v;
        }
        return cfg["startLine"]["raw"];
    }

    public string ReadOptionB(Dictionary<string, string> cfg)
    {
        return cfg["startLine"];
    }

    private Task ProcessItemAsync(string item) => Task.CompletedTask;
}
"#,
    )
    .unwrap();
}

async fn verify_artifact_refs(hub: &Hub, handle: &str, expected_refs: &[&str]) {
    assert!(handle.starts_with("artifact://investigation/"), "bad handle: {handle}");
    let map_res = hub.dispatch("read", json!({ "target": handle })).await;
    assert!(!map_res.is_error(), "{}", map_res.summary);
    let map_text = render_compact("read", &map_res);
    assert!(map_text.contains("TARGETS:") && map_text.contains("EVIDENCE MAP"), "{map_text}");

    for ev_ref in expected_refs {
        let ev_res = hub
            .dispatch("read", json!({ "target": format!("{handle}/{ev_ref}") }))
            .await;
        assert!(!ev_res.is_error(), "failed {handle}/{ev_ref}: {}", ev_res.summary);
        let ev_text = render_compact("read", &ev_res);
        assert!(ev_text.contains(ev_ref), "missing {ev_ref} in:\n{ev_text}");
    }
}

#[tokio::test]
async fn shape_fields_counts_ambiguity_enums_traits_file_qual_and_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_views_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();
    let session_cache = SessionWorkingSet::new();

    // 1. shape on ReadRequest & JobPhase (via file::Type too)
    let res = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(1),
        json!({
            "name": "read",
            "arguments": {
                "view": "shape",
                "targets": ["src/models.rs::ReadRequest", "JobPhase"],
                "budget": 6000
            }
        }),
    )
    .await;
    assert_eq!(res["result"]["isError"], false);
    let text = res["result"]["content"][0]["text"].as_str().unwrap();

    // Fields + serde attrs on compact single lines:
    // `  name: Type  [attrs]  c<N> r<N> w<N> p<N> (+M unattributed)?`
    assert!(
        text.contains("3 fields · constructed in 2 places · 3 impl methods")
            && text.contains("start_line: usize  #[serde(rename = \"startLine\", default)]  c2 r0 w0 p1")
            && text.contains("shared_tag: Option<String>  #[serde(skip_serializing_if = \"Option::is_none\")]  c2 r4 w2 p0 (+1 unattributed)")
            && text.contains("unique_flag: bool  c2 r3 w0 p0"),
        "unexpected compact field lines or attribution counts:\n{text}"
    );
    assert!(
        !text.contains("src/models.rs:138") && !text.contains("hidden_test_usage"),
        "excludeTests default must hide test construct:\n{text}"
    );
    assert!(
        !text.contains("in OtherPayload::own_tag"),
        "self.shared_tag inside OtherPayload must not pollute ReadRequest:\n{text}"
    );
    assert!(
        !text.contains("AMBIGUOUS"),
        "AMBIGUOUS sites must NEVER be listed inline (artifact only):\n{text}"
    );
    // <= 8 fields -> max 2 attributed sites inline per field
    let inline_site_lines = text
        .lines()
        .filter(|l| l.starts_with("    ") && l.contains(" [E"))
        .count();
    assert!(
        (4..=10).contains(&inline_site_lines),
        "expected max 2 attributed sites per field/variant, got {inline_site_lines}:\n{text}"
    );

    // Enum variants + methods + trait impls
    assert!(
        text.contains("enum JobPhase")
            && text.contains("2 variants · constructed in 2 places · 0 impl methods")
            && text.contains("Queued")
            && text.contains("Idle")
            && text.contains("methods (3): validate, build_default, touch_self")
            && text.contains("impls: Validatable"),
        "missing enum variants, methods, or trait impls:\n{text}"
    );

    // Verify artifact contains AMBIGUOUS(2) site even though omitted inline
    let rr_disp = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["ReadRequest"] }),
        )
        .await;
    let rr_handle = rr_disp.artifact.as_deref().expect("rr artifact");
    let rr_map = render_compact("read", &hub.dispatch("read", json!({ "target": rr_handle })).await);
    assert!(
        rr_map.contains("AMBIGUOUS(2)"),
        "AMBIGUOUS(2) sites must still be stored in artifact:\n{rr_map}"
    );
    verify_artifact_refs(&hub, rr_handle, &["E1", "E2", "E3"]).await;

    // 1b. Large type (>8 fields): no sites by default, ~common name cutoff when k > 8, include="sites" shows sites, budget truncates cleanly with +N more fields
    let big_default = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["BigSpec"], "budget": 4000 }),
        )
        .await;
    assert!(!big_default.is_error(), "{}", big_default.summary);
    let big_text = render_compact("read", &big_default);
    assert!(
        big_text.contains("10 fields · constructed in 0 places · 1 impl method")
            && big_text.contains("common_flag: bool  #[serde(default)]  c0 r2 w0 p0  ~common name")
            && !big_text.contains("unattributed")
            && !big_text.contains("use_big_spec [E"),
        "expected >8 fields to omit inline sites and mark k>8 field '~common name':\n{big_text}"
    );

    let big_sites = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["BigSpec"], "include": "sites", "budget": 4000 }),
        )
        .await;
    assert!(!big_sites.is_error(), "{}", big_sites.summary);
    let big_sites_text = render_compact("read", &big_sites);
    assert!(
        big_sites_text.contains("use_big_spec") && !big_sites_text.contains("unknown_common_source"),
        "include='sites' should show attributed sites inline without AMBIGUOUS sites:\n{big_sites_text}"
    );

    let big_tight = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["BigSpec"], "budget": 420 }),
        )
        .await;
    assert!(!big_tight.is_error(), "{}", big_tight.summary);
    let big_tight_text = render_compact("read", &big_tight);
    assert!(
        big_tight_text.contains("more fields in artifact"),
        "tight budget must report '+N more fields':\n{big_tight_text}"
    );

    // Session cache must NOT deduplicate shape calls
    let res2 = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(2),
        json!({
            "name": "read",
            "arguments": {
                "view": "shape",
                "targets": ["src/models.rs::ReadRequest", "JobPhase"]
            }
        }),
    )
    .await;
    let text2 = res2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text2.contains("Unchanged since earlier read"));

    // 2. Unknown type -> "not found" + up to 5 nearest suggestions (prefix / case / normalize_ident)
    let nf = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["read_request"] }),
        )
        .await;
    assert!(!nf.is_error(), "{}", nf.summary);
    let nf_text = render_compact("read", &nf);
    assert!(
        nf_text.contains("not found") && nf_text.contains("ReadRequest"),
        "expected not found with ReadRequest suggestion:\n{nf_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn compare_startline_acceptance_diff_vs_all_and_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_views_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Default include="diff" with startLine top-level+arguments vs top-level only
    let diff_res = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["parse_read_explicit_range", "parse_read_request"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!diff_res.is_error(), "{}", diff_res.summary);
    let diff_text = render_compact("read", &diff_res);
    assert!(
        diff_text.contains("startLine | top-level + arguments | top-level only"),
        "expected exact acceptance table row:\n{diff_text}"
    );
    // Shared items and trivial calls excluded in diff mode
    assert!(
        !diff_text.contains("\nsharedKey |")
            && !diff_text.contains("\nshared_helper |")
            && !diff_text.contains("\nmode |")
            && !diff_text.contains("\nSome |")
            && !diff_text.contains("\nor |")
            && !diff_text.contains("\nand_then |")
            && !diff_text.contains("\nis_none |"),
        "shared items and trivial calls must be hidden when include=diff:\n{diff_text}"
    );
    // Early exits: return (1) + ? (1) = 2 (closure return excluded!) vs 0
    assert!(
        diff_text.contains("(early exits: 2)") && diff_text.contains("(early exits: 0)"),
        "expected 2 vs 0 early exits (excluding closure return):\n{diff_text}"
    );
    // Ordering: [keys] before [fields] before [calls] before [params]
    let pos_keys = diff_text.find("[keys]").expect("[keys]");
    let pos_fields = diff_text.find("[fields]").expect("[fields]");
    let pos_calls = diff_text.find("[calls]").expect("[calls]");
    let pos_params = diff_text.find("[params]").expect("[params]");
    assert!(
        pos_keys < pos_fields && pos_fields < pos_calls && pos_calls < pos_params,
        "expected keys < fields < calls < params ordering:\n{diff_text}"
    );

    let cmp_handle = diff_res.artifact.as_deref().expect("compare artifact");
    verify_artifact_refs(&hub, cmp_handle, &["E1", "E2", "E3"]).await;

    // 2. include="all" adds shared items
    let all_res = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["parse_read_explicit_range", "parse_read_request"],
                "include": "all",
                "budget": 4000
            }),
        )
        .await;
    assert!(!all_res.is_error(), "{}", all_res.summary);
    let all_text = render_compact("read", &all_res);
    assert!(
        all_text.contains("sharedKey | top-level only | top-level only")
            && all_text.contains("shared_helper | yes | yes")
            && all_text.contains("mode | read | read"),
        "include=all must show shared items:\n{all_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn timeline_handle_read_batch_filter_controls_csharp_and_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_views_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Acceptance fixture: handle_read_batch_demo with events filter
    let filtered = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "handle_read_batch_demo",
                "events": ["record_read", "budgetSkipped", "results.push", "spawn", "continue"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!filtered.is_error(), "{}", filtered.summary);
    let f_text = render_compact("read", &filtered);

    let body_part = f_text
        .split_once("[E1]\n")
        .map(|(_, rest)| rest)
        .unwrap_or(&f_text);
    let pos_spawn = body_part.find("SPAWN").expect("SPAWN");
    let pos_record = body_part.find("record_read").expect("record_read");
    let pos_budget_skip = body_part.find("budgetSkipped").expect("budgetSkipped");
    let pos_push = body_part.find("results.push").expect("results.push");
    let pos_continue = body_part.find("CONTINUE").expect("CONTINUE");
    assert!(
        pos_spawn < pos_record
            && pos_record < pos_budget_skip
            && pos_record < pos_push
            && pos_budget_skip < pos_continue,
        "expected record_read inside spawn BEFORE budget loop lines:\n{f_text}"
    );
    assert!(
        f_text.contains("…")
            && f_text.contains("Line order shown; code inside spawned tasks/closures may run later or concurrently."),
        "expected collapsed ellipsis and async/spawn footnote:\n{f_text}"
    );

    let tl_handle = filtered.artifact.as_deref().expect("timeline artifact");
    verify_artifact_refs(&hub, tl_handle, &["E1", "E2", "E3"]).await;

    // 2. Unfiltered Rust control showcase + <=80 char event text check
    let ctrl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "src/handlers.rs::control_showcase",
                "budget": 6000
            }),
        )
        .await;
    assert!(!ctrl.is_error(), "{}", ctrl.summary);
    let ctrl_text = render_compact("read", &ctrl);
    for expected_kind in [
        "IF", "ELSE", "LOOP", "CLOSURE", "WRITE", "?", "BREAK", "PANIC", "RETURN",
    ] {
        assert!(
            ctrl_text.contains(expected_kind),
            "missing {expected_kind} in control showcase:\n{ctrl_text}"
        );
    }
    for line in ctrl_text.lines().filter(|l| l.starts_with(':')) {
        if let Some((_, after_line)) = line.split_once("  ") {
            let trimmed = after_line.trim_start();
            if let Some((_, rest)) = trimmed.split_once("  ") {
                let text_only = rest
                    .rsplit_once("  [E")
                    .map(|(t, _)| t)
                    .unwrap_or(rest);
                assert!(
                    text_only.chars().count() <= 80,
                    "timeline event text > 80 chars ({}): {text_only}",
                    text_only.chars().count()
                );
            }
        }
    }

    // 2b. C# shape + C# compare
    let cs_shape = hub
        .dispatch("read", json!({ "view": "shape", "targets": ["BatchRunner"] }))
        .await;
    assert!(!cs_shape.is_error(), "{}", cs_shape.summary);
    let cs_shape_text = render_compact("read", &cs_shape);
    assert!(
        cs_shape_text.contains("Count: int")
            && cs_shape_text.contains("JsonPropertyName(\"run_count\")")
            && cs_shape_text.contains("impls: IBatchRunner"),
        "unexpected C# shape output:\n{cs_shape_text}"
    );

    let cs_cmp = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["BatchRunner::ReadOptionA", "BatchRunner::ReadOptionB"]
            }),
        )
        .await;
    assert!(!cs_cmp.is_error(), "{}", cs_cmp.summary);
    let cs_cmp_text = render_compact("read", &cs_cmp);
    assert!(
        cs_cmp_text.contains("startLine | top-level + arguments | top-level only"),
        "unexpected C# compare output:\n{cs_cmp_text}"
    );

    // 3. C# method with await + Task.Run + foreach + throw + write + return
    let cs_tl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "BatchRunner::RunAsync",
                "budget": 4000
            }),
        )
        .await;
    assert!(!cs_tl.is_error(), "{}", cs_tl.summary);
    let cs_text = render_compact("read", &cs_tl);
    assert!(
        cs_text.contains("IF")
            && cs_text.contains("THROW")
            && cs_text.contains("LOOP")
            && cs_text.contains("SPAWN")
            && cs_text.contains("CLOSURE")
            && cs_text.contains("AWAIT")
            && cs_text.contains("WRITE")
            && cs_text.contains("RETURN")
            && cs_text.contains("Line order shown; code inside spawned tasks/closures may run later or concurrently."),
        "unexpected C# timeline output:\n{cs_text}"
    );
    let cs_handle = cs_tl.artifact.as_deref().expect("cs timeline artifact");
    verify_artifact_refs(&hub, cs_handle, &["E1", "E2"]).await;

    // 4. Schema check: `read` exposes connect/shape/compare/timeline and `events`
    let schemas = tool_schemas();
    let read_tool = schemas
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "read")
        .expect("read tool schema");
    let desc = read_tool["description"].as_str().unwrap();
    for v in ["connect", "shape", "compare", "timeline"] {
        assert!(desc.contains(v), "read description missing {v}: {desc}");
    }
    assert_eq!(
        read_tool["inputSchema"]["properties"]["events"]["type"],
        Value::String("array".into())
    );

    // 5. Timeline noise reduction: chain collapse, trivial call drop, events override on trivial calls, and [E<n>] statement dedup
    let tl_clean = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "chain_and_trivial_showcase",
                "budget": 4000
            }),
        )
        .await;
    assert!(!tl_clean.is_error(), "{}", tl_clean.summary);
    let clean_text = render_compact("read", &tl_clean);
    let call_lines: Vec<&str> = clean_text
        .lines()
        .filter(|l| l.starts_with(':') && l.contains("CALL"))
        .collect();
    assert_eq!(
        call_lines.len(),
        3,
        "expected exactly 3 non-trivial CALL lines (parse_payload, step_one..finish_step, check_fallible):\n{clean_text}"
    );
    assert!(
        clean_text.contains("parse_payload(p)")
            && clean_text.contains("step_one(p).and_custom(strict).finish_step()")
            && clean_text.contains("check_fallible(")
            && !clean_text.contains("CLOSURE")
            && !clean_text.contains("and_custom(strict)\n")
            && !clean_text.contains("unwrap_or")
            && !clean_text.contains("format!")
            && !clean_text.contains("PathBuf::from")
            && !clean_text.contains("to_owned")
            && !clean_text.contains("as_deref")
            && !clean_text.contains("ok_or"),
        "unexpected chain/trivial filtering:\n{clean_text}"
    );
    // Multi-line `check_fallible(...) ?`: CALL line has [E<n>] and following `?` line shares it (omits duplicate [E<n>])
    let ev_refs_after_fallible: Vec<&str> = clean_text
        .lines()
        .skip_while(|l| !l.contains("check_fallible"))
        .take(2)
        .collect();
    assert_eq!(ev_refs_after_fallible.len(), 2);
    assert!(
        ev_refs_after_fallible[0].contains("[E")
            && !ev_refs_after_fallible[1].contains("[E"),
        "consecutive lines in one statement must not repeat [E<n>]:\n{clean_text}"
    );

    // Filtering by trivial call names still finds them!
    let tl_trivial_match = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "chain_and_trivial_showcase",
                "events": ["unwrap_or", "format!", "PathBuf::from"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!tl_trivial_match.is_error(), "{}", tl_trivial_match.summary);
    let tm_text = render_compact("read", &tl_trivial_match);
    assert!(tm_text.contains("unwrap_or(\"default\")")
            && tm_text.contains("format!")
            && tm_text.contains("PathBuf::from(p)"),
        "events filter must still find trivial calls when asked by name:\n{tm_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn questions_batch_normalization_limits_partial_artifacts_cache_and_capabilities() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_views_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();
    let session_cache = SessionWorkingSet::new();

    // 1. Batch of 3 investigation views in order with IDs -> 1 FactIndex refresh, ordered sections, all artifacts listed.
    let before_refreshes = semantic::investigate::views::index_refresh_count(root);
    let batch_res = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(10),
        json!({
            "name": "read",
            "arguments": {
                "questions": [
                    { "id": "q_shape", "view": "shape", "targets": ["ReadRequest"] },
                    { "id": "q_cmp", "view": "compare", "targets": ["parse_read_explicit_range", "parse_read_request"] },
                    { "id": "q_tl", "view": "timeline", "target": "BatchRunner::RunAsync" }
                ],
                "budget": 6000
            }
        }),
    )
    .await;
    let after_refreshes = semantic::investigate::views::index_refresh_count(root);
    assert_eq!(
        after_refreshes - before_refreshes,
        1,
        "questions batch must perform exactly 1 FactIndex refresh"
    );
    assert_eq!(batch_res["result"]["isError"], false);
    let batch_text = batch_res["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        batch_text.starts_with("OK: Investigation questions: 3/3 succeeded."),
        "unexpected batch header:\n{batch_text}"
    );
    let pos1 = batch_text.find("=== [q_shape] shape ===").expect("q_shape header");
    let pos2 = batch_text.find("=== [q_cmp] compare ===").expect("q_cmp header");
    let pos3 = batch_text.find("=== [q_tl] timeline ===").expect("q_tl header");
    assert!(pos1 < pos2 && pos2 < pos3, "results must be in input order:\n{batch_text}");
    assert!(
        batch_text.contains("start_line: usize")
            && batch_text.contains("startLine | top-level + arguments | top-level only")
            && batch_text.contains("SPAWN")
            && batch_text.contains("artifacts: q_shape=artifact://investigation/")
            && batch_text.contains("q_cmp=artifact://investigation/")
            && batch_text.contains("q_tl=artifact://investigation/"),
        "expected all 3 view outputs and artifact ids:\n{batch_text}"
    );

    // JSON mode preserves structured per-question artifacts and perQuestionBudget.
    let batch_json = hub
        .dispatch(
            "read",
            json!({
                "questions": [
                    { "id": "a1", "view": "shape", "target": "ReadRequest" },
                    { "id": "a2", "view": "compare", "targets": ["parse_read_explicit_range", "parse_read_request"] },
                    { "id": "a3", "view": "timeline", "target": "parse_read_request" }
                ],
                "budget": 900
            }),
        )
        .await;
    assert_eq!(batch_json.status, "ok");
    let q_data = batch_json.data.as_ref().unwrap();
    assert_eq!(q_data["perQuestionBudget"], 600, "min 600 chars per question");
    let q_artifacts = q_data["artifacts"].as_array().unwrap();
    assert_eq!(q_artifacts.len(), 3);
    for (idx, expected_id) in ["a1", "a2", "a3"].iter().enumerate() {
        assert_eq!(q_data["questions"][idx]["id"], *expected_id);
        let art = q_data["questions"][idx]["artifact"].as_str().unwrap();
        assert!(art.starts_with("artifact://investigation/"), "bad artifact: {art}");
        verify_artifact_refs(&hub, art, &["E1"]).await;
    }

    // Session read cache must NEVER deduplicate `read(questions=[...])`.
    let batch_res2 = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(11),
        json!({
            "name": "read",
            "arguments": {
                "questions": [
                    { "id": "q_shape", "view": "shape", "targets": ["ReadRequest"] },
                    { "id": "q_cmp", "view": "compare", "targets": ["parse_read_explicit_range", "parse_read_request"] },
                    { "id": "q_tl", "view": "timeline", "target": "BatchRunner::RunAsync" }
                ],
                "budget": 6000
            }
        }),
    )
    .await;
    let batch_text2 = batch_res2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !batch_text2.contains("Unchanged since earlier read")
            && batch_text2.contains("=== [q_shape] shape ==="),
        "questions batch must bypass session cache:\n{batch_text2}"
    );

    // 2. One bad question -> status "partial" with the others ok.
    let partial_rpc = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(12),
        json!({
            "name": "read",
            "arguments": {
                "questions": [
                    { "id": "good1", "view": "shape", "targets": ["JobPhase"] },
                    { "id": "bad_q", "view": "connect", "targets": ["ReadRequest"] },
                    { "id": "bad_view", "view": "bogus", "target": "ReadRequest" },
                    { "id": "good2", "view": "timeline", "target": "parse_read_request" }
                ]
            }
        }),
    )
    .await;
    assert_eq!(partial_rpc["result"]["isError"], false);
    let partial_text = partial_rpc["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        partial_text.starts_with("PARTIAL: Investigation questions: 2/4 succeeded.")
            && partial_text.contains("=== [good1] shape ===")
            && partial_text.contains("enum JobPhase")
            && partial_text.contains("=== [bad_q] connect ===\nERROR: view='connect' requires 2 to 8 targets")
            && partial_text.contains("=== [bad_view] bogus ===\nERROR:")
            && partial_text.contains("=== [good2] timeline ==="),
        "expected partial batch with ok + error sections:\n{partial_text}"
    );

    // 3. JSON-string questions + kind->view + target wrap (shape/connect) + 1-item targets unwrap (timeline) + single-colon file:sym.
    let normalized_rpc = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(13),
        json!({
            "name": "read",
            "arguments": {
                "questions": serde_json::to_string(&json!([
                    { "id": "n1", "kind": "shape", "target": "src/models.rs:ReadRequest" },
                    { "id": "n2", "view": "timeline", "targets": ["src/handlers.rs:parse_read_request"] },
                    { "id": "n3", "kind": "compare", "targets": ["parse_read_explicit_range", "parse_read_request"] }
                ])).unwrap()
            }
        }),
    )
    .await;
    assert_eq!(normalized_rpc["result"]["isError"], false);
    let norm_text = normalized_rpc["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        norm_text.starts_with("OK: Investigation questions: 3/3 succeeded.")
            && norm_text.contains("=== [n1] shape ===")
            && norm_text.contains("ReadRequest")
            && norm_text.contains("=== [n2] timeline ===")
            && norm_text.contains("shared_helper")
            && norm_text.contains("=== [n3] compare ===")
            && norm_text.contains("startLine | top-level + arguments | top-level only"),
        "expected normalized JSON-string questions to succeed:\n{norm_text}"
    );

    // Also verify `target` wrapping for `connect` turns missing-targets into target-count validation.
    let wrap_connect = hub
        .dispatch(
            "read",
            json!({
                "questions": [{ "id": "c1", "view": "connect", "target": "parse_read_request" }]
            }),
        )
        .await;
    assert!(wrap_connect.is_error());
    assert_eq!(
        wrap_connect.data.as_ref().unwrap()["questions"][0]["summary"],
        "view='connect' requires 2 to 8 targets (got 1)."
    );

    // 4. >12 questions rejected with clear error.
    let too_many: Vec<Value> = (1..=13)
        .map(|i| json!({ "id": format!("q{i}"), "view": "shape", "target": "ReadRequest" }))
        .collect();
    let over_res = hub.dispatch("read", json!({ "questions": too_many })).await;
    assert!(over_res.is_error());
    assert!(
        over_res.summary.contains("12") && over_res.summary.contains("13"),
        "unexpected >12 error: {}",
        over_res.summary
    );

    // 5. questions + targets / target rejected (even if target was previously session-cached!).
    let _seed_cache = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(14),
        json!({ "name": "read", "arguments": { "target": "src/lib.rs" } }),
    )
    .await;
    let combo_targets = hub
        .dispatch(
            "read",
            json!({
                "questions": [{ "id": "q1", "view": "shape", "target": "ReadRequest" }],
                "targets": ["ReadRequest"]
            }),
        )
        .await;
    assert!(combo_targets.is_error());
    assert!(
        combo_targets.summary.contains("cannot be combined"),
        "unexpected questions+targets error: {}",
        combo_targets.summary
    );

    let combo_target_rpc = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(15),
        json!({
            "name": "read",
            "arguments": {
                "questions": [{ "id": "q1", "view": "shape", "target": "ReadRequest" }],
                "target": "src/lib.rs"
            }
        }),
    )
    .await;
    assert_eq!(combo_target_rpc["result"]["isError"], true);
    let combo_target_text = combo_target_rpc["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        combo_target_text.contains("cannot be combined"),
        "questions+target must not hit session cache: {combo_target_text}"
    );

    // 6. workspace(action="capabilities") lists investigation views, languages, confidence, and questions.
    let caps = hub
        .dispatch("workspace", json!({ "action": "capabilities" }))
        .await;
    assert_eq!(caps.status, "ok");
    let inv = &caps.data.as_ref().unwrap()["investigation"];
    let views: Vec<&str> = inv["views"]
        .as_array()
        .expect("investigation.views array")
        .iter()
        .filter_map(|v| v["name"].as_str())
        .collect();
    assert_eq!(views, vec!["connect", "shape", "compare", "timeline"]);
    for entry in inv["views"].as_array().unwrap() {
        assert!(
            !entry["required"].as_array().unwrap().is_empty(),
            "missing required params for {entry}"
        );
    }
    assert_eq!(inv["languages"]["indexed"], json!(["rust", "csharp", "ts/js", "config"]));
    assert_eq!(inv["languages"]["skipped"], json!([]));
    assert_eq!(
        inv["confidence"],
        json!(["PROVEN", "SYNTACTIC", "AMBIGUOUS(k)", "HEURISTIC", "WEAK", "UNKNOWN"])
    );
    assert_eq!(inv["questions"]["max"], 12);
    assert_eq!(inv["questions"]["required"], json!(["id", "view"]));

    // 7. MCP read schema exposes `questions` with required id/view and view enum.
    let schemas = tool_schemas();
    let read_tool = schemas
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "read")
        .expect("read tool schema");
    let q_schema = &read_tool["inputSchema"]["properties"]["questions"];
    assert_eq!(q_schema["type"], "array");
    assert_eq!(q_schema["items"]["required"], json!(["id", "view"]));
    assert_eq!(
        q_schema["items"]["properties"]["view"]["enum"],
        json!(["connect", "shape", "compare", "timeline"])
    );
    let desc = read_tool["description"].as_str().unwrap();
    assert!(
        desc.contains("questions=[...]")
            && desc.contains("how does A reach B / what fields and who uses them / how do these differ / what happens in which order"),
        "read tool description missing investigation guidance: {desc}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn compare_drops_trivial_calls_unless_include_all_and_index_captures_consts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"v1a_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"use std::path::PathBuf;

pub const ENGINE_CHANNELS: usize = 2;
pub static SETTLE_LABEL: &str = "settle";

pub fn domain_alpha(_s: &str) {}
pub fn domain_beta(_s: &str) {}

pub fn handler_alpha(opt: Option<&str>, fallback: Option<&str>, raw: &str) -> Option<String> {
    domain_alpha(raw);
    let _p = PathBuf::from(raw);
    let _f = format!("{raw}");
    opt.as_ref()
        .map(|s| s.to_owned())
        .or(fallback.map(|s| s.to_string()))
        .or_else(|| Some("x".to_string()))
}

pub fn handler_beta(raw: &str) -> Option<String> {
    domain_beta(raw);
    Some(raw.to_string())
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("cs/Constants.cs"),
        r#"namespace Demo;

public class Constants
{
    public const int ENGINE_CHANNELS = 2;
    public static readonly string DEFAULT_PROFILE = "exec";
}
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Default compare (include="diff") drops trivial calls (Some, map, or, as_ref, from, format!, to_owned)
    let diff_res = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["handler_alpha", "handler_beta"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!diff_res.is_error(), "{}", diff_res.summary);
    let diff_text = render_compact("read", &diff_res);
    assert!(
        diff_text.contains("domain_alpha | yes | —")
            && diff_text.contains("domain_beta | — | yes"),
        "expected non-trivial domain calls in diff:\n{diff_text}"
    );
    for trivial in [
        "\nSome |",
        "\nmap |",
        "\nor |",
        "\nor_else |",
        "\nas_ref |",
        "\nfrom |",
        "\nformat! |",
        "\nto_owned |",
        "\nto_string |",
    ] {
        assert!(
            !diff_text.contains(trivial),
            "trivial call {trivial:?} must be dropped in compare include=diff:\n{diff_text}"
        );
    }

    // 2. include="all" retains trivial calls
    let all_res = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["handler_alpha", "handler_beta"],
                "include": "all",
                "budget": 4000
            }),
        )
        .await;
    assert!(!all_res.is_error(), "{}", all_res.summary);
    let all_text = render_compact("read", &all_res);
    for expected in [
        "\nSome |",
        "\nmap |",
        "\nor |",
        "\nas_ref |",
        "\nfrom |",
    ] {
        assert!(
            all_text.contains(expected),
            "include=all must keep trivial call {expected:?}:\n{all_text}"
        );
    }

    // 3. FactIndex lookups expose const values (Rust + C#) and def end lines
    let mut idx = semantic::investigate::FactIndex::new();
    idx.refresh(root);
    let consts = idx.const_defs_by_name("ENGINE_CHANNELS", true);
    assert_eq!(consts.len(), 2);
    assert!(consts.iter().all(|d| idx.const_value(d.id) == Some("2")));
    let prof = idx.const_defs_by_name("DEFAULT_PROFILE", true);
    assert_eq!(prof.len(), 1);
    assert_eq!(idx.const_value(prof[0].id), Some("\"exec\""));
    let ha = idx.defs_by_name("handler_alpha");
    assert_eq!(ha.len(), 1);
    assert!(idx.def_span(ha[0].id).is_some_and(|(_, s, e)| e > s));

    assert!(
        diff_text.contains("handler_alpha: src/lib.rs:")
            && diff_text.contains("handler_beta: src/lib.rs:"),
        "compare headers must show path:start-end spans:\n{diff_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn shape_consts_across_files_enum_discriminants_csharp_consts_and_auto_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"consts_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/vst3.rs"),
        "pub const ENGINE_CHANNELS: usize = 2;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/clap.rs"),
        "pub const ENGINE_CHANNELS: usize = 2;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/macos.rs"),
        r#"pub const ENGINE_CHANNELS: usize = 2;
pub static LONG_CONST: &str = "abcdefghijklmnopqrstuvwxyz0123456789_extra_long_suffix_beyond_sixty_chars";
pub enum AudioMode {
    Stereo = 2,
    Surround = 6,
    Mono,
}
#[cfg(test)]
mod t {
    const ENGINE_CHANNELS: usize = 9;
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub mod vst3;\npub mod clap;\npub mod macos;\n",
    )
    .unwrap();
    fs::write(
        root.join("cs/AudioConsts.cs"),
        r#"namespace Demo;

public enum HostState
{
    Ready = 1,
    Busy = 2,
}

public class AudioConsts
{
    public const int ENGINE_CHANNELS = 2;
    public static readonly string DEFAULT_PROFILE = "exec";
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("audio.yaml"),
        "engine:\n  engine_channels: 2\n  when: [has_wall_demo]\n",
    )
    .unwrap();
    fs::write(
        root.join("audio.json"),
        "{\n  \"engineChannels\": 2,\n  \"hasWallDemo\": true\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("audio.toml"),
        "[audio]\nengine_channels = 2\nhas_wall_demo = true\n[extra]\nengine_channels = 4\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. shape on ENGINE_CHANNELS lists all 4 non-test definitions across Rust + C# + <=3 auto config hits
    let ec = hub
        .dispatch(
            "read",
            json!({
                "view": "shape",
                "targets": ["ENGINE_CHANNELS"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!ec.is_error(), "{}", ec.summary);
    let ec_text = render_compact("read", &ec);
    assert!(
        ec_text.contains("ENGINE_CHANNELS: usize = 2  src/vst3.rs:1-1")
            && ec_text.contains("ENGINE_CHANNELS: usize = 2  src/clap.rs:1-1")
            && ec_text.contains("ENGINE_CHANNELS: usize = 2  src/macos.rs:1-1")
            && ec_text.contains("AudioConsts::ENGINE_CHANNELS: int = 2  cs/AudioConsts.cs:11-11")
            && !ec_text.contains("src/macos.rs:10"),
        "expected all 4 prod ENGINE_CHANNELS defs (and test excluded):\n{ec_text}"
    );
    assert!(
        ec_text.contains("config: ENGINE_CHANNELS  (HEURISTIC)"),
        "expected auto config hits for ENGINE_CHANNELS:\n{ec_text}"
    );
    let cfg_lines = ec_text
        .lines()
        .skip_while(|l| !l.starts_with("config: ENGINE_CHANNELS"))
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .count();
    assert_eq!(cfg_lines, 3, "config hits must be capped at max 3:\n{ec_text}");

    // 2. Long const value clipped to <= 60 chars
    let lc = hub
        .dispatch("read", json!({ "view": "shape", "target": "LONG_CONST" }))
        .await;
    assert!(!lc.is_error(), "{}", lc.summary);
    let lc_text = render_compact("read", &lc);
    let lc_line = lc_text
        .lines()
        .find(|l| l.starts_with("LONG_CONST:"))
        .expect("LONG_CONST line");
    let val_slice = lc_line
        .split_once(" = ")
        .and_then(|(_, rest)| rest.split_once("  "))
        .map(|(v, _)| v)
        .expect("value slice");
    assert!(
        val_slice.chars().count() <= 60 && val_slice.ends_with('…'),
        "const value must be <= 60 chars: {val_slice}"
    );

    // 3. C# class consts + include='consts' + module file include='consts' + enum discriminants
    let cs_consts = hub
        .dispatch(
            "read",
            json!({
                "view": "shape",
                "target": "AudioConsts",
                "include": "consts"
            }),
        )
        .await;
    assert!(!cs_consts.is_error(), "{}", cs_consts.summary);
    let cs_text = render_compact("read", &cs_consts);
    assert!(
        cs_text.contains("class AudioConsts  cs/AudioConsts.cs:9-13")
            && cs_text.contains("ENGINE_CHANNELS: int = 2  cs/AudioConsts.cs:11-11")
            && cs_text.contains("DEFAULT_PROFILE: string = \"exec\"  cs/AudioConsts.cs:12-12"),
        "expected C# class const + static readonly:\n{cs_text}"
    );

    let mod_consts = hub
        .dispatch(
            "read",
            json!({
                "view": "shape",
                "target": "src/macos.rs",
                "include": "consts"
            }),
        )
        .await;
    assert!(!mod_consts.is_error(), "{}", mod_consts.summary);
    let mod_text = render_compact("read", &mod_consts);
    assert!(
        mod_text.contains("ENGINE_CHANNELS: usize = 2  src/macos.rs:1-1")
            && mod_text.contains("LONG_CONST: &str =")
            && mod_text.contains("AudioMode::Stereo = 2  src/macos.rs:4-4")
            && mod_text.contains("AudioMode::Surround = 6  src/macos.rs:5-5"),
        "expected module include='consts' output:\n{mod_text}"
    );

    let enums_res = hub
        .dispatch(
            "read",
            json!({
                "view": "shape",
                "targets": ["AudioMode", "HostState"]
            }),
        )
        .await;
    assert!(!enums_res.is_error(), "{}", enums_res.summary);
    let enums_text = render_compact("read", &enums_res);
    assert!(
        enums_text.contains("enum AudioMode  src/macos.rs:3-7")
            && enums_text.contains("Stereo = 2")
            && enums_text.contains("Surround = 6")
            && enums_text.contains("enum HostState  cs/AudioConsts.cs:3-7")
            && enums_text.contains("Ready = 1")
            && enums_text.contains("Busy = 2"),
        "expected enum discriminants + spans:\n{enums_text}"
    );

    // 4. Unquoted config-only target in shape
    let cfg_only = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "target": "has_wall_demo" }),
        )
        .await;
    assert!(!cfg_only.is_error(), "{}", cfg_only.summary);
    let cfg_text = render_compact("read", &cfg_only);
    assert!(
        cfg_text.contains("config: has_wall_demo  (HEURISTIC)")
            && cfg_text.contains("audio.yaml:3")
            && cfg_text.contains("audio.json:3")
            && cfg_text.contains("audio.toml:3"),
        "expected unquoted config-only shape hits:\n{cfg_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn timeline_and_compare_include_summary_rust_and_csharp_when_sets_and_guarded_calls() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"v3_views_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // DERIVATION Rust src/lib.rs:
    // L10 if strict_mode, L11 validate_bundle(), L13 match flag,
    // L14 self.max_retries = 3, L15 fallback_emit(), L18 settle_secs: DEFAULT_SETTLE_SECS,
    // L20 apply_render(cfg), L24 if !dry_run, L25 fallback_emit(), L27 self.mode = 2
    fs::write(
        root.join("src/lib.rs"),
        r#"pub const DEFAULT_SETTLE_SECS: u64 = 12;
pub struct RenderConfig { pub settle_secs: u64 }
pub struct Pipeline { pub max_retries: u32, pub mode: u32 }
pub fn validate_bundle() {}
pub fn apply_render(_cfg: RenderConfig) {}
pub fn fallback_emit() {}

impl Pipeline {
    pub fn run_strict(&mut self, strict_mode: bool, flag: u32) {
        if strict_mode {
            validate_bundle();
        }
        match flag {
            1 => self.max_retries = 3,
            _ => fallback_emit(),
        }
        let cfg = RenderConfig {
            settle_secs: DEFAULT_SETTLE_SECS,
        };
        apply_render(cfg);
    }

    pub fn run_relaxed(&mut self, dry_run: bool) {
        if !dry_run {
            fallback_emit();
        }
        self.mode = 2;
    }
}
"#,
    )
    .unwrap();
    // DERIVATION C# cs/Player.cs:
    // L13 if (isEncrypted), L15 DecryptPayload(), L17 switch (mode),
    // L20 this._frames = MAX_CODEC_FRAMES, L23 MaxFrames = MAX_CODEC_FRAMES,
    // L24 this._isEncrypted = true, L25 CommitOptions(opts),
    // L30 if (forceReset), L32 ClearBuffers(), L34 this._isEncrypted = false
    fs::write(
        root.join("cs/Player.cs"),
        r#"namespace Demo;

public class CodecOptions { public int MaxFrames { get; set; } }

public class MediaPlayer
{
    public const int MAX_CODEC_FRAMES = 64;
    private bool _isEncrypted;
    private int _frames;

    public void DecodeFrame(bool isEncrypted, int mode)
    {
        if (isEncrypted)
        {
            DecryptPayload();
        }
        switch (mode)
        {
            case 1:
                this._frames = MAX_CODEC_FRAMES;
                break;
        }
        var opts = new CodecOptions { MaxFrames = MAX_CODEC_FRAMES };
        this._isEncrypted = true;
        CommitOptions(opts);
    }

    public void ResetPlayer(bool forceReset)
    {
        if (forceReset)
        {
            ClearBuffers();
        }
        this._isEncrypted = false;
    }

    private void DecryptPayload() {}
    private void CommitOptions(CodecOptions o) {}
    private void ClearBuffers() {}
}
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Rust timeline(include="summary")
    let rs_tl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "Pipeline::run_strict",
                "include": "summary",
                "budget": 4000
            }),
        )
        .await;
    assert!(!rs_tl.is_error(), "{}", rs_tl.summary);
    let rs_tl_text = render_compact("read", &rs_tl);
    assert!(
        rs_tl_text.contains("validate_bundle :11 (if strict_mode)")
            && rs_tl_text.contains("when: if strict_mode :10 · match flag :13")
            && rs_tl_text.contains("sets: self.max_retries = 3 :14 · settle_secs: DEFAULT_SETTLE_SECS :18"),
        "unexpected Rust timeline include='summary':\n{rs_tl_text}"
    );

    // 2. C# timeline(include="summary")
    let cs_tl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "MediaPlayer::DecodeFrame",
                "include": "summary",
                "budget": 4000
            }),
        )
        .await;
    assert!(!cs_tl.is_error(), "{}", cs_tl.summary);
    let cs_tl_text = render_compact("read", &cs_tl);
    assert!(
        cs_tl_text.contains("DecryptPayload :15 (if isEncrypted)")
            && cs_tl_text.contains("when: if isEncrypted :13 · switch mode :17")
            && cs_tl_text.contains("sets: this._frames = MAX_CODEC_FRAMES :20 · MaxFrames = MAX_CODEC_FRAMES :23 · this._isEncrypted = true :24"),
        "unexpected C# timeline include='summary':\n{cs_tl_text}"
    );

    // 3. Rust compare(include="summary")
    let rs_cmp = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["Pipeline::run_strict", "Pipeline::run_relaxed"],
                "include": "summary",
                "budget": 4000
            }),
        )
        .await;
    assert!(!rs_cmp.is_error(), "{}", rs_cmp.summary);
    let rs_cmp_text = render_compact("read", &rs_cmp);
    assert!(
        rs_cmp_text.contains("validate_bundle :11 (if strict_mode)")
            && rs_cmp_text.contains("when: if strict_mode :10 · match flag :13")
            && rs_cmp_text.contains("sets: self.max_retries = 3 :14 · settle_secs: DEFAULT_SETTLE_SECS :18")
            && rs_cmp_text.contains("fallback_emit :25 (if !dry_run)")
            && rs_cmp_text.contains("when: if !dry_run :24")
            && rs_cmp_text.contains("sets: self.mode = 2 :27"),
        "unexpected Rust compare include='summary':\n{rs_cmp_text}"
    );

    // 4. C# compare(include="summary") + questions batch support
    let cs_cmp_q = hub
        .dispatch(
            "read",
            json!({
                "questions": [
                    {
                        "id": "q1",
                        "view": "compare",
                        "targets": ["MediaPlayer::DecodeFrame", "MediaPlayer::ResetPlayer"],
                        "include": "summary"
                    },
                    {
                        "id": "q2",
                        "view": "timeline",
                        "target": "MediaPlayer::ResetPlayer",
                        "include": "summary"
                    }
                ],
                "budget": 6000
            }),
        )
        .await;
    assert!(!cs_cmp_q.is_error(), "{}", cs_cmp_q.summary);
    let cs_q_text = render_compact("read", &cs_cmp_q);
    assert!(
        cs_q_text.contains("DecryptPayload :15 (if isEncrypted)")
            && cs_q_text.contains("when: if isEncrypted :13 · switch mode :17")
            && cs_q_text.contains("ClearBuffers :32 (if forceReset)")
            && cs_q_text.contains("when: if forceReset :30")
            && cs_q_text.contains("sets: this._isEncrypted = false :34"),
        "unexpected C# compare/timeline questions include='summary':\n{cs_q_text}"
    );

    // 5. Invalid include rejected cleanly
    let bad_tl = hub
        .dispatch(
            "read",
            json!({ "view": "timeline", "target": "Pipeline::run_strict", "include": "bogus" }),
        )
        .await;
    assert!(bad_tl.is_error());
    let bad_cmp = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["Pipeline::run_strict", "Pipeline::run_relaxed"],
                "include": "bogus"
            }),
        )
        .await;
    assert!(bad_cmp.is_error());

    hub.shutdown().await;
}
