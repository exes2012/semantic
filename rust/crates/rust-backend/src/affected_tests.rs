use std::process::Command as StdCommand;

use serde_json::json;

use super::*;
use crate::git_changes::parse_porcelain_with_renames;
use crate::RustWorkspaceBackend;

fn git_cmd(dir: &Path, args: &[&str]) {
    let out = StdCommand::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(dir: &Path) {
    git_cmd(dir, &["init"]);
    git_cmd(dir, &["config", "user.email", "test@example.com"]);
    git_cmd(dir, &["config", "user.name", "Test User"]);
}

fn mk_pkg(root: &Path, name: &str, deps: Vec<(&str, DepKind)>, test_targets: &[&str]) -> WorkspaceMemberPkg {
    let manifest_dir = normalize_path(&root.join(name));
    let manifest_path = manifest_dir.join("Cargo.toml");
    let mut targets = vec![MemberTarget {
        name: name.to_string(),
        kinds: vec!["lib".to_string()],
        src_path: manifest_dir.join("src/lib.rs"),
    }];
    for t in test_targets {
        targets.push(MemberTarget {
            name: (*t).to_string(),
            kinds: vec!["test".to_string()],
            src_path: manifest_dir.join(format!("tests/{t}.rs")),
        });
    }
    WorkspaceMemberPkg {
        id: format!("id:{name}"),
        name: name.to_string(),
        manifest_path,
        manifest_dir,
        targets,
        deps: deps
            .into_iter()
            .map(|(dep_name, kind)| WorkspaceDepEdge {
                target_pkg_id: format!("id:{dep_name}"),
                kind,
            })
            .collect(),
    }
}

fn mk_changed(root: &Path, rel: &str, exists: bool) -> GitChangedFile {
    mk_changed_with_tracked(root, rel, exists, true)
}

fn mk_changed_with_tracked(root: &Path, rel: &str, exists: bool, tracked: bool) -> GitChangedFile {
    let abs = normalize_path(&root.join(rel));
    GitChangedFile {
        abs_path: abs,
        rel_path: rel.replace('\\', "/"),
        exists,
        tracked,
    }
}

#[test]
fn parses_porcelain_paths_including_deletions_and_renames() {
    let raw = " M a/src/lib.rs\nD  b/tests/old.rs\nR  a/src/from.rs -> b/src/to.rs\n?? \"c/my file.rs\"\n";
    let parsed = parse_porcelain_with_renames(raw);
    assert_eq!(
        parsed,
        vec![
            "a/src/lib.rs",
            "b/tests/old.rs",
            "b/src/to.rs",
            "a/src/from.rs",
            "c/my file.rs",
        ]
    );
}

#[test]
fn compute_affected_plan_handles_transitive_normal_1hop_dev_tests_only_and_root_escalation() {
    let tmp = tempfile::tempdir().unwrap();
    let root = normalize_path(tmp.path());
    // Graph: a <-(normal)- b, a <-(dev)- d <-(normal)- e, c independent
    let graph = WorkspaceGraph {
        workspace_root: root.clone(),
        packages: vec![
            mk_pkg(&root, "a", vec![], &["x"]),
            mk_pkg(&root, "b", vec![("a", DepKind::Normal)], &["x"]),
            mk_pkg(&root, "c", vec![], &["x"]),
            mk_pkg(&root, "d", vec![("a", DepKind::Dev)], &[]),
            mk_pkg(&root, "e", vec![("d", DepKind::Normal)], &[]),
        ],
    };

    // 1. Change in a/src -> runs a, b (normal), d (1-hop dev); NOT c, NOT e (2-hop after dev)
    let p1 = compute_rust_affected_plan(&graph, &[mk_changed(&root, "a/src/lib.rs", true)]);
    assert!(!p1.escalated && !p1.no_changes);
    assert_eq!(p1.full_packages, vec!["a", "b", "d"]);
    assert!(p1.test_targets.is_empty());

    // 2. Change in b/tests/x.rs -> only (b, x)
    let p2 = compute_rust_affected_plan(&graph, &[mk_changed(&root, "b/tests/x.rs", true)]);
    assert!(!p2.escalated);
    assert!(p2.full_packages.is_empty());
    assert_eq!(p2.test_targets, vec![("b".to_string(), "x".to_string())]);

    // 3. Change in b/tests/x/helper.rs -> still only (b, x)
    let p3 = compute_rust_affected_plan(&graph, &[mk_changed(&root, "b/tests/x/helper.rs", true)]);
    assert!(p3.full_packages.is_empty());
    assert_eq!(p3.test_targets, vec![("b".to_string(), "x".to_string())]);

    // 4. Shared helper b/tests/common/mod.rs -> b full tests, NOT reverse dependents
    let p4 = compute_rust_affected_plan(&graph, &[mk_changed(&root, "b/tests/common/mod.rs", true)]);
    assert_eq!(p4.full_packages, vec!["b"]);
    assert!(p4.test_targets.is_empty());

    // 5. Root Cargo.toml -> escalated
    let p5 = compute_rust_affected_plan(&graph, &[mk_changed(&root, "Cargo.toml", true)]);
    assert!(p5.escalated);
    assert!(p5.reason.as_deref().unwrap().contains("Cargo.toml"));

    // 6. Non-Rust root README.md -> no changes
    let p6 = compute_rust_affected_plan(&graph, &[mk_changed(&root, "README.md", true)]);
    assert!(p6.no_changes);

    // 7. Mixed a/src + c/tests/x.rs -> full [a, b, d] + test_targets [(c, x)]
    let p7 = compute_rust_affected_plan(
        &graph,
        &[
            mk_changed(&root, "a/src/lib.rs", true),
            mk_changed(&root, "c/tests/x.rs", true),
        ],
    );
    assert_eq!(p7.full_packages, vec!["a", "b", "d"]);
    assert_eq!(p7.test_targets, vec![("c".to_string(), "x".to_string())]);

    // 8. Untracked Cargo.lock & untracked root Cargo.toml do not escalate; tracked Cargo.lock does
    let p8_untracked_lock = compute_rust_affected_plan(
        &graph,
        &[mk_changed_with_tracked(&root, "Cargo.lock", true, false)],
    );
    assert!(p8_untracked_lock.no_changes && !p8_untracked_lock.escalated);

    let p9_untracked_root_toml = compute_rust_affected_plan(
        &graph,
        &[mk_changed_with_tracked(&root, "Cargo.toml", true, false)],
    );
    assert!(p9_untracked_root_toml.no_changes && !p9_untracked_root_toml.escalated);

    let p10_tracked_lock = compute_rust_affected_plan(
        &graph,
        &[mk_changed_with_tracked(&root, "Cargo.lock", true, true)],
    );
    assert!(p10_tracked_lock.escalated);
    assert!(p10_tracked_lock.reason.as_deref().unwrap().contains("Cargo.lock"));
}

#[test]
fn build_affected_cargo_args_forwards_user_flags() {
    let features = vec!["feat1".to_string()];
    let test_args = vec!["--nocapture".to_string()];
    let opts = CargoRunOptions {
        action: "test",
        crate_info: None,
        packages: &[],
        features: &features,
        all_features: false,
        no_default_features: false,
        target_dir: Some("custom_td"),
        no_run: false,
        test_filter: Some("my_filter"),
        test_target: None,
        bin_target: None,
        doc_tests: false,
        extra_filters: &[],
        test_args: &test_args,
        target_triple: None,
        exclude: &[],
        no_fail_fast: true,
        env_vars: &[],
        offset: 0,
        limit: 50,
        severity_filter: None,
        code_filter: None,
        is_verify: false,
        all_targets: false,
        deny_warnings: false,
        strict_lints: false,
        lib_only: false,
        release: true,
        tests_only: false,
        workspace_all: false,
        jobs: None,
        timeout_secs: None,
        soft_timeout_override: None,
    };

    let full_args = build_affected_cargo_args(
        "test",
        &["a".to_string(), "b".to_string()],
        &[],
        true,
        &opts,
    );
    assert_eq!(
        full_args,
        vec![
            "test", "-p", "a", "-p", "b", "--release", "--features", "feat1",
            "--target-dir", "custom_td", "--no-fail-fast", "--lib", "--bins", "--tests",
            "--", "my_filter", "--nocapture",
        ]
    );

    let test_only_args = build_affected_cargo_args(
        "test",
        &["b".to_string()],
        &["x".to_string()],
        false,
        &opts,
    );
    assert_eq!(
        test_only_args,
        vec![
            "test", "-p", "b", "--release", "--features", "feat1",
            "--target-dir", "custom_td", "--no-fail-fast", "--test", "x",
            "--", "my_filter", "--nocapture",
        ]
    );
}

#[tokio::test]
async fn end_to_end_rust_workspace_affected_tests_and_escalation() {
    let non_git = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(non_git.path().join("src")).unwrap();
    std::fs::write(
        non_git.path().join("Cargo.toml"),
        "[package]\nname = \"nogit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(non_git.path().join("src/lib.rs"), "pub fn x() -> i32 { 1 }\n").unwrap();
    let ng_backend = RustWorkspaceBackend::new(non_git.path().join("Cargo.toml"));
    let ng_res = ng_backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(ng_res.status, "ok");
    assert!(
        ng_res.summary.contains("no changes") && ng_res.summary.contains("not a git"),
        "expected non-git no changes summary, got: {}",
        ng_res.summary
    );

    // Temp workspace: a <- b (b depends on a) + c independent, each with tests/x.rs
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_git_repo(root);
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["a", "b", "c"] {
        std::fs::create_dir_all(root.join(format!("{name}/src"))).unwrap();
        std::fs::create_dir_all(root.join(format!("{name}/tests"))).unwrap();
    }
    std::fs::write(
        root.join("a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 10 }\n#[test] fn a_unit() { assert_eq!(val(), 10); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("a/tests/x.rs"),
        "#[test] fn a_it() { assert!(a::val() >= 10); }\n",
    )
    .unwrap();

    std::fs::write(
        root.join("b/Cargo.toml"),
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\na = { path = \"../a\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b/src/lib.rs"),
        "pub fn double_val() -> i32 { a::val() * 2 }\n#[cfg(test)] mod tests {\n    #[test] fn b_unit() { assert_eq!(super::double_val(), a::val() * 2); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b/tests/x.rs"),
        "#[test] fn b_it() { assert_eq!(b::double_val(), a::val() * 2); }\n",
    )
    .unwrap();

    std::fs::write(
        root.join("c/Cargo.toml"),
        "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/src/lib.rs"),
        "#[test] fn c_must_not_run_on_a_change() { panic!(\"c unit should not run\"); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/tests/x.rs"),
        "#[test] fn c_it_must_not_run() { panic!(\"c integration should not run\"); }\n",
    )
    .unwrap();

    std::fs::write(root.join(".gitignore"), "target/\n").unwrap();
    git_cmd(root, &["add", "."]);
    git_cmd(root, &["commit", "-m", "initial"]);

    // Commit Cargo.lock generated by initial metadata/lock so subsequent builds don't dirty Cargo.lock.
    let _ = StdCommand::new(cargo_binary())
        .current_dir(root)
        .args(["generate-lockfile"])
        .output();
    if root.join("Cargo.lock").exists() {
        git_cmd(root, &["add", "Cargo.lock"]);
        git_cmd(root, &["commit", "-m", "add lockfile"]);
    }

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    // Clean tree -> no changes
    let clean_res = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(clean_res.status, "ok");
    assert!(clean_res.summary.contains("no changes"), "{}", clean_res.summary);

    // 1. Change in a/src -> runs a and b, NOT c (c panics if executed!)
    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 11 }\n#[test] fn a_unit() { assert_eq!(val(), 11); }\n",
    )
    .unwrap();
    let res_a = backend
        .handle_tool("build", json!({ "action": "check_test", "target": "changed" }))
        .await;
    assert_eq!(res_a.status, "ok", "expected a+b to pass without c: {}", res_a.summary);
    let line1_a = res_a.summary.lines().next().unwrap_or("");
    assert!(
        line1_a.starts_with("PARTIAL CHECK (target=changed): ran -p a -p b for 1 changed file(s); not run: 1 other package(s)"),
        "unexpected line 1 for a/src change: {line1_a}"
    );
    let aff_a = &res_a.data.as_ref().unwrap()["affected"];
    assert_eq!(aff_a["changedFiles"], json!(["a/src/lib.rs"]));
    assert_eq!(aff_a["packages"], json!(["a", "b"]));
    assert_eq!(aff_a["escalated"], json!(false));

    // Revert a/src/lib.rs to committed content via file write, then test b/tests/x.rs only
    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 10 }\n#[test] fn a_unit() { assert_eq!(val(), 10); }\n",
    )
    .unwrap();
    // Make b_unit panic to prove ONLY -p b --test x executes!
    std::fs::write(
        root.join("b/src/lib.rs"),
        "pub fn double_val() -> i32 { a::val() * 2 }\n#[cfg(test)] mod tests {\n    #[test] fn b_unit() { panic!(\"b unit must not run\"); }\n}\n",
    )
    .unwrap();
    git_cmd(root, &["add", "b/src/lib.rs"]);
    git_cmd(root, &["commit", "-m", "make b unit fail if invoked"]);

    std::fs::write(
        root.join("b/tests/x.rs"),
        "#[test] fn b_it() { assert_eq!(b::double_val(), a::val() * 2); }\n// touched\n",
    )
    .unwrap();
    let res_b_test = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(
        res_b_test.status, "ok",
        "expected only -p b --test x to run: {}",
        res_b_test.summary
    );
    let line1_b = res_b_test.summary.lines().next().unwrap_or("");
    assert!(
        line1_b.starts_with("PARTIAL CHECK (target=changed): ran -p b --test x for 1 changed file(s); not run: 2 other package(s)"),
        "unexpected line 1 for b/tests/x.rs change: {line1_b}"
    );
    let aff_b = &res_b_test.data.as_ref().unwrap()["affected"];
    assert_eq!(aff_b["testTargets"], json!(["-p b --test x"]));
    assert_eq!(aff_b["escalated"], json!(false));
    assert_eq!(res_b_test.data.as_ref().unwrap()["passed"], json!(1));

    // 3. Make b and c tests pass, then test mixed a/src + c/tests/x.rs (sequential merge) and root Cargo.toml escalation
    std::fs::write(
        root.join("b/src/lib.rs"),
        "pub fn double_val() -> i32 { a::val() * 2 }\n#[cfg(test)] mod tests {\n    #[test] fn b_unit() { assert_eq!(super::double_val(), a::val() * 2); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/src/lib.rs"),
        "#[test] fn c_unit() { assert_eq!(2 + 2, 4); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/tests/x.rs"),
        "#[test] fn c_it() { assert_eq!(3 + 3, 6); }\n",
    )
    .unwrap();
    git_cmd(root, &["add", "."]);
    git_cmd(root, &["commit", "-m", "all pass"]);

    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 12 }\n#[test] fn a_unit() { assert_eq!(val(), 12); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/tests/x.rs"),
        "#[test] fn c_it() { assert_eq!(3 + 3, 6); }\n// touched\n",
    )
    .unwrap();
    let res_mixed = backend
        .handle_tool(
            "build",
            json!({
                "action": "test",
                "target": "changed",
                "arguments": { "testArgs": ["--nocapture"] }
            }),
        )
        .await;
    assert_eq!(res_mixed.status, "ok", "mixed partial failed: {}", res_mixed.summary);
    let line1_mixed = res_mixed.summary.lines().next().unwrap_or("");
    assert!(
        line1_mixed.starts_with("PARTIAL CHECK (target=changed): ran -p a -p b, -p c --test x for 2 changed file(s); not run: 0 other package(s)"),
        "unexpected line 1 for mixed change: {line1_mixed}"
    );
    assert_eq!(res_mixed.data.as_ref().unwrap()["passed"], json!(5));

    git_cmd(root, &["add", "."]);
    git_cmd(root, &["commit", "-m", "commit mixed"]);

    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n# root manifest edit\n",
    )
    .unwrap();
    let res_esc = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(
        res_esc.status, "ok",
        "expected escalated full run to succeed: {}",
        res_esc.summary
    );
    let line1_esc = res_esc.summary.lines().next().unwrap_or("");
    assert!(
        line1_esc.starts_with("FULL RUN (target=changed escalated:"),
        "unexpected line 1 for root Cargo.toml escalation: {line1_esc}"
    );
    let aff_esc = &res_esc.data.as_ref().unwrap()["affected"];
    assert_eq!(aff_esc["escalated"], json!(true));
    assert_eq!(res_esc.data.as_ref().unwrap()["passed"], json!(6));
}

#[tokio::test]
async fn untracked_cargo_lock_and_target_dir_without_gitignore_do_not_escalate() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init_git_repo(root);
    let initial_root_toml = "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n";
    std::fs::write(root.join("Cargo.toml"), initial_root_toml).unwrap();
    for name in ["a", "b", "c"] {
        std::fs::create_dir_all(root.join(format!("{name}/src"))).unwrap();
        std::fs::create_dir_all(root.join(format!("{name}/tests"))).unwrap();
    }
    std::fs::write(
        root.join("a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 10 }\n#[test] fn a_unit() { assert_eq!(val(), 10); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("a/tests/x.rs"),
        "#[test] fn a_it() { assert!(a::val() >= 10); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b/Cargo.toml"),
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\na = { path = \"../a\" }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b/src/lib.rs"),
        "pub fn double_val() -> i32 { a::val() * 2 }\n#[cfg(test)] mod tests {\n    #[test] fn b_unit() { assert_eq!(super::double_val(), a::val() * 2); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b/tests/x.rs"),
        "#[test] fn b_it() { assert_eq!(b::double_val(), a::val() * 2); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/Cargo.toml"),
        "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/src/lib.rs"),
        "#[test] fn c_must_not_run() { panic!(\"c unit should not run\"); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/tests/x.rs"),
        "#[test] fn c_it_must_not_run() { panic!(\"c integration should not run\"); }\n",
    )
    .unwrap();

    // Commit WITHOUT Cargo.lock and WITHOUT .gitignore
    git_cmd(root, &["add", "."]);
    git_cmd(root, &["commit", "-m", "initial without lockfile or gitignore"]);

    // Run cargo once so untracked Cargo.lock and target/ exist on disk
    let warm = StdCommand::new(cargo_binary())
        .current_dir(root)
        .args(["test", "-p", "a"])
        .output()
        .expect("initial cargo test");
    assert!(warm.status.success(), "{}", String::from_utf8_lossy(&warm.stderr));
    assert!(root.join("Cargo.lock").exists(), "expected untracked Cargo.lock");
    assert!(root.join("target").exists(), "expected untracked target/");

    let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

    // 1. No source changes -> 'no changes' even with untracked Cargo.lock + target/
    let clean_res = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(clean_res.status, "ok", "{}", clean_res.summary);
    assert!(clean_res.summary.contains("no changes"), "{}", clean_res.summary);
    assert_eq!(clean_res.data.as_ref().unwrap()["affected"]["escalated"], json!(false));

    // 2. Custom targetDir & CARGO_TARGET_DIR untracked files -> still ignored ('no changes')
    std::fs::create_dir_all(root.join("custom_td/debug")).unwrap();
    std::fs::write(root.join("custom_td/debug/gen.rs"), "pub fn gen() {}\n").unwrap();
    let td_res = backend
        .handle_tool(
            "build",
            json!({ "action": "test", "target": "changed", "arguments": { "targetDir": "custom_td" } }),
        )
        .await;
    assert_eq!(td_res.status, "ok", "{}", td_res.summary);
    assert!(td_res.summary.contains("no changes"), "{}", td_res.summary);
    let _ = std::fs::remove_dir_all(root.join("custom_td"));

    std::fs::create_dir_all(root.join("custom_env_td/debug")).unwrap();
    std::fs::write(root.join("custom_env_td/debug/gen.rs"), "pub fn gen2() {}\n").unwrap();
    let env_td_res = backend
        .handle_tool(
            "build",
            json!({ "action": "test", "target": "changed", "arguments": { "env": { "CARGO_TARGET_DIR": "custom_env_td" } } }),
        )
        .await;
    assert_eq!(env_td_res.status, "ok", "{}", env_td_res.summary);
    assert!(env_td_res.summary.contains("no changes"), "{}", env_td_res.summary);
    let _ = std::fs::remove_dir_all(root.join("custom_env_td"));

    // 3. Change only in a/src (plus nested untracked a/src/sub/extra.rs) -> PARTIAL runs a and b, NOT c
    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 22 }\n#[test] fn a_unit() { assert_eq!(val(), 22); }\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("a/src/sub")).unwrap();
    std::fs::write(root.join("a/src/sub/extra.rs"), "// helper\n").unwrap();
    let partial_a = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(partial_a.status, "ok", "{}", partial_a.summary);
    let line1_a = partial_a.summary.lines().next().unwrap_or("");
    assert!(
        line1_a.starts_with("PARTIAL CHECK (target=changed): ran -p a -p b for 2 changed file(s); not run: 1 other package(s)"),
        "unexpected line1 for a/src + sub: {line1_a}"
    );
    let _ = std::fs::remove_dir_all(root.join("a/src/sub"));
    std::fs::write(
        root.join("a/src/lib.rs"),
        "pub fn val() -> i32 { 22 }\n#[test] fn a_unit() { assert_eq!(val(), 22); }\n",
    )
    .unwrap();
    let partial_a_single = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(partial_a_single.status, "ok", "{}", partial_a_single.summary);
    let line1_a1 = partial_a_single.summary.lines().next().unwrap_or("");
    assert!(
        line1_a1.starts_with("PARTIAL CHECK (target=changed): ran -p a -p b for 1 changed file(s); not run: 1 other package(s)"),
        "unexpected line1 for a/src change: {line1_a1}"
    );
    assert_eq!(partial_a_single.data.as_ref().unwrap()["affected"]["escalated"], json!(false));

    // 4. Commit a + panicking b_unit (still WITHOUT Cargo.lock / .gitignore); change only b/tests/x.rs -> only -p b --test x
    git_cmd(root, &["add", "a/src/lib.rs"]);
    git_cmd(root, &["commit", "-m", "update a"]);
    std::fs::write(
        root.join("b/src/lib.rs"),
        "pub fn double_val() -> i32 { a::val() * 2 }\n#[cfg(test)] mod tests {\n    #[test] fn b_unit() { panic!(\"b unit must not run\"); }\n}\n",
    )
    .unwrap();
    git_cmd(root, &["add", "b/src/lib.rs"]);
    git_cmd(root, &["commit", "-m", "panic b unit"]);
    std::fs::write(
        root.join("b/tests/x.rs"),
        "#[test] fn b_it() { assert_eq!(b::double_val(), a::val() * 2); }\n// edited\n",
    )
    .unwrap();
    let partial_b_test = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(partial_b_test.status, "ok", "{}", partial_b_test.summary);
    let line1_b = partial_b_test.summary.lines().next().unwrap_or("");
    assert!(
        line1_b.starts_with("PARTIAL CHECK (target=changed): ran -p b --test x for 1 changed file(s); not run: 2 other package(s)"),
        "unexpected line1 for b/tests/x.rs change: {line1_b}"
    );
    assert_eq!(partial_b_test.data.as_ref().unwrap()["passed"], json!(1));

    // 5. Trailing newline on tracked root Cargo.toml -> escalated full run
    std::fs::write(
        root.join("b/src/lib.rs"),
        "pub fn double_val() -> i32 { a::val() * 2 }\n#[cfg(test)] mod tests {\n    #[test] fn b_unit() { assert_eq!(super::double_val(), a::val() * 2); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/src/lib.rs"),
        "#[test] fn c_ok() { assert_eq!(1 + 1, 2); }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("c/tests/x.rs"),
        "#[test] fn c_it_ok() { assert_eq!(2 + 2, 4); }\n",
    )
    .unwrap();
    git_cmd(root, &["add", "b/src/lib.rs", "b/tests/x.rs", "c/src/lib.rs", "c/tests/x.rs"]);
    git_cmd(root, &["commit", "-m", "restore passing tests"]);
    std::fs::write(root.join("Cargo.toml"), format!("{initial_root_toml}\n")).unwrap();
    let esc_toml = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(esc_toml.status, "ok", "{}", esc_toml.summary);
    let line1_toml = esc_toml.summary.lines().next().unwrap_or("");
    assert!(
        line1_toml.starts_with("FULL RUN (target=changed escalated: workspace root Cargo.toml changed)"),
        "unexpected root Cargo.toml escalation line1: {line1_toml}"
    );

    // 6. Track Cargo.lock and modify it -> escalated full run
    std::fs::write(root.join("Cargo.toml"), initial_root_toml).unwrap();
    git_cmd(root, &["add", "Cargo.lock"]);
    git_cmd(root, &["commit", "-m", "track lockfile"]);
    let lock_body = std::fs::read_to_string(root.join("Cargo.lock")).unwrap();
    std::fs::write(root.join("Cargo.lock"), format!("{lock_body}\n# lock modified\n")).unwrap();
    let esc_lock = backend
        .handle_tool("build", json!({ "action": "test", "target": "changed" }))
        .await;
    assert_eq!(esc_lock.status, "ok", "{}", esc_lock.summary);
    let line1_lock = esc_lock.summary.lines().next().unwrap_or("");
    assert!(
        line1_lock.starts_with("FULL RUN (target=changed escalated: workspace root Cargo.lock changed)"),
        "unexpected tracked Cargo.lock escalation line1: {line1_lock}"
    );
}
