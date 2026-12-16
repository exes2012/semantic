use std::path::Path;
use std::time::{Duration, Instant};

use rust_backend::bg_build::{
    current_unix_ms, resolve_remaining_soft_timeout, run_soft_bounded_command,
    run_soft_bounded_command_from, scope_request_started_unix_ms, scope_test_min_soft_timeout_ms,
    spawn_bg_build_continuation_with_initial, wait_bg_builds, SoftBoundedOutcome,
    DEFAULT_MCP_SOFT_TIMEOUT_SECS, MIN_EFFECTIVE_SOFT_TIMEOUT_SECS,
};
use rust_backend::scope_test_verify_timeout_ms;
use rust_backend::build_log::{next_log_id, read_build_log};
use rust_backend::cargo::{build_cargo_args, CargoRunOptions};
use rust_backend::RustWorkspaceBackend;
use serde_json::json;
use tokio::process::Command;

fn create_minimal_crate(root: &Path, name: &str) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn ok() -> i32 {\n    1\n}\n").unwrap();
}

fn slow_sleep_command(marker: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        c.args([
            "/C",
            &format!("echo {marker} & ping -n 30 127.0.0.1 >nul"),
        ]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &format!("echo {marker}; sleep 30")]);
        c
    }
}

#[test]
fn remaining_soft_timeout_uses_165s_from_request_start_and_5s_floor() {
    let base = Duration::from_secs(DEFAULT_MCP_SOFT_TIMEOUT_SECS);
    assert_eq!(base, Duration::from_secs(165));
    assert_eq!(
        resolve_remaining_soft_timeout(base, None),
        Duration::from_secs(165)
    );

    let now_ms = current_unix_ms();
    let thirty_s_ago = now_ms.saturating_sub(30_000);
    let rem = resolve_remaining_soft_timeout(base, Some(thirty_s_ago));
    assert!(
        (134..=136).contains(&rem.as_secs()),
        "expected ~135s remaining from 165s after 30s pre-spawn delay, got {rem:?}"
    );

    let way_past = now_ms.saturating_sub(250_000);
    assert_eq!(
        resolve_remaining_soft_timeout(base, Some(way_past)),
        Duration::from_secs(MIN_EFFECTIVE_SOFT_TIMEOUT_SECS)
    );
}

#[tokio::test]
async fn handoff_deadline_fires_at_soft_budget_measured_from_request_start() {
    scope_test_min_soft_timeout_ms(Some(400), async {
        let req_start = Instant::now();
        let req_started_ms = current_unix_ms();

        // Fake slow pre-spawn delay (e.g. daemon startup + cargo metadata).
        tokio::time::sleep(Duration::from_millis(250)).await;

        // 800ms soft budget from request start - 250ms pre-spawn delay = ~550ms after spawn (> 400ms test floor).
        let outcome = run_soft_bounded_command_from(
            slow_sleep_command("PING_HANDOFF_REQ_START"),
            Some(req_started_ms),
            Duration::from_millis(800),
            Duration::from_secs(30),
            Duration::from_millis(200),
        )
        .await
        .expect("spawn failed");

        let total_elapsed = req_start.elapsed();
        let (partial, bg) = match outcome {
            SoftBoundedOutcome::ContinuedInBackground { partial, bg } => (partial, bg),
            SoftBoundedOutcome::Finished(out) => {
                panic!("expected ContinuedInBackground, got Finished: {out:?}")
            }
        };
        assert!(partial.stdout.contains("PING_HANDOFF_REQ_START"));
        // DERIVATION: 250ms pre-spawn + (800ms - 250ms) = 800ms total from request start (NOT 1050ms).
        assert!(
            total_elapsed >= Duration::from_millis(650)
                && total_elapsed < Duration::from_millis(2_500),
            "expected handoff at ~800ms from request start (not 1050ms+), got {total_elapsed:?}"
        );
        drop(bg);

        // Also verify task-local scope used by `verify(level="cargo")` / `run_cargo_tracked`.
        let scoped_start = Instant::now();
        let scoped_ms = current_unix_ms().saturating_sub(400);
        let scoped_outcome = scope_request_started_unix_ms(
            Some(scoped_ms),
            run_soft_bounded_command(
                slow_sleep_command("SCOPED_VERIFY_HANDOFF"),
                Duration::from_millis(700),
                Duration::from_secs(30),
                Duration::from_millis(200),
            ),
        )
        .await
        .expect("scoped spawn failed");
        let scoped_after_spawn = scoped_start.elapsed();
        match scoped_outcome {
            SoftBoundedOutcome::ContinuedInBackground { bg, .. } => drop(bg),
            SoftBoundedOutcome::Finished(out) => panic!("expected background handoff, got {out:?}"),
        }
        // DERIVATION: 700ms soft budget - 400ms pre-spawn = 300ms -> clamped at 400ms test floor.
        assert!(
            scoped_after_spawn >= Duration::from_millis(300)
                && scoped_after_spawn < Duration::from_millis(2_000),
            "expected ~400ms after spawn via task-local scope, got {scoped_after_spawn:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn backend_build_subtracts_request_start_delay_and_non_blocking_log_completes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_crate(root, "handoff_delay_fx");
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("tests/slow_test.rs"),
        "#[test]\nfn sleep_long() {\n    std::thread::sleep(std::time::Duration::from_secs(5));\n}\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));

    // Pre-compile the test binary once so handoff timing isn't skewed by cold compilation.
    let pre = backend
        .handle_tool(
            "build",
            json!({
                "action": "test",
                "arguments": { "noRun": true }
            }),
        )
        .await;
    assert_eq!(pre.status, "ok", "prebuild failed: {}", pre.summary);

    let t0 = Instant::now();
    let res = scope_test_min_soft_timeout_ms(
        Some(400),
        backend.handle_tool(
            "build",
            json!({
                "action": "test",
                "_requestStartedUnixMs": current_unix_ms().saturating_sub(7_400),
                "arguments": {
                    "softTimeoutSec": 8,
                    "timeoutSec": 30
                }
            }),
        ),
    )
    .await;
    let elapsed = t0.elapsed();

    assert_eq!(res.status, "ok", "unexpected handoff failure: {}", res.summary);
    assert_eq!(
        res.data
            .as_ref()
            .and_then(|d| d.get("stillRunning"))
            .and_then(|v| v.as_bool()),
        Some(true),
        "expected stillRunning=true: {res:?}"
    );
    assert!(
        res.artifact.as_deref().is_some_and(|a| a.starts_with("artifact://build/")),
        "expected build artifact handle: {res:?}"
    );
    // DERIVATION: 8s soft - 7.4s pre-spawn = 600ms (with 400ms test floor; well before 8s).
    assert!(
        elapsed < Duration::from_millis(3_000),
        "build handoff took {elapsed:?}, expected ~600ms instead of full 8s"
    );

    backend.shutdown().await;
    assert!(wait_bg_builds(root, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn large_initial_partial_log_does_not_block_bg_continuation_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().to_path_buf();

    let cmd = if cfg!(windows) {
        let mut c = Command::new("cmd.exe");
        c.args(["/C", "echo INIT & ping -n 2 127.0.0.1 >nul & echo DONE"]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", "echo INIT; sleep 1.0; echo DONE"]);
        c
    };

    let outcome = run_soft_bounded_command(
        cmd,
        Duration::from_millis(250),
        Duration::from_secs(15),
        Duration::from_millis(200),
    )
    .await
    .expect("spawn failed");
    let (_, bg) = match outcome {
        SoftBoundedOutcome::ContinuedInBackground { partial, bg } => (partial, bg),
        SoftBoundedOutcome::Finished(out) => panic!("expected handoff, got {out:?}"),
    };

    let id = next_log_id();
    let handle = format!("artifact://build/{id}");
    let t0 = Instant::now();
    let _join = spawn_bg_build_continuation_with_initial(
        ws.clone(),
        id.clone(),
        handle.clone(),
        "large log build".to_string(),
        *bg,
        || "X".repeat(6 * 1024 * 1024),
        |final_out| {
            let sum = format!("done exit {}", final_out.exit_code);
            let raw = format!("{}\n{}", final_out.stdout, final_out.stderr);
            (sum, raw)
        },
    );
    let spawn_elapsed = t0.elapsed();
    assert!(
        spawn_elapsed < Duration::from_millis(100),
        "spawning continuation blocked for {spawn_elapsed:?} on 6 MiB initial log"
    );

    assert!(wait_bg_builds(&ws, Duration::from_secs(10)).await);
    let final_read = read_build_log(&format!("{handle}:1-50"), None, None, None, 2, None);
    let txt = final_read.data.as_ref().unwrap()["content"].as_str().unwrap();
    assert!(
        txt.contains("DONE") && txt.contains("FINAL RESULT: done exit 0"),
        "expected final log without partial overwrite:\n{txt}"
    );
    if let Some(p) = rust_backend::build_log::resolve_build_log_path(&id) {
        let _ = std::fs::remove_file(p);
    }
}

#[tokio::test]
async fn edit_verify_timeout_applies_edit_and_reports_pending_bg_check_message() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_minimal_crate(root, "edit_timeout_fx");
    // Slow first build script (> 5s) so verifyTimeoutSec=5 times out, then fast afterwards.
    std::fs::write(
        root.join("build.rs"),
        r#"use std::path::Path;
fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let marker = Path::new(&manifest_dir).join("target").join("slow_once.marker");
    if !marker.exists() {
        let _ = std::fs::create_dir_all(marker.parent().unwrap());
        let _ = std::fs::write(&marker, "1");
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}
"#,
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));
    let res = scope_test_verify_timeout_ms(
        Some(900),
        backend.handle_tool(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "autoImport": false,
                    "verify": "cargo",
                    "verifyTimeoutSec": 5,
                    "oldText": "    1",
                    "newText": "    \"type_mismatch\""
                }
            }),
        ),
    )
    .await;

    assert_eq!(res.status, "ok", "edit failed: {}", res.summary);
    let disk = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    assert!(disk.contains("\"type_mismatch\""), "edit must stay applied on disk");

    let data = res.data.as_ref().unwrap();
    assert_eq!(data["verifyMode"], "cargo");
    assert_eq!(data["cargoTimedOut"], true);
    assert_eq!(data["verifyIncomplete"], true);
    assert_eq!(data["compileChecked"], false);
    assert!(
        res.summary.contains(
            "VERIFY: cargo check still running after 5s; result will attach to your next call (edit is applied)"
        ),
        "unexpected timeout message: {}",
        res.summary
    );
    backend.shutdown().await;
}

#[tokio::test]
async fn module_ops_find_parent_mod_file_supports_rust_2018_parent_on_delete_and_move() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/model/sub")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"mod2018_ops\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub mod extra;\npub mod model;\n",
    )
    .unwrap();
    std::fs::write(root.join("src/extra.rs"), "pub fn ext() -> i32 { 7 }\n").unwrap();
    std::fs::write(
        root.join("src/model.rs"),
        "pub mod expression;\npub mod sub;\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/model/expression.rs"),
        "pub fn expr() -> i32 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/model/sub/mod.rs"),
        "pub fn sub_fn() -> i32 { 2 }\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));

    // 1. delete_file on `src/model/expression.rs` strips `pub mod expression;` from `src/model.rs`.
    let del_expr = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "delete_file",
                "target": "src/model/expression.rs",
                "mode": "apply"
            }),
        )
        .await;
    assert_eq!(del_expr.status, "ok", "delete_file failed: {}", del_expr.summary);
    let model_after_del = std::fs::read_to_string(root.join("src/model.rs")).unwrap();
    assert!(
        !model_after_del.contains("mod expression;"),
        "expected expression removed from src/model.rs:\n{model_after_del}"
    );
    assert!(model_after_del.contains("pub mod sub;"));

    // 2. delete_file on `src/model/sub/mod.rs` strips `pub mod sub;` from Rust 2018 `src/model.rs`.
    let del_sub = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "delete_file",
                "target": "src/model/sub/mod.rs",
                "mode": "apply"
            }),
        )
        .await;
    assert_eq!(del_sub.status, "ok", "delete_file sub/mod.rs failed: {}", del_sub.summary);
    let model_after_sub = std::fs::read_to_string(root.join("src/model.rs")).unwrap();
    assert!(
        !model_after_sub.contains("mod sub;"),
        "expected sub removed from src/model.rs:\n{model_after_sub}"
    );

    // 3. move_file `src/extra.rs` -> `src/model/moved.rs` unregisters from `src/lib.rs` and registers in `src/model.rs`.
    let moved = backend
        .handle_tool(
            "refactor",
            json!({
                "operation": "move_file",
                "target": "src/extra.rs",
                "mode": "apply",
                "arguments": { "to": "src/model/moved.rs" }
            }),
        )
        .await;
    assert_eq!(moved.status, "ok", "move_file failed: {}", moved.summary);
    assert!(!root.join("src/extra.rs").exists());
    assert!(root.join("src/model/moved.rs").is_file());
    assert!(!std::fs::read_to_string(root.join("src/lib.rs")).unwrap().contains("mod extra;"));
    assert!(std::fs::read_to_string(root.join("src/model.rs"))
        .unwrap()
        .contains("pub mod moved;"));
    backend.shutdown().await;
}

#[test]
fn build_cargo_args_release_smoke() {
    let args = build_cargo_args(&CargoRunOptions {
        action: "build",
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
        release: true,
        tests_only: false,
        workspace_all: false,
        jobs: None,
        timeout_secs: None,
        soft_timeout_override: None,
    });
    assert!(args.contains(&"build".to_string()) && args.contains(&"--release".to_string()));
}
