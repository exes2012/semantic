use super::*;

fn base_opts<'a>(action: &'a str) -> CargoRunOptions<'a> {
    CargoRunOptions {
        action,
        crate_info: None,
        packages: &[],
        features: &[],
        all_features: false,
        no_default_features: false,
        target_dir: None,
        no_run: false,
        test_filter: None,
        test_target: None,
        bin_target: None,
        doc_tests: false,
        extra_filters: &[],
        test_args: &[],
        target_triple: None,
        exclude: &[],
        no_fail_fast: false,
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
        release: false,
        tests_only: false,
        workspace_all: false,
        jobs: None,
        timeout_secs: None,
        soft_timeout_override: None,
    }
}

#[test]
fn build_cargo_args_supports_features_packages_target_dir_no_run_and_fmt() {
    let pkgs = vec!["rdaw-nki".to_string(), "rdaw-ksp".to_string()];
    let feats = vec!["rdaw-ai/mcp".to_string(), "simd".to_string()];
    let mut opts = base_opts("clippy");
    opts.packages = &pkgs;
    opts.features = &feats;
    opts.target_dir = Some("target-main");
    opts.all_targets = true;
    opts.deny_warnings = true;
    assert_eq!(
        build_cargo_args(&opts),
        vec![
            "clippy",
            "-p",
            "rdaw-nki",
            "-p",
            "rdaw-ksp",
            "--features",
            "rdaw-ai/mcp,simd",
            "--target-dir",
            "target-main",
            "--all-targets",
            "--message-format=json",
            "--",
            "-D",
            "warnings",
        ]
    );

    let mut test_nr = base_opts("test");
    test_nr.all_features = true;
    test_nr.no_default_features = true;
    test_nr.no_run = true;
    assert_eq!(
        build_cargo_args(&test_nr),
        vec!["test", "--all-features", "--no-default-features", "--no-run"]
    );

    let fmt_chk = base_opts("fmt_check");
    assert_eq!(
        build_cargo_args(&fmt_chk),
        vec!["fmt", "--all", "--", "--check"]
    );
}

#[test]
fn build_cargo_args_supports_integration_test_target_multiple_filters_and_test_args() {
    let cr = RustCrateInfo {
        name: "dxf-plan".to_string(),
        version: None,
        edition: None,
        root_dir: PathBuf::from("crates/dxf-plan"),
        manifest_path: PathBuf::from("crates/dxf-plan/Cargo.toml"),
        targets: vec![],
    };
    let filters = vec!["arch_guard_a".to_string(), "arch_guard_b".to_string()];
    let test_args = vec!["--nocapture".to_string()];
    let mut opts = base_opts("test");
    opts.crate_info = Some(&cr);
    opts.test_target = Some("it");
    opts.extra_filters = &filters;
    opts.test_args = &test_args;

    assert_eq!(
        build_cargo_args(&opts),
        vec![
            "test",
            "-p",
            "dxf-plan",
            "--test",
            "it",
            "--",
            "arch_guard_a",
            "arch_guard_b",
            "--nocapture",
        ]
    );
}

#[test]
fn build_cargo_args_splits_multi_token_filter_after_double_dash_and_keeps_single_filter_positional() {
    let mut single = base_opts("test");
    single.test_filter = Some("smoke_test");
    assert_eq!(build_cargo_args(&single), vec!["test", "smoke_test"]);

    let mut multi = base_opts("test");
    multi.test_filter = Some("guard_one guard_two");
    assert_eq!(
        build_cargo_args(&multi),
        vec!["test", "--", "guard_one", "guard_two"]
    );

    let mut doc_bin = base_opts("test");
    doc_bin.bin_target = Some("my_cli");
    doc_bin.doc_tests = true;
    assert_eq!(
        build_cargo_args(&doc_bin),
        vec!["test", "--doc", "--bin", "my_cli"]
    );

    let excludes = vec!["dxf-viewer".to_string()];
    let mut wasm_check = base_opts("check");
    wasm_check.target_triple = Some("wasm32-unknown-unknown");
    wasm_check.exclude = &excludes;
    wasm_check.all_targets = true;
    assert_eq!(
        build_cargo_args(&wasm_check),
        vec![
            "check",
            "--workspace",
            "--exclude",
            "dxf-viewer",
            "--target",
            "wasm32-unknown-unknown",
            "--all-targets",
            "--message-format=json",
        ]
    );

    let mut nff = base_opts("test");
    nff.no_fail_fast = true;
    nff.exclude = &excludes;
    assert_eq!(
        build_cargo_args(&nff),
        vec!["test", "--workspace", "--exclude", "dxf-viewer", "--no-fail-fast"]
    );
}

#[test]
fn build_cargo_args_strict_lint_profile_enables_production_clippy_rules() {
    let mut strict = base_opts("clippy");
    strict.strict_lints = true;
    strict.all_targets = false;
    let args = build_cargo_args(&strict);
    assert!(!args.contains(&"--all-targets".to_string()));
    assert!(args.contains(&"clippy::unwrap_used".to_string()));
    assert!(args.contains(&"clippy::expect_used".to_string()));
    assert!(args.contains(&"clippy::panic".to_string()));
    assert!(args.contains(&"clippy::await_holding_lock".to_string()));
    assert!(args.contains(&"warnings".to_string()));
}

#[test]
fn looks_like_missing_clippy_detects_missing_subcommand() {
    assert!(looks_like_missing_clippy("error: no such command: `clippy`"));
    assert!(looks_like_missing_clippy(
        "error: the component 'clippy' is not installed for the toolchain 'stable'"
    ));
    assert!(!looks_like_missing_clippy("error[E0308]: mismatched types"));
}

#[test]
fn build_cargo_args_supports_release_tests_workspace_and_jobs_and_ignores_release_on_fmt() {
    let mut rel = base_opts("build");
    rel.release = true;
    rel.workspace_all = true;
    rel.tests_only = true;
    rel.jobs = Some(4);
    assert_eq!(
        build_cargo_args(&rel),
        vec![
            "build",
            "--workspace",
            "--release",
            "-j",
            "4",
            "--tests",
            "--message-format=json",
        ]
    );

    let mut test_only = base_opts("test");
    test_only.release = true;
    test_only.tests_only = true;
    test_only.workspace_all = true;
    assert_eq!(
        build_cargo_args(&test_only),
        vec!["test", "--workspace", "--release", "--tests"]
    );

    let mut fmt = base_opts("fmt_check");
    fmt.release = true;
    fmt.jobs = Some(4);
    assert_eq!(build_cargo_args(&fmt), vec!["fmt", "--all", "--", "--check"]);
}

#[test]
fn parse_cargo_json_diagnostics_deduplicates_all_targets_repeats() {
    let lib_e0308 = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":false},"message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":5,"column_start":9,"is_primary":true}]}}"#;
    let test_e0308 = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":true},"message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":5,"column_start":9,"is_primary":true}]}}"#;
    let bin_e0599 = r#"{"reason":"compiler-message","target":{"kind":["bin"],"name":"demo"},"profile":{"test":false},"message":{"message":"no method named `is_error` found for struct `AgentResult`","code":{"code":"E0599"},"level":"error","spans":[{"file_name":"src/foo.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
    let test_e0599 = r#"{"reason":"compiler-message","target":{"kind":["bin"],"name":"demo"},"profile":{"test":true},"message":{"message":"no method named `is_error` found for struct `rust_backend::AgentResult`","code":{"code":"E0599"},"level":"error","spans":[{"file_name":"src/foo.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
    let second_line = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":false},"message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":12,"column_start":5,"is_primary":true}]}}"#;

    let stdout = [lib_e0308, test_e0308, bin_e0599, test_e0599, second_line].join("\n");
    let diags = parse_cargo_json_diagnostics(&stdout);
    assert_eq!(diags.len(), 3, "expected 3 deduplicated diagnostics, got: {diags:?}");
    assert_eq!(diags[0]["code"], "E0308");
    assert_eq!(diags[0]["line"], 5);
    assert_eq!(diags[1]["code"], "E0599");
    assert_eq!(diags[1]["line"], 10);
    assert_eq!(diags[2]["code"], "E0308");
    assert_eq!(diags[2]["line"], 12);
}
