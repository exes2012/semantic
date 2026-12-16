use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use semantic::format::render_compact;
use semantic::hub::Hub;
use semantic::investigate::FactIndex;
use semantic::mcp::{handle_tool_call_with_cache, tool_schemas};
use semantic::session_cache::SessionWorkingSet;
use semantic::types::AgentResultExt;

fn create_connect_fixture(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"connect_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    // src/a.rs:
    // 1: use crate::b::{b_step, SessionA, SessionB, FlagKind};
    // 2: pub fn a_entry() {
    // 3:     b_step();
    // 4: }
    // 5: pub fn ambig_caller(use_a: bool) {
    // 6:     if use_a { let s = SessionA; s.replace(); } else { let s = SessionB; s.replace(); }
    // 7: }
    // 8: pub fn stop_left() { let _ = SessionA::new(); }
    // 9: pub fn stop_right() { let _ = SessionA::new(); }
    // 10: pub fn prod_source() {}
    // 11: pub fn prod_sink() {}
    // 12: #[cfg(test)]
    // 13: mod tests {
    // 14:     use super::*;
    // 15:     #[test]
    // 16:     fn bridge_in_test() {
    // 17:         prod_source();
    // 18:         prod_sink();
    // 19:     }
    // 20: }
    fs::write(
        root.join("src/a.rs"),
        r#"use crate::b::{b_step, new, SessionA, SessionB, FlagKind};
pub fn a_entry() {
    b_step();
}
pub fn ambig_caller(use_a: bool) {
    if use_a { let s = SessionA; s.replace(); } else { let s = SessionB; s.replace(); }
}
pub fn stop_left() { new(); }
pub fn stop_right() { new(); }
pub fn clone_left() { let a = ext_a(); a.clone(); }
pub fn clone_right() { let b = ext_b(); b.clone(); }
pub fn prod_source() {}
pub fn prod_sink() {}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bridge_in_test() {
        prod_source();
        prod_sink();
    }
}
"#,
    )
    .unwrap();

    // src/b.rs:
    // 1: pub fn b_step() {
    // 2:     c_leaf();
    // 3: }
    // 4: pub fn c_leaf() {}
    // 5: pub struct SessionA;
    // 6: impl SessionA {
    // 7:     pub fn new() -> Self { SessionA }
    // 8:     pub fn replace(&self) { c_leaf(); }
    // 9: }
    // 10: pub struct SessionB;
    // 11: impl SessionB {
    // 12:     pub fn replace(&self) {}
    // 13: }
    // 14: pub enum FlagKind {
    // 15:     HasWallDemo,
    // 16: }
    // 17: pub fn check_flag(f: FlagKind) -> bool {
    // 18:     matches!(f, FlagKind::HasWallDemo)
    // 19: }
    // 20: pub fn d1() { d2(); }
    // 21: pub fn d2() { d3(); }
    // 22: pub fn d3() { d4(); }
    // 23: pub fn d4() { d5(); }
    // 24: pub fn d5() { d6(); }
    // 25: pub fn d6() {}
    fs::write(
        root.join("src/b.rs"),
        r#"pub fn b_step() {
    c_leaf();
}
pub fn c_leaf() {}
pub struct SessionA;
impl SessionA {
    pub fn clone(&self) -> Self { SessionA }
    pub fn replace(&self) { c_leaf(); }
}
pub fn new() {}
pub struct SessionB;
impl SessionB {
    pub fn replace(&self) {}
}
pub enum FlagKind {
    HasWallDemo,
}
pub fn check_flag(f: FlagKind) -> bool {
    match f {
        FlagKind::HasWallDemo => true,
    }
}
pub fn d1() { d2(); }
pub fn d2() { d3(); }
pub fn d3() { d4(); }
pub fn d4() { d5(); }
pub fn d5() { d6(); }
pub fn d6() {}
"#,
    )
    .unwrap();

    fs::write(
        root.join("src/lib.rs"),
        "pub mod a;\npub mod b;\n",
    )
    .unwrap();

    fs::write(
        root.join("rules.yaml"),
        "rules:\n  - name: wall\n    when: [has_wall_demo]\n",
    )
    .unwrap();
}

#[tokio::test]
async fn connect_chain_ambiguity_stop_list_heuristic_unresolved_budget_and_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_connect_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();
    let session_cache = SessionWorkingSet::new();

    // 1. Cross-file chain a_entry -> b_step -> c_leaf: both edges SYNTACTIC with path:line
    let rpc1 = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(1),
        json!({
            "name": "read",
            "arguments": {
                "view": "connect",
                "targets": ["a_entry", "c_leaf"]
            }
        }),
    )
    .await;
    assert_eq!(rpc1["result"]["isError"], false);
    let text1 = rpc1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text1.contains("a_entry")
            && text1.contains("b_step")
            && text1.contains("c_leaf")
            && text1.contains("src/a.rs")
            && text1.contains("src/b.rs")
            && text1.contains("SYNTACTIC")
            && text1.contains("2 hops, all SYNTACTIC")
            && text1.contains("[E1]")
            && text1.contains("[E2]")
            && text1.contains("[E3]")
            && text1.contains("index: 3 rust, 0 csharp, 0 ts/js, 2 config files;"),
        "unexpected connect chain output:\n{text1}"
    );

    // Must NOT be deduplicated by session cache when called a second time with identical args
    let rpc1_again = handle_tool_call_with_cache(
        &hub,
        Some(&session_cache),
        json!(2),
        json!({
            "name": "read",
            "arguments": {
                "view": "connect",
                "targets": ["a_entry", "c_leaf"]
            }
        }),
    )
    .await;
    let text1_again = rpc1_again["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !text1_again.contains("Unchanged since earlier read"),
        "connect view must never be session-deduped:\n{text1_again}"
    );
    assert!(text1_again.contains("b_step"));

    // 2. Ambiguity: two `fn replace` in SessionA & SessionB -> AMBIGUOUS(2)
    let ambig = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["ambig_caller", "SessionA::replace"]
            }),
        )
        .await;
    assert!(!ambig.is_error(), "{}", ambig.summary);
    let ambig_text = render_compact("read", &ambig);
    assert!(
        ambig_text.contains("AMBIGUOUS(2)"),
        "expected AMBIGUOUS(2) for two impls of replace:\n{ambig_text}"
    );

    // 3. Stop list: path only through new() or clone() is NOT traversed
    let stop = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["stop_left", "stop_right"]
            }),
        )
        .await;
    assert!(!stop.is_error(), "{}", stop.summary);
    let stop_text = render_compact("read", &stop);
    assert!(
        stop_text.contains("unreachable: stop_left, stop_right (no path within depth 4)"),
        "expected stop_left/stop_right unreachable through new():\n{stop_text}"
    );

    let stop_clone = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["clone_left", "clone_right"]
            }),
        )
        .await;
    assert!(!stop_clone.is_error(), "{}", stop_clone.summary);
    let stop_clone_text = render_compact("read", &stop_clone);
    assert!(
        stop_clone_text.contains("unreachable: clone_left, clone_right (no path within depth 4)"),
        "expected clone_left/clone_right unreachable through clone():\n{stop_clone_text}"
    );

    // Terminal stop-name itself can still be an endpoint
    let stop_term = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["stop_left", "src/b.rs::new"]
            }),
        )
        .await;
    assert!(!stop_term.is_error(), "{}", stop_term.summary);
    let stop_term_text = render_compact("read", &stop_term);
    assert!(
        stop_term_text.contains("new") && stop_term_text.contains("SYNTACTIC"),
        "terminal stop-name should still connect as endpoint:\n{stop_term_text}"
    );

    // 3b. High-degree cutoff: hub with > 60 callers is not traversed unless terminal
    let mut callers_src = String::from("use crate::b::hub_util;\n");
    for i in 0..62 {
        callers_src.push_str(&format!("pub fn hub_caller_{i}() {{ hub_util(); }}\n"));
    }
    fs::write(root.join("src/hub_spam.rs"), callers_src).unwrap();
    fs::write(
        root.join("src/b.rs"),
        format!("{}\npub fn hub_util() {{}}\n", fs::read_to_string(root.join("src/b.rs")).unwrap()),
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub mod a;\npub mod b;\npub mod hub_spam;\n",
    )
    .unwrap();

    let high_deg_blocked = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["hub_caller_0", "hub_caller_1"]
            }),
        )
        .await;
    assert!(!high_deg_blocked.is_error(), "{}", high_deg_blocked.summary);
    let high_deg_text = render_compact("read", &high_deg_blocked);
    assert!(
        high_deg_text.contains("unreachable: hub_caller_0, hub_caller_1"),
        "expected >60-degree hub_util to block traversal:\n{high_deg_text}"
    );

    let high_deg_terminal = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["hub_caller_0", "hub_util"]
            }),
        )
        .await;
    assert!(!high_deg_terminal.is_error(), "{}", high_deg_terminal.summary);
    let high_deg_term_text = render_compact("read", &high_deg_terminal);
    assert!(
        high_deg_term_text.contains("hub_util") && high_deg_term_text.contains("1 hop, all SYNTACTIC"),
        "high-degree node must still connect when named as terminal:\n{high_deg_term_text}"
    );

    // 4. Key heuristic: YAML `when: [has_wall_demo]` -> FlagKind::HasWallDemo -> check_flag as HEURISTIC
    for key_target in ["\"has_wall_demo\"", "key:has_wall_demo"] {
        let key_res = hub
            .dispatch(
                "read",
                json!({
                    "view": "connect",
                    "targets": [key_target, "check_flag"]
                }),
            )
            .await;
        assert!(!key_res.is_error(), "{}", key_res.summary);
        let key_text = render_compact("read", &key_res);
        assert!(
            key_text.contains("rules.yaml:3")
                && key_text.contains("FlagKind::HasWallDemo")
                && key_text.contains("HEURISTIC")
                && key_text.contains("check_flag"),
            "expected YAML key heuristic connection for {key_target}:\n{key_text}"
        );
    }

    // 5. Unresolved target reported alongside resolved connection
    let unres = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["a_entry", "c_leaf", "DoesNotExist"]
            }),
        )
        .await;
    assert!(!unres.is_error(), "{}", unres.summary);
    let unres_text = render_compact("read", &unres);
    assert!(
        unres_text.contains("b_step")
            && unres_text.contains("unresolved: DoesNotExist (not found in index)"),
        "expected unresolved target report:\n{unres_text}"
    );

    // 6. Budget truncation emits "+N more edges in artifact"
    let trunc = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["d1", "d6"],
                "depth": 6,
                "budget": 320
            }),
        )
        .await;
    assert!(!trunc.is_error(), "{}", trunc.summary);
    let trunc_text = render_compact("read", &trunc);
    assert!(
        trunc_text.contains("more edges in artifact"),
        "expected budget truncation notice:\n{trunc_text}"
    );

    // 7. Artifact round trip: read map and individual E<n>, plus error on bad IDs
    let artifact_handle = trunc
        .artifact
        .clone()
        .expect("artifact handle must be attached");
    assert!(artifact_handle.starts_with("artifact://investigation/"));

    let art_map = hub
        .dispatch("read", json!({ "target": artifact_handle }))
        .await;
    assert!(!art_map.is_error(), "{}", art_map.summary);
    let art_map_text = render_compact("read", &art_map);
    assert!(
        art_map_text.contains("TARGETS:")
            && art_map_text.contains("EVIDENCE MAP")
            && art_map_text.contains("E1")
            && art_map_text.contains("E2"),
        "unexpected artifact map:\n{art_map_text}"
    );

    let art_e2 = hub
        .dispatch("read", json!({ "target": format!("{artifact_handle}/E2") }))
        .await;
    assert!(!art_e2.is_error(), "{}", art_e2.summary);
    let art_e2_text = render_compact("read", &art_e2);
    assert!(
        art_e2_text.contains("E2") && art_e2_text.contains("pub fn d1()"),
        "expected +-3 context lines for E2:\n{art_e2_text}"
    );

    let art_missing = hub
        .dispatch("read", json!({ "target": "artifact://investigation/doesnotexist999" }))
        .await;
    assert!(art_missing.is_error());
    let art_bad_ev = hub
        .dispatch("read", json!({ "target": format!("{artifact_handle}/E999") }))
        .await;
    assert!(art_bad_ev.is_error());

    // 8. excludeTests default hides edges from #[cfg(test)] code, excludeTests=false reveals them
    let test_hidden = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["prod_source", "prod_sink"]
            }),
        )
        .await;
    assert!(!test_hidden.is_error(), "{}", test_hidden.summary);
    let test_hidden_text = render_compact("read", &test_hidden);
    assert!(
        test_hidden_text.contains("unreachable: prod_source, prod_sink"),
        "excludeTests default must hide #[cfg(test)] bridge:\n{test_hidden_text}"
    );

    let test_shown = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["prod_source", "prod_sink"],
                "excludeTests": false
            }),
        )
        .await;
    assert!(!test_shown.is_error(), "{}", test_shown.summary);
    let test_shown_text = render_compact("read", &test_shown);
    assert!(
        test_shown_text.contains("bridge_in_test"),
        "excludeTests=false should include #[cfg(test)] bridge:\n{test_shown_text}"
    );

    // 9. Incremental refresh picks up disk edits on next connect call
    std::thread::sleep(Duration::from_millis(25));
    fs::write(
        root.join("src/a.rs"),
        fs::read_to_string(root.join("src/a.rs"))
            .unwrap()
            .replace("pub fn prod_source() {}", "pub fn prod_source() { prod_sink(); }"),
    )
    .unwrap();
    let refreshed = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["prod_source", "prod_sink"]
            }),
        )
        .await;
    let refreshed_text = render_compact("read", &refreshed);
    assert!(
        refreshed_text.contains("prod_sink") && refreshed_text.contains("1 hop, all SYNTACTIC"),
        "expected incremental refresh to pick up new prod_source -> prod_sink call:\n{refreshed_text}"
    );

    // 10. All four investigation views dispatch (no longer stubbed)
    let shape_ok = hub
        .dispatch(
            "read",
            json!({ "view": "shape", "targets": ["SessionA"] }),
        )
        .await;
    assert!(!shape_ok.is_error(), "{}", shape_ok.summary);
    assert!(!shape_ok.summary.contains("not implemented yet"));

    let compare_need_two = hub
        .dispatch(
            "read",
            json!({ "view": "compare", "targets": ["a_entry"] }),
        )
        .await;
    assert!(compare_need_two.is_error());
    assert!(!compare_need_two.summary.contains("not implemented yet"));

    let timeline_ok = hub
        .dispatch(
            "read",
            json!({ "view": "timeline", "target": "a_entry" }),
        )
        .await;
    assert!(!timeline_ok.is_error(), "{}", timeline_ok.summary);
    assert!(!timeline_ok.summary.contains("not implemented yet"));

    // 11. MCP read schema exposes connect/shape/compare/timeline + depth + verify + questions
    let schemas = tool_schemas();
    let read_tool = schemas
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "read")
        .expect("read tool schema");
    let view_desc = read_tool["inputSchema"]["properties"]["view"]["description"]
        .as_str()
        .unwrap();
    for v in ["connect", "shape", "compare", "timeline"] {
        assert!(view_desc.contains(v), "view schema missing {v}: {view_desc}");
    }
    assert_eq!(
        read_tool["inputSchema"]["properties"]["depth"]["type"],
        Value::String("integer".into())
    );
    assert_eq!(
        read_tool["inputSchema"]["properties"]["verify"]["type"],
        Value::String("boolean".into())
    );
    assert_eq!(
        read_tool["inputSchema"]["properties"]["questions"]["type"],
        Value::String("array".into())
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn connect_prefers_peaks_marks_valleys_weak_and_keeps_data_flow_strong() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"dir_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        r#"// (a1) Peak (3 hops) vs shorter valley (2 hops) within depth=4
pub fn peak_short_util() {}
pub fn p_left() { peak_short_util(); }
pub fn p_right() { peak_short_util(); }
pub fn p_mid() { p_right(); }
pub fn p_orch() {
    p_left();
    p_mid();
}

// (a2) Deeper peak (5 hops, found at depth+2=6) vs shorter 2-hop valley
pub fn d_shared_util() {}
pub fn d_left() { d_shared_util(); }
pub fn d_right() { d_shared_util(); }
pub fn d_a2() { d_left(); }
pub fn d_a1() { d_a2(); }
pub fn d_b1() { d_right(); }
pub fn d_orch() {
    d_a1();
    d_b1();
}

// (b) Valley only (shared callee + shared field read)
pub fn v_shared_dep() {}
pub fn v_left() { v_shared_dep(); }
pub fn v_right() { v_shared_dep(); }

pub struct ReadOnlyCfg {
    pub mode: u32,
}
pub fn cfg_reader_a(c: &ReadOnlyCfg) -> u32 { c.mode }
pub fn cfg_reader_b(c: &ReadOnlyCfg) -> u32 { c.mode }

// (c) Data flow: writer -> field -> reader and constructor -> field -> reader
pub struct PipeState {
    pub value: i32,
}
pub fn flow_writer(s: &mut PipeState) { s.value = 42; }
pub fn flow_reader(s: &PipeState) -> i32 { s.value }

pub struct BuiltPacket {
    pub tag: u32,
}
pub fn packet_ctor() -> BuiltPacket {
    BuiltPacket { tag: 7 }
}
pub fn packet_consumer(p: &BuiltPacket) -> u32 { p.tag }
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // (a1) Peak within depth beats 2-hop valley and renders common ancestor first
    let peak_within = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["p_left", "p_right"]
            }),
        )
        .await;
    assert!(!peak_within.is_error(), "{}", peak_within.summary);
    let peak_text = render_compact("read", &peak_within);
    let peak_tree = peak_text.split("\n\n").next().unwrap_or(&peak_text);
    assert!(
        peak_tree.contains("3 hops, all SYNTACTIC")
            && !peak_tree.contains("peak_short_util")
            && !peak_tree.contains("WEAK")
            && peak_tree.contains("\np_orch  src/lib.rs:")
            && peak_tree.contains("calls p_left")
            && peak_tree.contains("calls p_mid")
            && peak_text.contains("calls: peak_short_util :3"),
        "expected peak p_orch rendered first over shorter valley:\n{peak_text}"
    );

    let peak_tree_only = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["p_left", "p_right"],
                "include": "tree"
            }),
        )
        .await;
    assert!(!peak_tree_only.is_error(), "{}", peak_tree_only.summary);
    let peak_tree_only_text = render_compact("read", &peak_tree_only);
    assert!(
        !peak_tree_only_text.contains("peak_short_util")
            && !peak_tree_only_text.contains("calls:"),
        "include='tree' must suppress body summaries:\n{peak_tree_only_text}"
    );

    // (a2) Deep peak (5 hops) found via depth+2 retry instead of falling back to 2-hop valley
    let deep_peak = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["d_left", "d_right"],
                "depth": 4
            }),
        )
        .await;
    assert!(!deep_peak.is_error(), "{}", deep_peak.summary);
    let deep_text = render_compact("read", &deep_peak);
    let deep_tree = deep_text.split("\n\n").next().unwrap_or(&deep_text);
    assert!(
        deep_tree.contains("5 hops, all SYNTACTIC")
            && !deep_tree.contains("d_shared_util")
            && !deep_tree.contains("WEAK")
            && deep_tree.contains("\nd_orch  src/lib.rs:")
            && deep_tree.contains("calls d_a1")
            && deep_tree.contains("calls d_b1"),
        "expected 5-hop peak d_orch found via depth+2 over 2-hop valley:\n{deep_text}"
    );

    // (b1) Valley only (calls) -> labeled 'via shared dependency' and WEAK
    let call_valley = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["v_left", "v_right"]
            }),
        )
        .await;
    assert!(!call_valley.is_error(), "{}", call_valley.summary);
    let call_valley_text = render_compact("read", &call_valley);
    assert!(
        call_valley_text.contains("2 hops, all WEAK")
            && call_valley_text.contains("via shared dependency v_shared_dep")
            && call_valley_text.contains("WEAK"),
        "expected call valley with shared dependency + WEAK:\n{call_valley_text}"
    );

    // (b2) Valley only (reader -> field <- reader) -> 'via shared dependency' and WEAK
    let read_valley = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["cfg_reader_a", "cfg_reader_b"]
            }),
        )
        .await;
    assert!(!read_valley.is_error(), "{}", read_valley.summary);
    let read_valley_text = render_compact("read", &read_valley);
    assert!(
        read_valley_text.contains("2 hops, all WEAK")
            && read_valley_text.contains("via shared dependency ReadOnlyCfg::mode")
            && read_valley_text.contains("WEAK"),
        "expected shared-field-read valley with WEAK:\n{read_valley_text}"
    );

    // (c1) Data flow writer -> field -> reader is NOT a valley (checked in both directions)
    for pair in [
        json!(["flow_writer", "flow_reader"]),
        json!(["flow_reader", "flow_writer"]),
    ] {
        let flow = hub
            .dispatch("read", json!({ "view": "connect", "targets": pair }))
            .await;
        assert!(!flow.is_error(), "{}", flow.summary);
        let flow_text = render_compact("read", &flow);
        assert!(
            flow_text.contains("2 hops, all SYNTACTIC")
                && flow_text.contains("writes PipeState::value")
                && flow_text.contains("read by flow_reader")
                && !flow_text.contains("WEAK")
                && !flow_text.contains("via shared dependency"),
            "writer->field->reader must be DOWN-consistent without valley:\n{flow_text}"
        );
    }

    // (c2) Data flow constructor -> field -> reader is NOT a valley
    for pair in [
        json!(["packet_ctor", "packet_consumer"]),
        json!(["packet_consumer", "packet_ctor"]),
    ] {
        let ctor = hub
            .dispatch("read", json!({ "view": "connect", "targets": pair }))
            .await;
        assert!(!ctor.is_error(), "{}", ctor.summary);
        let ctor_text = render_compact("read", &ctor);
        assert!(
            ctor_text.contains("2 hops, all SYNTACTIC")
                && ctor_text.contains("constructs BuiltPacket::tag")
                && ctor_text.contains("read by packet_consumer")
                && !ctor_text.contains("WEAK")
                && !ctor_text.contains("via shared dependency"),
            "constructor->field->reader must be DOWN-consistent without valley:\n{ctor_text}"
        );
    }

    hub.shutdown().await;
}

/// Requires `rust-analyzer` in PATH. Run manually with:
/// `cargo test -p semantic --test investigation_connect_tests verify_true_checks_callers_via_rust_analyzer -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn verify_true_checks_callers_via_rust_analyzer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_connect_fixture(root);

    let hub = Hub::discover(Some(root), None).unwrap();
    let res = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["a_entry", "c_leaf"],
                "verify": true
            }),
        )
        .await;
    assert!(!res.is_error(), "{}", res.summary);
    let text = render_compact("read", &res);
    println!("{text}");
    assert!(
        text.contains("PROVEN") || text.contains("unverified"),
        "expected verify=true outcome:\n{text}"
    );
    hub.shutdown().await;
}

/// Read-only measurement against C:\Users\vmnas\source\repos\rust-dxf. Run manually with:
/// `cargo test -p semantic --test investigation_connect_tests measure_rust_dxf_connect_views -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn measure_rust_dxf_connect_views() {
    let dxf_root = Path::new(r"C:\Users\vmnas\source\repos\rust-dxf");
    assert!(dxf_root.is_dir(), "rust-dxf repo missing at {}", dxf_root.display());

    let mut idx = FactIndex::new();
    let cold_started = Instant::now();
    let cold_stats = idx.refresh(dxf_root);
    let cold_ms = cold_started.elapsed().as_millis();
    println!(
        "RUST_DXF_COLD_INDEX files={} (rs={}, cs={}, cfg={}) defs={} occs={} cfg_toks={} skipped={:?} cold_index_ms={}",
        cold_stats.total_files,
        cold_stats.rust_files,
        cold_stats.csharp_files,
        cold_stats.config_files,
        cold_stats.defs,
        cold_stats.occs,
        cold_stats.config_tokens,
        cold_stats.skipped_by_language,
        cold_ms
    );

    let hub = Hub::discover(Some(dxf_root), None).unwrap();

    let res1 = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["handle_eval", "notify_local_mutation"]
            }),
        )
        .await;
    assert!(!res1.is_error(), "{}", res1.summary);
    let d1 = res1.data.as_ref().unwrap();
    let t1 = &d1["timings"];
    let rendered1 = d1["content"].as_str().unwrap();
    println!(
        "CONNECT_1_TIMINGS indexMs={} graphBuildMs={} graphCached={} totalMs={}",
        t1["indexMs"], t1["graphBuildMs"], t1["graphCached"], t1["totalMs"]
    );
    println!("=== CONNECT 1 ===\n{rendered1}\n=== END CONNECT 1 ===");

    let res2 = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["\"has_wall_demo\"", "evaluate_model_facts", "materialize_project_sheets"]
            }),
        )
        .await;
    assert!(!res2.is_error(), "{}", res2.summary);
    let d2 = res2.data.as_ref().unwrap();
    let t2 = &d2["timings"];
    let rendered2 = d2["content"].as_str().unwrap();
    println!(
        "CONNECT_2_TIMINGS indexMs={} graphBuildMs={} graphCached={} totalMs={}",
        t2["indexMs"], t2["graphBuildMs"], t2["graphCached"], t2["totalMs"]
    );
    println!("=== CONNECT 2 ===\n{rendered2}\n=== END CONNECT 2 ===");

    let shape_res = hub
        .dispatch(
            "read",
            json!({
                "view": "shape",
                "targets": ["ProjectSpec", "WorkAssignmentSpec"]
            }),
        )
        .await;
    assert!(!shape_res.is_error(), "{}", shape_res.summary);
    let ds = shape_res.data.as_ref().unwrap();
    let ts = &ds["timings"];
    let shape_rendered = ds["content"].as_str().unwrap();
    println!(
        "SHAPE_TIMINGS indexMs={} totalMs={} chars={}",
        ts["indexMs"], ts["totalMs"], shape_rendered.chars().count()
    );
    println!("=== SHAPE ===\n{shape_rendered}\n=== END SHAPE ===");

    let timeline_res = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "handle_eval"
            }),
        )
        .await;
    assert!(!timeline_res.is_error(), "{}", timeline_res.summary);
    let dt = timeline_res.data.as_ref().unwrap();
    let tt = &dt["timings"];
    let timeline_rendered = dt["content"].as_str().unwrap();
    println!(
        "TIMELINE_TIMINGS indexMs={} totalMs={} chars={}",
        tt["indexMs"], tt["totalMs"], timeline_rendered.chars().count()
    );
    println!("=== TIMELINE ===\n{timeline_rendered}\n=== END TIMELINE ===");

    hub.shutdown().await;
}

#[tokio::test]
async fn connect_resolves_const_targets_and_screaming_case_use_edges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("cs")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"const_connect_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/audio.rs"),
        r#"pub const ENGINE_CHANNELS: usize = 2;

pub fn open_audio_stream() -> usize {
    let count = ENGINE_CHANNELS;
    count
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("cs/EngineConfig.cs"),
        r#"namespace Demo;

public class EngineConfig
{
    public const int MAX_AUDIO_FRAMES = 512;

    public int ReadFrames()
    {
        return MAX_AUDIO_FRAMES;
    }
}
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    let rust_res = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["open_audio_stream", "ENGINE_CHANNELS"]
            }),
        )
        .await;
    assert!(!rust_res.is_error(), "{}", rust_res.summary);
    let rust_text = render_compact("read", &rust_res);
    assert!(
        rust_text.contains("open_audio_stream")
            && rust_text.contains("uses ENGINE_CHANNELS")
            && rust_text.contains("1 hop, all SYNTACTIC"),
        "expected SCREAMING_CASE TypeUse edge to ENGINE_CHANNELS:\n{rust_text}"
    );

    let cs_res = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["EngineConfig::ReadFrames", "MAX_AUDIO_FRAMES"]
            }),
        )
        .await;
    assert!(!cs_res.is_error(), "{}", cs_res.summary);
    let cs_text = render_compact("read", &cs_res);
    assert!(
        cs_text.contains("EngineConfig::ReadFrames")
            && cs_text.contains("uses EngineConfig::MAX_AUDIO_FRAMES")
            && cs_text.contains("1 hop, all SYNTACTIC"),
        "expected C# SCREAMING_CASE TypeUse edge to MAX_AUDIO_FRAMES:\n{cs_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn connect_renders_def_spans_body_summaries_budget_and_auto_config_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"v1b_connect_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/edit.rs"),
        r#"use std::collections::HashMap;
use std::path::PathBuf;

pub struct Session { pub dirty: bool }
impl Session {
    pub fn checkpoint(&self, _tag: &str) {}
    pub fn replace(&mut self) {}
}

pub fn solve_with_profile_templates_and_catalog() {}
pub fn step_c() {}
pub fn step_d() {}
pub fn step_e() {}
pub fn step_f() {}
pub fn step_g() {}
pub fn step_h() {}
pub fn step_i() {}
pub fn classify_mutating_mcp_call() {
    notify_local_mutation();
}
pub fn notify_local_mutation() {
    cloud_push();
}
pub fn cloud_push() {}

pub fn handle_eval(
    args: &HashMap<String, String>,
    session: &mut Session,
    opt: Option<&str>,
) -> Result<(), &'static str> {
    let _p = PathBuf::from("x");
    let _msg = format!("hi");
    let _ = opt.as_ref().map(|s| s.to_owned()).unwrap_or_default();
    let _f = args.get("file");
    let _y = args.get("yaml");
    let _d = &args["dry_run"];
    let _s = args.get("strict");
    let _pr = args.get("profile");
    if _f.is_none() {
        return Err("missing file");
    }
    session.checkpoint("before");
    solve_with_profile_templates_and_catalog();
    session.replace();
    session.dirty = true;
    session.checkpoint("after");
    step_c();
    step_d();
    step_e();
    step_f();
    step_g();
    step_h();
    step_i();
    let _inner = || -> Result<(), &'static str> {
        return Ok(());
    };
    classify_mutating_mcp_call();
    check_ok()?;
    Ok(())
}

fn check_ok() -> Result<(), &'static str> {
    Ok(())
}

pub enum GateKind {
    HasWallDemo,
}
pub fn check_gate(g: GateKind) -> bool {
    match g {
        GateKind::HasWallDemo => true,
    }
}
"#,
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod edit;\n").unwrap();
    fs::write(
        root.join("rules.yaml"),
        "rules:\n  - when: [has_wall_demo]\n  - eval_profile: handle_eval\n",
    )
    .unwrap();
    fs::write(
        root.join("extra.json"),
        "{\n  \"handleEval\": true,\n  \"other\": \"handle_eval\"\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("more.toml"),
        "[handlers]\nhandle_eval = \"on\"\nsecond_handle_eval = true\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Spans rendered (`path:start-end`), call-site `(@:line)` preserved, and full body summary
    let res = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["handle_eval", "notify_local_mutation"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!res.is_error(), "{}", res.summary);
    let text = render_compact("read", &res);
    assert!(
        text.contains("handle_eval  src/edit.rs:26-60  [E1]")
            && text.contains("calls classify_mutating_mcp_call  src/edit.rs:18-20 (@:57)")
            && text.contains("calls notify_local_mutation  src/edit.rs:21-23 (@:19)"),
        "expected definition spans path:start-end + (@:line) call-site in connect:\n{text}"
    );
    assert!(
        text.contains("handle_eval  src/edit.rs:26-60\n  calls: session.checkpoint :42, solve_with_profile_templates_and_catalog :43, session.replace :44, step_c :47, step_d :48, step_e :49, step_f :50, step_g :51 …")
            && text.contains("  when: if _f.is_none() :39")
            && text.contains("  sets: session.dirty = true :45")
            && text.contains("  keys: file, yaml, dry_run, strict, profile   writes: session.dirty   exits: return ×1, ? ×1"),
        "unexpected body summary formatting/filtering/dedup/max-8:\n{text}"
    );
    for trivial in ["PathBuf::from", "format!", "as_ref", "unwrap_or_default"] {
        assert!(
            !text.contains(trivial),
            "trivial call {trivial} must be omitted from body summary:\n{text}"
        );
    }
    // Auto config keys (HEURISTIC, max 3) attached without quoting handle_eval
    assert!(
        text.contains("config (HEURISTIC):")
            && text.contains("extra.json:2")
            && text.contains("extra.json:3")
            && text.contains("more.toml:2")
            && !text.contains("rules.yaml:3"),
        "expected max 3 auto config hits for handle_eval:\n{text}"
    );
    let cfg_hit_count = text
        .lines()
        .skip_while(|l| !l.starts_with("config (HEURISTIC):"))
        .skip(1)
        .take_while(|l| l.starts_with("  handle_eval -> "))
        .count();
    assert!(
        (1..=3).contains(&cfg_hit_count),
        "expected <= 3 auto config hits per target, got {cfg_hit_count}:\n{text}"
    );

    // 2. Budget overflow: terminals fit BEFORE path-node summary; overflow goes to artifact
    let tight = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["handle_eval", "notify_local_mutation"],
                "budget": 900
            }),
        )
        .await;
    assert!(!tight.is_error(), "{}", tight.summary);
    let tight_text = render_compact("read", &tight);
    assert!(
        tight_text.contains("handle_eval  src/edit.rs:26-60\n  calls:")
            && tight_text.contains("notify_local_mutation  src/edit.rs:21-23")
            && !tight_text.contains("classify_mutating_mcp_call  src/edit.rs:18-20\n  calls:")
            && tight_text.contains("more in artifact"),
        "expected terminal summaries before overflowing path-node summary:\n{tight_text}"
    );
    let art_handle = tight.artifact.as_deref().expect("artifact handle");
    let art_map = render_compact("read", &hub.dispatch("read", json!({ "target": art_handle })).await);
    assert!(
        art_map.contains("body-summary") && art_map.contains("classify_mutating_mcp_call"),
        "overflowed path-node summary must exist in artifact:\n{art_map}"
    );

    // 3. Unquoted config key target (`has_wall_demo`) connects to `check_gate` as HEURISTIC
    let unquoted = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["has_wall_demo", "check_gate"]
            }),
        )
        .await;
    assert!(!unquoted.is_error(), "{}", unquoted.summary);
    let unquoted_text = render_compact("read", &unquoted);
    assert!(
        unquoted_text.contains("rules.yaml:2")
            && unquoted_text.contains("GateKind::HasWallDemo")
            && unquoted_text.contains("HEURISTIC")
            && unquoted_text.contains("check_gate"),
        "expected unquoted config key connect path:\n{unquoted_text}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn connect_body_summaries_include_when_sets_guarded_calls_and_bom_json() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("static/data")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"v3_connect_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    // DERIVATION: prepare_render lines: L9 fn, L10 if !dry_run, L11 dispatch_frame(),
    // L13 if uses_external, L14 player.settle_seconds = EXTERNAL_SETTLE_SECONDS,
    // L17 settle_seconds: EXTERNAL_SETTLE_SECONDS, L20 finish_render(opts)
    fs::write(
        root.join("src/render.rs"),
        r#"pub const EXTERNAL_SETTLE_SECONDS: u64 = 5;

pub struct RenderOptions { pub settle_seconds: u64, pub dry_run: bool }
pub struct Player { pub settle_seconds: u64 }

pub fn dispatch_frame() {}
pub fn finish_render(_opts: RenderOptions) {}

pub fn prepare_render(dry_run: bool, uses_external: bool, player: &mut Player) {
    if !dry_run {
        dispatch_frame();
    }
    if uses_external {
        player.settle_seconds = EXTERNAL_SETTLE_SECONDS;
    }
    let opts = RenderOptions {
        settle_seconds: EXTERNAL_SETTLE_SECONDS,
        dry_run,
    };
    finish_render(opts);
}
"#,
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod render;\n").unwrap();
    fs::write(
        root.join("static/data/catalog.json"),
        "\u{feff}// catalog header\n{\n  /* block\n     comment */\n  \"prepareRender\": true,\n  \"items\": [\"prepare_render\",],\n}\n",
    )
    .unwrap();

    let mut idx = FactIndex::new();
    let stats = idx.refresh(root);
    assert_eq!(stats.parse_errors, 0, "BOM + JSONC catalog.json must parse with 0 errors");
    assert_eq!(idx.config_tokens("prepare_render").len(), 2);

    let hub = Hub::discover(Some(root), None).unwrap();
    let res = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["prepare_render", "dispatch_frame"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!res.is_error(), "{}", res.summary);
    let text = render_compact("read", &res);
    assert!(
        text.contains("dispatch_frame :11 (if !dry_run)")
            && text.contains("when: if !dry_run :10 · if uses_external :13")
            && text.contains("sets: player.settle_seconds = EXTERNAL_SETTLE_SECONDS :14 · settle_seconds: EXTERNAL_SETTLE_SECONDS :17")
            && text.contains("static/data/catalog.json:5")
            && text.contains("static/data/catalog.json:6"),
        "expected V3 when/sets/guarded-call + BOM catalog hit in connect:\n{text}"
    );
    hub.shutdown().await;
}
