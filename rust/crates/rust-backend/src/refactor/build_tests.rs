use super::*;

#[tokio::test]
async fn build_configuration_release_on_temp_crate_emits_release_flag() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"rel_arg_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));

    let top_release = backend
        .preview_build_cargo_args(&json!({
            "action": "build",
            "configuration": "release"
        }))
        .await
        .expect("top-level configuration=release");
    assert!(
        top_release.starts_with(&["build".to_string()]) && top_release.contains(&"--release".to_string()),
        "expected cargo build --release args, got: {top_release:?}"
    );

    let nested_release = backend
        .preview_build_cargo_args(&json!({
            "action": "build",
            "arguments": { "configuration": "Release" }
        }))
        .await
        .expect("arguments.configuration=Release");
    assert!(
        nested_release.contains(&"--release".to_string()),
        "expected --release for arguments.configuration='Release', got: {nested_release:?}"
    );

    let debug_build = backend
        .preview_build_cargo_args(&json!({
            "action": "build",
            "configuration": "debug"
        }))
        .await
        .expect("configuration=debug");
    assert!(
        !debug_build.contains(&"--release".to_string()),
        "debug configuration must NOT emit --release, got: {debug_build:?}"
    );
}

#[tokio::test]
async fn test_args_drops_leading_double_dash_with_and_without_filter() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"targs_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));

    for input in [
        json!(["--", "--nocapture"]),
        json!("-- --nocapture"),
        json!(["--nocapture"]),
    ] {
        let no_filter = backend
            .preview_build_cargo_args(&json!({
                "action": "test",
                "arguments": { "testArgs": input }
            }))
            .await
            .expect("preview without filter");
        assert!(
            no_filter.ends_with(&["--".to_string(), "--nocapture".to_string()]),
            "expected trailing [--, --nocapture] for {input}, got: {no_filter:?}"
        );
        assert_eq!(
            no_filter.iter().filter(|a| a.as_str() == "--").count(),
            1,
            "expected exactly one '--' for {input}, got: {no_filter:?}"
        );

        let with_filter = backend
            .preview_build_cargo_args(&json!({
                "action": "test",
                "arguments": { "filter": "smoke_fn", "testArgs": input }
            }))
            .await
            .expect("preview with filter");
        assert!(
            with_filter.ends_with(&[
                "--".to_string(),
                "smoke_fn".to_string(),
                "--nocapture".to_string()
            ]),
            "expected trailing [--, smoke_fn, --nocapture] for {input}, got: {with_filter:?}"
        );
        assert_eq!(
            with_filter.iter().filter(|a| a.as_str() == "--").count(),
            1,
            "expected exactly one '--' with filter for {input}, got: {with_filter:?}"
        );
    }
}

#[tokio::test]
async fn fmt_pre_step_reformats_and_stops_on_fmt_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fmt_pre_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn   add( a : i32 , b : i32 ) -> i32 { a + b }\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));
    let first = backend
        .handle_tool(
            "build",
            json!({
                "action": "check",
                "arguments": { "fmt": true }
            }),
        )
        .await;
    assert_eq!(first.status, "ok", "unexpected check+fmt error: {}", first.summary);
    assert!(
        first.summary.contains("fmt: 1 file(s) reformatted"),
        "expected fmt count in summary: {}",
        first.summary
    );
    assert!(
        first.summary.contains(" [target-dir: ") && first.summary.contains("(from "),
        "expected target-dir tag in summary: {}",
        first.summary
    );
    let formatted_src = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert_eq!(formatted_src.trim(), "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}");

    let second = backend
        .handle_tool(
            "build",
            json!({
                "action": "check",
                "arguments": { "fmt": true }
            }),
        )
        .await;
    assert_eq!(second.status, "ok");
    assert!(
        second.summary.contains("fmt: 0 file(s) reformatted"),
        "expected 0 reformatted on second run: {}",
        second.summary
    );

    std::fs::write(root.join("src/lib.rs"), "pub fn broken( {\n").unwrap();
    let fmt_err = backend
        .handle_tool(
            "build",
            json!({
                "action": "test",
                "arguments": { "fmt": true }
            }),
        )
        .await;
    assert_eq!(fmt_err.status, "error");
    assert!(
        fmt_err.summary.starts_with("cargo fmt failed"),
        "fmt error must short-circuit before running tests: {}",
        fmt_err.summary
    );
    assert_eq!(
        fmt_err.data.as_ref().and_then(|d| d.get("action")).and_then(Value::as_str),
        Some("fmt")
    );
}

#[tokio::test]
async fn target_dir_and_scoped_fmt_and_standalone_test_compile_failure_summaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("a/src")).unwrap();
    std::fs::create_dir_all(root.join("b/src")).unwrap();
    std::fs::write(
        root.join("a/Cargo.toml"),
        "[package]\nname = \"pkg_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("b/Cargo.toml"),
        "[package]\nname = \"pkg_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("a/src/lib.rs"), "pub fn   a( ) -> i32 { 1 }\n").unwrap();
    std::fs::write(root.join("b/src/lib.rs"), "pub fn   b( ) -> i32 { 2 }\n").unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));

    let scoped = backend
        .handle_tool(
            "build",
            json!({
                "action": "check_test",
                "arguments": {
                    "packages": ["pkg_a"],
                    "fmt": true,
                    "targetDir": "custom_tdir"
                }
            }),
        )
        .await;
    assert_eq!(scoped.status, "ok", "scoped check_test failed: {}", scoped.summary);
    assert!(scoped.summary.contains("fmt: 1 file(s) reformatted"), "{}", scoped.summary);
    assert!(
        scoped.summary.contains("/custom_tdir (from targetDir)]"),
        "{}",
        scoped.summary
    );
    assert_eq!(
        scoped.summary.matches("[target-dir:").count(),
        1,
        "combo summary must have one target-dir tag: {}",
        scoped.summary
    );
    assert!(
        std::fs::read_to_string(root.join("b/src/lib.rs"))
            .unwrap()
            .contains("pub fn   b( )"),
        "unrelated crate b must remain unformatted when scoped to pkg_a"
    );

    std::fs::write(root.join("a/src/lib.rs"), "pub fn a() -> i32 { missing_var }\n").unwrap();
    let failed = backend
        .handle_tool(
            "build",
            json!({
                "action": "test",
                "arguments": {
                    "packages": ["pkg_a"],
                    "env": { "CARGO_TARGET_DIR": "env_tdir" }
                }
            }),
        )
        .await;
    assert_eq!(failed.status, "error");
    assert!(
        failed.summary.starts_with("COMPILE FAILED — 0 tests ran:"),
        "expected COMPILE FAILED prefix: {}",
        failed.summary
    );
    assert!(
        failed.summary.contains("/env_tdir (from CARGO_TARGET_DIR)]"),
        "expected CARGO_TARGET_DIR tag: {}",
        failed.summary
    );
}
