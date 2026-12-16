use std::fs;
use std::path::Path;

use serde_json::json;

use semantic::hub::Hub;
use semantic::mcp::handle_tool_call_with_cache;
use semantic::routing::{
    degrade_target_line_col, looks_like_file_path, parse_target_line_col_spec,
    parse_target_line_spec, resolve_target_path, route_unit, strip_line_spec, LineSpecParse,
    RouteDecision,
};
use semantic::session_cache::SessionWorkingSet;

fn create_rust_crate(root: &Path, pkg_name: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(root.join("src/lib.rs"), "pub mod a;\npub mod b;\n").unwrap();
}

#[tokio::test]
async fn wave10_exclude_tests_and_content_shaping_params_bust_session_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_crate(root, "w10_cache_params");

    fs::write(root.join("src/a.rs"), "pub fn alpha_prod() -> i32 { 1 }\n").unwrap();
    fs::write(
        root.join("src/b.rs"),
        r#"pub fn beta_prod(x: i32) -> i32 {
    x + 10
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_test_body_marker() {
        assert_eq!(beta_prod(5), 15);
    }
}
"#,
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    // 1. Read B with excludeTests=true (tests omitted), then read B without excludeTests -> tests delivered!
    let r1 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(1),
        json!({
            "name": "read",
            "arguments": { "target": "src/b.rs", "excludeTests": true }
        }),
    )
    .await;
    let t1 = r1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t1.contains("beta_prod") && !t1.contains("unique_test_body_marker"),
        "expected prod code without test body when excludeTests=true:\n{t1}"
    );

    let r2 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(2),
        json!({
            "name": "read",
            "arguments": { "target": "src/b.rs" }
        }),
    )
    .await;
    let t2 = r2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !t2.contains("Unchanged since earlier read") && t2.contains("unique_test_body_marker"),
        "reading without excludeTests after excludeTests=true must deliver test text:\n{t2}"
    );

    // Reading with arguments.excludeTests="true" normalizes to the same key as top-level excludeTests=true -> hits!
    let r3 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(3),
        json!({
            "name": "read",
            "arguments": { "target": "src/b.rs", "arguments": { "excludeTests": "true" } }
        }),
    )
    .await;
    let t3 = r3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t3.contains("Unchanged since earlier read"),
        "normalized arguments.excludeTests=\"true\" should hit prior excludeTests=true entry:\n{t3}"
    );

    // arguments.startLine/endLine differentiate slices cleanly.
    let r4 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(4),
        json!({
            "name": "read",
            "arguments": { "target": "src/b.rs", "arguments": { "startLine": 1, "endLine": 3 } }
        }),
    )
    .await;
    let t4 = r4["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t4.contains("beta_prod") && !t4.contains("unique_test_body_marker"),
        "expected slice 1-3:\n{t4}"
    );

    let r5 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(5),
        json!({
            "name": "read",
            "arguments": { "target": "src/b.rs", "arguments": { "startLine": 5, "endLine": 13 } }
        }),
    )
    .await;
    let t5 = r5["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !t5.contains("Unchanged since earlier read") && t5.contains("unique_test_body_marker"),
        "different arguments.startLine/endLine must not dedup against slice 1-3:\n{t5}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_batch_read_respects_force_dedup_session_and_array_target() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_crate(root, "w10_batch_flags");

    fs::write(
        root.join("src/a.rs"),
        "pub fn alpha_fn() -> &'static str {\n    \"ALPHA_PAYLOAD\"\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/b.rs"),
        "pub fn beta_fn() -> &'static str {\n    \"BETA_PAYLOAD\"\n}\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    // 1. Direct read of B warms default session cache.
    let r1 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(1),
        json!({ "name": "read", "arguments": { "target": "src/b.rs", "view": "content" } }),
    )
    .await;
    assert!(
        r1["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("BETA_PAYLOAD")
    );

    // 2. Batch read [B] with force=true MUST bypass suppression and return full text.
    let r2 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(2),
        json!({
            "name": "read",
            "arguments": { "targets": ["src/b.rs"], "view": "content", "force": true }
        }),
    )
    .await;
    let t2 = r2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t2.contains("BETA_PAYLOAD") && !t2.contains("Unchanged since earlier read"),
        "batch read with force=true must return full text:\n{t2}"
    );

    // 3. Batch read [A] with dedup=false disables dedup reading and recording for every item.
    let r3 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(3),
        json!({
            "name": "read",
            "arguments": { "targets": ["src/a.rs"], "view": "content", "dedup": false }
        }),
    )
    .await;
    assert!(
        r3["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("ALPHA_PAYLOAD")
    );

    // Subsequent read of A without dedup=false must still return full text because dedup=false did not cache A.
    let r4 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(4),
        json!({ "name": "read", "arguments": { "target": "src/a.rs", "view": "content" } }),
    )
    .await;
    let t4 = r4["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t4.contains("ALPHA_PAYLOAD") && !t4.contains("Unchanged since earlier read"),
        "prior batch with dedup=false must not have cached A:\n{t4}"
    );

    // 4. Batch read with distinct session is isolated from default session.
    let r5 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(5),
        json!({
            "name": "read",
            "arguments": { "targets": ["src/b.rs"], "view": "content", "session": "sub-1" }
        }),
    )
    .await;
    let t5 = r5["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t5.contains("BETA_PAYLOAD") && !t5.contains("Unchanged since earlier read"),
        "batch read in isolated session must not hit default session:\n{t5}"
    );

    // 5. Array-valued `target: [...]` with force=true must NOT produce/strip single dedup request.
    let r6 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(6),
        json!({
            "name": "read",
            "arguments": { "target": ["src/b.rs"], "view": "content", "force": true }
        }),
    )
    .await;
    let t6 = r6["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t6.contains("BETA_PAYLOAD") && !t6.contains("Unchanged since earlier read"),
        "array-valued target with force=true must bypass dedup:\n{t6}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_batch_budget_skipped_items_are_not_recorded_in_session_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_crate(root, "w10_budget_skip");

    // Generate two files whose compact output is ~950 chars each so a 1000-char shared budget skips B.
    let mut a_src = String::from("pub fn first_file_marker() -> usize { 1 }\n");
    let mut b_src = String::from("pub fn second_file_marker() -> usize { 2 }\n");
    for i in 0..30 {
        a_src.push_str(&format!("pub const A_LINE_{i:02}: usize = {i};\n"));
        b_src.push_str(&format!("pub const B_LINE_{i:02}: usize = {i};\n"));
    }
    fs::write(root.join("src/a.rs"), &a_src).unwrap();
    fs::write(root.join("src/b.rs"), &b_src).unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    // 1. Batch [A, B] with tight shared budget (1000 chars) delivers A and budgetSkips B.
    let batch = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(1),
        json!({
            "name": "read",
            "arguments": {
                "targets": ["src/a.rs", "src/b.rs"],
                "view": "content",
                "budget": 1000
            }
        }),
    )
    .await;
    let batch_txt = batch["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        batch_txt.contains("first_file_marker")
            && batch_txt.contains("Skipped payload due to shared batch budget")
            && !batch_txt.contains("second_file_marker"),
        "expected A delivered and B budgetSkipped:\n{batch_txt}"
    );

    // 2. Direct read of B with the exact same budget MUST return B's text (NOT "already read").
    let direct_b = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(2),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/b.rs",
                "view": "content",
                "budget": 1000
            }
        }),
    )
    .await;
    let b_txt = direct_b["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        b_txt.contains("second_file_marker") && !b_txt.contains("Unchanged since earlier read"),
        "budgetSkipped item B must NOT be recorded as delivered:\n{b_txt}"
    );

    // 3. Direct read of A (which WAS delivered) with the same budget hits session dedup cleanly.
    let direct_a = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(3),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "view": "content",
                "budget": 1000
            }
        }),
    )
    .await;
    let a_txt = direct_a["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        a_txt.contains("Unchanged since earlier read"),
        "delivered item A should hit dedup on repeat read:\n{a_txt}"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_path_line_col_targets_work_across_views_and_hub_routing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Multi-unit workspace with Rust crate, TS frontend, and .NET project to test both execution and routing/degradation.
    fs::create_dir_all(root.join("crates/x/src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/x\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/x/Cargo.toml"),
        "[package]\nname = \"x_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/x/src/lib.rs"),
        "pub mod a;\n",
    )
    .unwrap();

    // Put `target_sym` at line 14, col 8 (and call-site `target_sym` at line 19, col 5).
    let mut a_lines = Vec::new();
    for i in 1..=12 {
        a_lines.push(format!("// filler line {i}"));
    }
    a_lines.push("/// doc comment".to_string()); // line 13
    a_lines.push("pub fn target_sym(val: i32) -> i32 {".to_string()); // line 14: `target_sym` starts at col 8
    a_lines.push("    val * 3".to_string()); // line 15
    a_lines.push("}".to_string()); // line 16
    a_lines.push(String::new()); // line 17
    a_lines.push("pub fn caller_fn() -> i32 {".to_string()); // line 18
    a_lines.push("    target_sym(7)".to_string()); // line 19: `target_sym` starts at col 5
    a_lines.push("}".to_string()); // line 20
    let a_path = root.join("crates/x/src/a.rs");
    fs::write(&a_path, a_lines.join("\n")).unwrap();

    fs::create_dir_all(root.join("web/src")).unwrap();
    fs::write(root.join("web/package.json"), "{\"name\":\"web\"}\n").unwrap();
    fs::write(root.join("web/tsconfig.json"), "{}\n").unwrap();
    fs::write(root.join("web/src/app.ts"), "export function greet() {}\n").unwrap();

    fs::create_dir_all(root.join("dotnet")).unwrap();
    fs::write(root.join("dotnet/App.csproj"), "<Project Sdk=\"Microsoft.NET.Sdk\" />\n").unwrap();
    fs::write(root.join("dotnet/Program.cs"), "class Program { static void Main() {} }\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. Hub-level target normalization & routing checks (relative + Windows drive letter + TS/C# degradation).
    let parsed_rel = parse_target_line_col_spec("crates/x/src/a.rs:14:11");
    assert_eq!(parsed_rel.path, "crates/x/src/a.rs");
    assert_eq!(parsed_rel.line_spec, LineSpecParse::Valid(14, None));
    assert_eq!(parsed_rel.column, Some(11));

    let abs_a_str = format!("{}:14:11", a_path.to_string_lossy());
    let parsed_abs = parse_target_line_col_spec(&abs_a_str);
    assert_eq!(parsed_abs.path, a_path.to_string_lossy().as_ref());
    assert_eq!(parsed_abs.line_spec, LineSpecParse::Valid(14, None));
    assert_eq!(parsed_abs.column, Some(11));

    assert_eq!(
        parse_target_line_spec("crates/x/src/a.rs:14:11"),
        ("crates/x/src/a.rs", LineSpecParse::Valid(14, None))
    );
    assert_eq!(
        strip_line_spec("crates/x/src/a.rs:14:11"),
        ("crates/x/src/a.rs", Some((14, None)))
    );
    assert!(looks_like_file_path("crates/x/src/a.rs:14:11"));
    assert!(looks_like_file_path("a.rs:14:11"));
    let expected_a = hub.anchor().root.join("crates").join("x").join("src").join("a.rs");
    assert_eq!(
        resolve_target_path(&hub.units(), &hub.anchor().root, "crates/x/src/a.rs:14:11"),
        Some(expected_a)
    );
    assert_eq!(
        degrade_target_line_col(&hub.units(), "web/src/app.ts:1:17").as_deref(),
        Some("web/src/app.ts:1")
    );
    assert_eq!(
        degrade_target_line_col(&hub.units(), "dotnet/Program.cs:1:10").as_deref(),
        Some("dotnet/Program.cs:1")
    );
    assert_eq!(
        degrade_target_line_col(&hub.units(), r"C:\abs\path.rs:14:11").as_deref(),
        Some(r"C:\abs\path.rs:14")
    );
    match route_unit(&hub.units(), root, Some("crates/x/src/a.rs:14:11"), None) {
        RouteDecision::Unit(u) => assert!(u.kind.is_rust(), "expected Rust unit, got {}", u.alias),
        other => panic!("expected Rust unit decision, got {other:?}"),
    }

    // 2. read view=range with relative path:L:C and absolute drive-letter path:L:C -> lines returned.
    for target in ["crates/x/src/a.rs:14:11", abs_a_str.as_str()] {
        let range_res = hub
            .dispatch("read", json!({ "target": target, "view": "range" }))
            .await;
        assert_eq!(
            range_res.status, "ok",
            "view=range failed for {target}: {}",
            range_res.summary
        );
        let data = range_res.data.as_ref().unwrap();
        assert_eq!(data["startLine"], 14);
        assert!(data["content"].as_str().unwrap().contains("target_sym"));
    }

    // 3. File-text views content/outline/auto with path:L:C succeed (degraded cleanly to path:L).
    for view in ["content", "outline", "auto"] {
        let res = hub
            .dispatch("read", json!({ "target": "crates/x/src/a.rs:14:11", "view": view }))
            .await;
        assert_eq!(
            res.status, "ok",
            "view={view} failed for path:L:C: {}",
            res.summary
        );
    }

    // 4. Symbol views (body, signature) on Rust path:L:C resolve the exact symbol via rust-backend!
    let body_res = hub
        .dispatch(
            "read",
            json!({ "target": "crates/x/src/a.rs:14:11", "view": "body" }),
        )
        .await;
    assert_eq!(body_res.status, "ok", "body failed: {}", body_res.summary);
    let body_data = body_res.data.as_ref().unwrap();
    assert_eq!(body_data["name"], "target_sym");
    assert!(body_data["content"].as_str().unwrap().contains("val * 3"));

    let sig_res = hub
        .dispatch(
            "read",
            json!({ "target": "crates/x/src/a.rs:19:7", "view": "signature" }),
        )
        .await;
    assert_eq!(sig_res.status, "ok", "signature failed: {}", sig_res.summary);
    assert_eq!(sig_res.data.as_ref().unwrap()["name"], "target_sym");

    hub.shutdown().await;
}

#[tokio::test]
async fn wave10_arguments_range_bounds_affect_session_cache_for_single_mixed_and_batch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_rust_crate(root, "w10_args_range");

    let mut long_src = String::new();
    for line in 1..=100 {
        long_src.push_str(&format!(
            "pub const LINE_VAL_{line:03}: usize = {line}; // MARKER_{line:03}\n"
        ));
    }
    fs::write(root.join("src/a.rs"), &long_src).unwrap();
    fs::write(root.join("src/b.rs"), "pub fn b_stub() {}\n").unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let cache = SessionWorkingSet::new();

    // (a) Single read with arguments:{startLine:1, endLine:10}, then arguments:{startLine:50, endLine:60}.
    let a1 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(1),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "arguments": { "startLine": 1, "endLine": 10 }
            }
        }),
    )
    .await;
    let t_a1 = a1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t_a1.contains("MARKER_001") && t_a1.contains("MARKER_010") && !t_a1.contains("MARKER_055"),
        "expected lines 1-10:\n{t_a1}"
    );

    let a2 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(2),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "arguments": { "startLine": 50, "endLine": 60 }
            }
        }),
    )
    .await;
    let t_a2 = a2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !t_a2.contains("Unchanged since earlier read")
            && t_a2.contains("MARKER_050")
            && t_a2.contains("MARKER_060"),
        "second arguments range 50-60 must deliver lines 50-60, not dedup:\n{t_a2}"
    );

    // (d) Repeating the exact same arguments range twice -> second IS deduped.
    let a3 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(3),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "arguments": { "startLine": 50, "endLine": 60 }
            }
        }),
    )
    .await;
    let t_a3 = a3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t_a3.contains("Unchanged since earlier read"),
        "repeating exact arguments range 50-60 must dedup:\n{t_a3}"
    );

    // (b) Mixed: first top-level startLine:1, endLine:10, second arguments:{startLine:50, endLine:60}
    //     in a fresh isolated session -> lines 50-60 delivered!
    let b1 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(4),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "session": "mixed-sess",
                "startLine": 1,
                "endLine": 10
            }
        }),
    )
    .await;
    let t_b1 = b1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t_b1.contains("MARKER_001") && t_b1.contains("MARKER_010"));

    let b2 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(5),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "session": "mixed-sess",
                "arguments": { "startLine": 50, "endLine": 60 }
            }
        }),
    )
    .await;
    let t_b2 = b2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !t_b2.contains("Unchanged since earlier read")
            && t_b2.contains("MARKER_050")
            && t_b2.contains("MARKER_060"),
        "mixed top-level 1-10 then arguments 50-60 must deliver lines 50-60:\n{t_b2}"
    );

    // (c) Same disjoint arguments ranges inside batch read(targets=[file]) in an isolated session.
    let c1 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(6),
        json!({
            "name": "read",
            "arguments": {
                "targets": ["src/a.rs"],
                "session": "batch-sess",
                "arguments": { "startLine": 1, "endLine": 10 }
            }
        }),
    )
    .await;
    let t_c1 = c1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(t_c1.contains("MARKER_001") && t_c1.contains("MARKER_010"));

    let c2 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(7),
        json!({
            "name": "read",
            "arguments": {
                "targets": ["src/a.rs"],
                "session": "batch-sess",
                "arguments": { "startLine": 50, "endLine": 60 }
            }
        }),
    )
    .await;
    let t_c2 = c2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        !t_c2.contains("Unchanged since earlier read")
            && t_c2.contains("MARKER_050")
            && t_c2.contains("MARKER_060"),
        "batch read with arguments 50-60 after 1-10 must deliver lines 50-60:\n{t_c2}"
    );

    // Repeating exact batch arguments range dedups cleanly.
    let c3 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(8),
        json!({
            "name": "read",
            "arguments": {
                "targets": ["src/a.rs"],
                "session": "batch-sess",
                "arguments": { "startLine": 50, "endLine": 60 }
            }
        }),
    )
    .await;
    let t_c3 = c3["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t_c3.contains("Unchanged since earlier read"),
        "repeat batch with identical arguments range 50-60 must dedup:\n{t_c3}"
    );

    // Both top-level (1-10) and arguments (50-60) given: top-level wins in both reader and cache key.
    let d1 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(9),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "session": "both-sess",
                "startLine": 1,
                "endLine": 10,
                "arguments": { "startLine": 50, "endLine": 60 }
            }
        }),
    )
    .await;
    let t_d1 = d1["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t_d1.contains("MARKER_001") && t_d1.contains("MARKER_010") && !t_d1.contains("MARKER_055"),
        "reader must honor top-level 1-10 over arguments 50-60:\n{t_d1}"
    );

    let d2 = handle_tool_call_with_cache(
        &hub,
        Some(&cache),
        json!(10),
        json!({
            "name": "read",
            "arguments": {
                "target": "src/a.rs",
                "session": "both-sess",
                "startLine": 1,
                "endLine": 10
            }
        }),
    )
    .await;
    let t_d2 = d2["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        t_d2.contains("Unchanged since earlier read"),
        "cache key must normalize both-present to top-level 1-10:\n{t_d2}"
    );

    hub.shutdown().await;
}
