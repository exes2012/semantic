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

pub fn use_types(mut r: ReadRequest, mut o: OtherPayload, p: JobPhase) -> bool {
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
    let _u = r.unique_flag;
    let ReadRequest { start_line, .. } = r;
    let _ = start_line;
    let _q = JobPhase::Queued { priority: 2 };
    let _idle = JobPhase::Idle;
    match p {
        JobPhase::Queued { priority } => priority > 0,
        JobPhase::Idle => false,
    }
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

    // Fields + serde attrs
    assert!(
        text.contains("start_line: usize")
            && text.contains("#[serde(rename = \"startLine\", default)]")
            && text.contains("shared_tag: Option<String>")
            && text.contains("unique_flag: bool"),
        "missing fields/serde attrs:\n{text}"
    );

    // Exact vs AMBIGUOUS(2) rules:
    // - start_line: Construct(Self in impl + ReadRequest { .. }) = 2 (test hidden by excludeTests), Pattern = 1
    // - unique_flag: Construct = 2, reads = 1 (`self.unique_flag` + `r.unique_flag` => 2)
    // - shared_tag: Construct = 2, self reads = 1, self writes = 1, plus external reads(3) + write(1) under AMBIGUOUS(2), capped at 2 ambig sites!
    assert!(
        text.contains("constructs 2")
            && text.contains("patterns 1")
            && text.contains("AMBIGUOUS(2)"),
        "missing expected counts or AMBIGUOUS(2):\n{text}"
    );
    assert!(
        !text.contains("src/models.rs:88"),
        "excludeTests default must hide test construct at line 88:\n{text}"
    );
    assert!(
        !text.contains("in OtherPayload::own_tag"),
        "self.shared_tag inside OtherPayload must not pollute ReadRequest:\n{text}"
    );

    let ambig_sites_for_read_request = text
        .lines()
        .filter(|l| l.contains("AMBIGUOUS(2)") && (l.contains("read?") || l.contains("write?")))
        .count();
    assert!(
        (1..=2).contains(&ambig_sites_for_read_request),
        "expected 1..=2 AMBIGUOUS(2) sites, got {ambig_sites_for_read_request}:\n{text}"
    );

    // Enum variants + methods + trait impls
    assert!(
        text.contains("Queued")
            && text.contains("Idle")
            && text.contains("methods (3): validate, build_default, touch_self")
            && text.contains("impls: Validatable"),
        "missing enum variants, methods, or trait impls:\n{text}"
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

    // Verify artifact refs resolve
    let shape_disp = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["ReadRequest"] }),
        )
        .await;
    let shape_handle = shape_disp.artifact.as_deref().expect("shape artifact");
    verify_artifact_refs(&hub, shape_handle, &["E1", "E2", "E3"]).await;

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
    // Shared items excluded in diff mode
    assert!(
        !diff_text.contains("\nsharedKey |")
            && !diff_text.contains("\nshared_helper |")
            && !diff_text.contains("\nmode |"),
        "shared items must be hidden when include=diff:\n{diff_text}"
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

    hub.shutdown().await;
}
