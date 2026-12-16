use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::json;

use semantic::format::render_compact;
use semantic::hub::Hub;

fn create_minimal_rust_bin_crate(root: &Path, pkg_name: &str) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
        ),
    )
    .unwrap();
    fs::write(
        root.join("src/main.rs"),
        "mod graph;\nfn main() { println!(\"{}\", graph::answer()); }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn quick_ok() { assert_eq!(super::graph::answer(), 42); }\n    #[test]\n    fn second_ok() { assert_eq!(super::graph::answer() + 1, 43); }\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/graph.rs"),
        "pub fn answer() -> i32 {\n    42\n}\n",
    )
    .unwrap();
}

#[tokio::test]
async fn wave9_rust_build_test_and_release_produces_target_release_binary() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_bin_crate(root, "rel_demo");

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. build(action="build_test", target="quick_ok") must work as Rust alias AND preserve the test filter (1 passed, not 2!).
    let bt = hub
        .dispatch("build", json!({ "action": "build_test", "target": "quick_ok" }))
        .await;
    assert_eq!(
        bt.status, "ok",
        "Rust build_test failed: {}",
        bt.summary
    );
    assert!(
        bt.summary.contains("1 passed"),
        "expected exact filtered test count (1 passed) in build_test summary: {}",
        bt.summary
    );

    // 2. build(action="build", configuration="release") must actually compile into target/release!
    let rel = hub
        .dispatch(
            "build",
            json!({ "action": "build", "configuration": "release" }),
        )
        .await;
    assert_eq!(rel.status, "ok", "release build failed: {}", rel.summary);
    assert!(
        rel.summary.contains("--release"),
        "summary should reflect --release: {}",
        rel.summary
    );
    let bin_name = if cfg!(windows) {
        "rel_demo.exe"
    } else {
        "rel_demo"
    };
    let release_bin = root.join("target").join("release").join(bin_name);
    assert!(
        release_bin.is_file(),
        "expected compiled release binary at {}",
        release_bin.display()
    );
    let debug_bin = root.join("target").join("debug").join(bin_name);
    assert!(
        !debug_bin.is_file() || release_bin.is_file(),
        "release binary must exist in target/release"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave9_read_auto_resolves_rust_sibling_modules_and_enforces_workspace_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_bin_crate(root, "mod_fallback_demo");
    fs::create_dir_all(root.join("src/nested")).unwrap();
    fs::write(
        root.join("src/nested/mod.rs"),
        "pub fn nested_val() -> i32 { 7 }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();

    // 1. src/graph/mod.rs -> src/graph.rs across range, content, outline, and auto.
    for view in ["range", "content", "outline", "auto"] {
        let res = hub
            .dispatch(
                "read",
                json!({ "target": "src/graph/mod.rs", "view": view }),
            )
            .await;
        assert_eq!(
            res.status, "ok",
            "read(view={view}) on src/graph/mod.rs should auto-resolve: {}",
            res.summary
        );
        assert!(
            res.summary.contains("resolved from 'src/graph/mod.rs' -> 'src/graph.rs'"),
            "missing provenance tag for view={view}: {}",
            res.summary
        );
        assert_eq!(
            res.data.as_ref().unwrap()["resolvedTo"].as_str(),
            Some("src/graph.rs")
        );
    }

    // 2. src/nested.rs -> src/nested/mod.rs.
    let rev = hub
        .dispatch("read", json!({ "target": "src/nested.rs", "view": "content" }))
        .await;
    assert_eq!(rev.status, "ok", "src/nested.rs should auto-resolve: {}", rev.summary);
    assert!(rev.data.as_ref().unwrap()["content"]
        .as_str()
        .unwrap()
        .contains("nested_val"));

    // 3. Outside workspace traversal must remain strictly denied.
    let outside_dir = tempfile::tempdir().unwrap();
    fs::write(outside_dir.path().join("secret.rs"), "pub fn s() {}\n").unwrap();
    let escaped = hub
        .dispatch(
            "read",
            json!({
                "target": outside_dir.path().join("secret/mod.rs").to_string_lossy(),
                "view": "content"
            }),
        )
        .await;
    assert_eq!(escaped.status, "error");
    assert!(
        escaped.summary.contains("Access denied") || escaped.summary.contains("outside"),
        "expected boundary rejection, got: {}",
        escaped.summary
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave9_multi_unit_routing_crates_packages_empty_alias_git_autoselect_and_feedback_inference() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    // Initialize git repo so git status auto-selection can be verified cleanly.
    let git_init = Command::new("git")
        .current_dir(root)
        .args(["init", "-q"])
        .status();
    let has_git = git_init.is_ok_and(|s| s.success());

    // Create mixed C# (.sln) + Rust (Cargo.toml) container.
    fs::create_dir_all(root.join("dotnet_app")).unwrap();
    fs::write(
        root.join("dotnet_app/App.sln"),
        "Microsoft Visual Studio Solution File, Format Version 12.00\n",
    )
    .unwrap();
    fs::write(
        root.join("dotnet_app/App.csproj"),
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\n",
    )
    .unwrap();
    fs::write(root.join("dotnet_app/Program.cs"), "class Program {}\n").unwrap();

    let rs_root = root.join("rust_pkg");
    create_minimal_rust_bin_crate(&rs_root, "mixed_rust_crate");

    if has_git {
        let _ = Command::new("git")
            .current_dir(root)
            .args(["config", "user.email", "test@example.com"])
            .status();
        let _ = Command::new("git")
            .current_dir(root)
            .args(["config", "user.name", "Test"])
            .status();
        let _ = Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .status();
        let _ = Command::new("git")
            .current_dir(root)
            .args(["commit", "-q", "-m", "initial"])
            .status();
    }

    let hub = Hub::discover(Some(root), None).unwrap();
    assert!(
        hub.units().len() >= 2,
        "precondition: mixed repo should have >= 2 units, got {:?}",
        hub.units().iter().map(|u| &u.alias).collect::<Vec<_>>()
    );

    // 1. workspace(action="crates") must NOT fail with "spans multiple workspace units".
    let crates_res = hub
        .dispatch("workspace", json!({ "action": "crates" }))
        .await;
    assert_eq!(
        crates_res.status, "ok",
        "workspace(crates) failed in mixed repo: {}",
        crates_res.summary
    );

    // 2. build(action="test", arguments={packages:["mixed_rust_crate"]}) routes to Rust cleanly.
    let pkg_test = hub
        .dispatch(
            "build",
            json!({
                "action": "test",
                "arguments": { "packages": ["mixed_rust_crate"] }
            }),
        )
        .await;
    assert_eq!(
        pkg_test.status, "ok",
        "build(test, packages=[...]) failed in mixed repo: {}",
        pkg_test.summary
    );

    // 3. build(action="test", target="rust_pkg::") strips empty alias tail instead of passing it as test filter!
    let rust_alias = hub
        .units()
        .into_iter()
        .find(|u| u.kind.is_rust())
        .unwrap()
        .alias;
    let empty_tail = hub
        .dispatch(
            "build",
            json!({ "action": "test", "target": format!("{rust_alias}::") }),
        )
        .await;
    assert_eq!(
        empty_tail.status, "ok",
        "build with '<alias>::' failed: {}",
        empty_tail.summary
    );
    assert!(
        empty_tail.summary.contains("2 passed"),
        "expected full crate tests to run (not filtered by '<alias>::'): {}",
        empty_tail.summary
    );

    // 4. Git status auto-selection: modify ONLY a Rust file -> bare build(action="test") auto-selects Rust unit!
    if has_git {
        fs::write(
            rs_root.join("src/graph.rs"),
            "pub fn answer() -> i32 {\n    42 // touched\n}\n",
        )
        .unwrap();
        let auto_test = hub
            .dispatch("build", json!({ "action": "test" }))
            .await;
        assert_eq!(
            auto_test.status, "ok",
            "git-status auto-selected build(test) failed: {}",
            auto_test.summary
        );
        assert!(
            auto_test.summary.contains("auto-selected unit"),
            "expected auto-selected annotation, got: {}",
            auto_test.summary
        );
    }

    // 5. Missing action with feedback message infers action="feedback" instead of returning status.
    let fb = hub
        .dispatch(
            "workspace",
            json!({
                "target": "fallback",
                "arguments": { "tool": "build", "message": "wave9 feedback inference check" }
            }),
        )
        .await;
    assert_eq!(fb.status, "ok", "feedback inference failed: {}", fb.summary);
    assert!(
        fb.summary.to_ascii_lowercase().contains("feedback"),
        "expected feedback confirmation, got: {}",
        fb.summary
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn wave9_create_file_register_mod_supports_rust_2018_sibling_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_bin_crate(root, "reg_mod_demo");
    fs::write(root.join("src/model.rs"), "pub struct Root;\n").unwrap();
    fs::write(
        root.join("src/main.rs"),
        "mod graph;\nmod model;\nfn main() { let _ = (graph::answer(), model::Root); }\n",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).unwrap();
    let created = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/model/expression.rs",
                "mode": "apply",
                "arguments": {
                    "create": true,
                    "registerMod": true,
                    "pubMod": true,
                    "verify": false,
                    "code": "pub fn expr() -> i32 { 9 }\n"
                }
            }),
        )
        .await;
    assert_eq!(
        created.status, "ok",
        "create with registerMod on Rust 2018 sibling failed: {}",
        created.summary
    );
    let model_rs = fs::read_to_string(root.join("src/model.rs")).unwrap();
    assert!(
        model_rs.contains("pub mod expression;"),
        "expected `pub mod expression;` in src/model.rs, got:\n{model_rs}"
    );
    hub.shutdown().await;
}

#[tokio::test]
async fn wave9_bg_build_piggyback_renders_on_next_workspace_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_rust_bin_crate(root, "bg_piggy_demo");

    let hub = Hub::discover(Some(root), None).unwrap();
    rust_backend::bg_build::record_completed_bg_build(
        root,
        rust_backend::bg_build::BgBuildReport {
            label: "cargo test".to_string(),
            artifact: "artifact://build/test123".to_string(),
            exit_code: 0,
            timed_out: false,
            duration_seconds: 12.3,
            summary: "cargo test exited 0 in 12.3s: 5 passed, 0 failed, 0 ignored.".to_string(),
        },
    );

    let st = hub
        .dispatch("workspace", json!({ "action": "status" }))
        .await;
    let compact = render_compact("workspace", &st);
    assert!(
        compact.contains("BG BUILD FINISHED:") && compact.contains("artifact://build/test123"),
        "expected bg build piggyback on workspace(status), got:\n{compact}"
    );

    // Second call must NOT duplicate the drained one-shot notice.
    let st2 = hub
        .dispatch("workspace", json!({ "action": "status" }))
        .await;
    let compact2 = render_compact("workspace", &st2);
    assert!(
        !compact2.contains("BG BUILD FINISHED:"),
        "one-shot bg build notice should not repeat:\n{compact2}"
    );

    hub.shutdown().await;
}
