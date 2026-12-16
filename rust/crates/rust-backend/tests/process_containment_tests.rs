use std::path::Path;
use std::time::Duration;

use rust_backend::bg_build::wait_bg_builds;
use rust_backend::lsp::resolve_rust_analyzer_binary;
use rust_backend::RustWorkspaceBackend;
use serde_json::json;

#[tokio::test]
async fn resolved_rust_analyzer_binary_is_direct_not_cargo_proxy_when_rustup_available() {
    let rustup_bin = if cfg!(windows) { "rustup.exe" } else { "rustup" };
    let Ok(out) = std::process::Command::new(rustup_bin)
        .args(["which", "rust-analyzer"])
        .output()
    else {
        eprintln!("[skip] rustup not available on PATH");
        return;
    };
    if !out.status.success() {
        eprintln!("[skip] rustup which rust-analyzer exited non-zero");
        return;
    }

    let resolved = resolve_rust_analyzer_binary().await;
    let norm = resolved.replace('\\', "/").to_ascii_lowercase();
    assert!(
        Path::new(&resolved).is_file(),
        "resolved rust-analyzer path must exist on disk: {resolved}"
    );
    assert!(
        !norm.contains("/.cargo/bin/"),
        "resolved rust-analyzer must bypass the .cargo/bin rustup proxy, got: {resolved}"
    );
    if cfg!(windows) {
        assert!(
            norm.ends_with("/rust-analyzer.exe"),
            "expected rust-analyzer.exe path, got: {resolved}"
        );
    } else {
        assert!(
            norm.ends_with("/rust-analyzer"),
            "expected rust-analyzer path, got: {resolved}"
        );
    }
}

#[tokio::test]
async fn rust_backend_shutdown_cancels_handed_off_background_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"bg_cancel_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn ping() -> i32 { 1 }\n").unwrap();
    std::fs::write(
        root.join("tests/slow_sleep.rs"),
        "#[test]\nfn sleep_for_cancel() {\n    std::thread::sleep(std::time::Duration::from_secs(20));\n}\n",
    )
    .unwrap();

    let backend = RustWorkspaceBackend::new_without_ra_for_test(root.join("Cargo.toml"));
    let res = backend
        .handle_tool(
            "build",
            json!({
                "action": "test",
                "arguments": {
                    "softTimeoutSec": 1,
                    "timeoutSec": 30
                }
            }),
        )
        .await;

    assert_eq!(res.status, "ok", "unexpected build failure: {res:?}");
    assert_eq!(
        res.data.as_ref().and_then(|d| d.get("stillRunning")).and_then(|v| v.as_bool()),
        Some(true),
        "expected build to hand off to background after 1s: {res:?}"
    );
    assert!(
        !wait_bg_builds(&root, Duration::from_millis(50)).await,
        "background build must still be active right after handoff"
    );

    let started_shutdown = std::time::Instant::now();
    backend.shutdown().await;
    let shutdown_elapsed = started_shutdown.elapsed();

    assert!(
        wait_bg_builds(&root, Duration::from_secs(3)).await,
        "backend.shutdown() must abort handed-off bg build and drop its active guard"
    );
    // DERIVATION: shutdown aborts the 20s sleep build promptly (<5s vs 20s natural exit).
    assert!(
        shutdown_elapsed < Duration::from_secs(5),
        "shutdown took too long ({shutdown_elapsed:?}) cancelling background build"
    );
}
