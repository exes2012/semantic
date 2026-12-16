use std::fs;
use std::time::Duration;

use semantic::hub::Hub;
use semantic::types::AgentResultExt;
use serde_json::json;

#[tokio::test]
async fn hub_cold_views_and_connect_do_not_spawn_rust_analyzer() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"lazy_ra_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "\
pub fn caller_alpha(x: i32) -> i32 {
    callee_beta(x) + 1
}

pub fn callee_beta(v: i32) -> i32 {
    v * 2
}
",
    )
    .unwrap();

    let hub = Hub::discover(Some(root), None).expect("discover temp crate");
    hub.start_prewarm();
    assert!(
        !hub.any_rust_lsp_started(),
        "Hub discover + start_prewarm must NOT start rust-analyzer"
    );

    let connect = hub
        .dispatch(
            "read",
            json!({
                "targets": ["caller_alpha", "callee_beta"],
                "view": "connect"
            }),
        )
        .await;
    assert_eq!(connect.status, "ok", "connect failed: {}", connect.summary);
    assert!(
        !hub.any_rust_lsp_started(),
        "read(view=connect) must NOT spawn rust-analyzer"
    );

    let cargo_toml_read = hub
        .dispatch("read", json!({ "target": "Cargo.toml", "view": "content" }))
        .await;
    assert_eq!(cargo_toml_read.status, "ok");
    assert!(
        !hub.any_rust_lsp_started(),
        "reading non-.rs Cargo.toml must NOT spawn rust-analyzer"
    );

    let text = hub
        .dispatch("search", json!({ "query": "callee_beta", "kind": "text" }))
        .await;
    assert_eq!(text.status, "ok");
    assert!(
        !hub.any_rust_lsp_started(),
        "search(kind=text) must NOT spawn rust-analyzer"
    );

    let status = hub
        .dispatch("workspace", json!({ "action": "status" }))
        .await;
    assert_eq!(status.status, "ok");
    assert!(
        !hub.any_rust_lsp_started(),
        "workspace(action=status) must NOT spawn rust-analyzer"
    );

    // Hub fast-path read(view=range) on a .rs file triggers non-blocking RA warmup.
    let range_read = hub
        .dispatch(
            "read",
            json!({ "target": "src/lib.rs", "view": "range", "startLine": 1, "endLine": 5 }),
        )
        .await;
    assert_eq!(range_read.status, "ok");
    assert!(
        hub.any_rust_lsp_started(),
        "read(view=range) on a .rs file must trigger rust-analyzer warmup"
    );

    hub.shutdown().await;
}

#[tokio::test]
async fn hub_rs_fast_reads_trigger_warmup_while_investigation_and_artifacts_do_not() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"warmup_fast_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn alpha(x: i32) -> i32 { beta(x) }\npub fn beta(v: i32) -> i32 { v + 1 }\n",
    )
    .unwrap();

    for (view, extra) in [
        ("range", json!({ "startLine": 1, "endLine": 2 })),
        ("content", json!({})),
        ("outline", json!({})),
    ] {
        let hub = Hub::discover(Some(root), None).expect("discover");
        let questions = hub
            .dispatch(
                "read",
                json!({ "questions": [{ "id": "q1", "view": "shape", "target": "alpha" }] }),
            )
            .await;
        assert!(!questions.is_error(), "questions failed: {}", questions.summary);
        assert!(
            !hub.any_rust_lsp_started(),
            "read(questions=...) must NOT trigger RA warmup"
        );

        let missing_art = hub
            .dispatch("read", json!({ "target": "artifact://build/nonexistent" }))
            .await;
        assert!(missing_art.is_error());
        assert!(
            !hub.any_rust_lsp_started(),
            "read(artifact://...) must NOT trigger RA warmup"
        );

        let mut req = json!({ "target": "src/lib.rs", "view": view });
        if let (Some(dst), Some(src)) = (req.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        let res = hub.dispatch("read", req).await;
        assert_eq!(res.status, "ok", "read(view={view}) failed: {}", res.summary);
        assert!(
            hub.any_rust_lsp_started(),
            "read(view={view}) on a .rs file must trigger RA warmup"
        );
        hub.shutdown().await;
    }

    // Symbol search also triggers RA warmup, whereas text/regex/file searches and shape/compare/timeline do not.
    let hub2 = Hub::discover(Some(root), None).expect("discover hub2");
    for (tool, params) in [
        ("read", json!({ "target": "alpha", "view": "shape" })),
        ("read", json!({ "target": "alpha", "view": "timeline" })),
        ("read", json!({ "targets": ["alpha", "beta"], "view": "compare" })),
        ("search", json!({ "query": "beta", "kind": "regex" })),
        ("search", json!({ "query": "lib.rs", "kind": "file" })),
    ] {
        let r = hub2.dispatch(tool, params).await;
        assert!(!r.is_error(), "{tool} failed: {}", r.summary);
        assert!(!hub2.any_rust_lsp_started(), "{tool} must NOT start RA warmup");
    }
    let sym = hub2
        .dispatch("search", json!({ "query": "alpha", "kind": "symbol" }))
        .await;
    assert!(!sym.is_error(), "symbol search failed: {}", sym.summary);
    assert!(hub2.any_rust_lsp_started(), "symbol search must trigger RA warmup");
    hub2.shutdown().await;
}

#[tokio::test]
async fn hub_edit_uses_syntax_auto_import_and_triggers_warmup() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"hub_syntax_ai_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(root.join("src/models.rs"), "pub struct Widget { pub id: i32 }\n").unwrap();
    let lib_rs = root.join("src/lib.rs");
    fs::write(&lib_rs, "pub mod models;\n\npub fn make() -> i32 {\n    1\n}\n").unwrap();

    let hub = Hub::discover(Some(root), None).expect("discover");
    assert!(!hub.any_rust_lsp_started());

    let res = hub
        .dispatch(
            "refactor",
            json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "oldText": "pub fn make() -> i32 {\n    1\n}",
                    "newText": "pub fn make() -> Widget {\n    Widget { id: 1 }\n}"
                }
            }),
        )
        .await;
    assert!(!res.is_error(), "hub refactor edit failed: {}", res.summary);
    assert!(hub.any_rust_lsp_started(), "edit on .rs file must trigger RA warmup");
    assert!(
        res.summary
            .contains("auto-import (syntax index, RA warming): added use crate::models::Widget"),
        "expected syntax auto-import summary, got: {}",
        res.summary
    );
    let updated = fs::read_to_string(&lib_rs).unwrap();
    assert!(updated.contains("use crate::models::Widget;"), "updated:\n{updated}");

    hub.shutdown().await;
}

#[cfg(windows)]
mod windows_pipe_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use rust_backend::bg_build::begin_bg_build;
    use rust_backend::RustWorkspaceBackend;
    use semantic::dotnet_client::{pipe_path_for, DotnetDaemonClient};
    use semantic::rust_daemon::{serve_rust_daemon_on_pipe_with_options, RustDaemonClient};
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    fn unique_pipe(label: &str) -> String {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(r"\\.\pipe\semantic-{label}-{}-{nonce}", std::process::id())
    }

    fn create_temp_crate(root: &std::path::Path) {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"lease_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn ping() -> i32 { 1 }\n").unwrap();
    }

    #[tokio::test]
    async fn rust_daemon_lease_drops_dead_pid_and_shuts_down_after_orphan_grace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        create_temp_crate(root);

        let mut dead_child = std::process::Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .spawn()
            .expect("spawn short-lived process");
        let dead_pid = dead_child.id();
        let _ = dead_child.wait();

        let pipe = unique_pipe("lease-orphan");
        let backend = Arc::new(RustWorkspaceBackend::new(root.join("Cargo.toml")));
        let srv_pipe = pipe.clone();
        let srv_backend = Arc::clone(&backend);
        let server_task = tokio::spawn(async move {
            serve_rust_daemon_on_pipe_with_options(
                &srv_pipe,
                srv_backend,
                Some(Duration::from_secs(60)),
                Duration::from_millis(150),
                Duration::from_millis(40),
            )
            .await
        });

        let client = RustDaemonClient::with_pipe_path(root.join("Cargo.toml"), pipe);
        for _ in 0..40 {
            if client.send_rpc_once("health", json!({})).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let live_lease = client
            .send_rpc_once("lease", json!({ "hubPid": std::process::id() }))
            .await
            .expect("live lease RPC");
        assert!(!live_lease.is_error());
        assert_eq!(live_lease.data.as_ref().unwrap()["ok"], true);
        assert_eq!(live_lease.data.as_ref().unwrap()["leases"], 1);

        let dead_lease = client
            .send_rpc_once("lease", json!({ "hubPid": dead_pid }))
            .await
            .expect("dead lease RPC");
        assert!(!dead_lease.is_error());
        assert_eq!(dead_lease.data.as_ref().unwrap()["leases"], 2);

        // Wait for the sweep to remove dead_pid while keeping our live PID.
        tokio::time::sleep(Duration::from_millis(180)).await;
        let health = client
            .send_rpc_once("health", json!({}))
            .await
            .expect("health after dead sweep");
        assert_eq!(health.data.as_ref().unwrap()["leases"], 1);
        assert!(!server_task.is_finished());

        let rel = client
            .send_rpc_once("release", json!({ "hubPid": std::process::id() }))
            .await
            .expect("release RPC");
        assert!(!rel.is_error());
        assert_eq!(rel.data.as_ref().unwrap()["ok"], true);

        let joined = tokio::time::timeout(Duration::from_secs(3), server_task)
            .await
            .expect("daemon should exit after orphan grace expires")
            .expect("server join ok");
        assert!(joined.is_ok(), "server returned err: {joined:?}");
    }

    #[tokio::test]
    async fn rust_daemon_orphan_and_idle_watchdogs_wait_for_active_bg_builds() {
        // 1. Orphan watchdog must not exit while active_bg_build_count > 0.
        {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            create_temp_crate(root);
            let pipe = unique_pipe("lease-bg-guard");
            let backend = Arc::new(RustWorkspaceBackend::new(root.join("Cargo.toml")));
            let srv_pipe = pipe.clone();
            let srv_backend = Arc::clone(&backend);
            let server_task = tokio::spawn(async move {
                serve_rust_daemon_on_pipe_with_options(
                    &srv_pipe,
                    srv_backend,
                    Some(Duration::from_secs(60)),
                    Duration::from_millis(80),
                    Duration::from_millis(30),
                )
                .await
            });

            let client = RustDaemonClient::with_pipe_path(root.join("Cargo.toml"), pipe);
            for _ in 0..40 {
                if client.send_rpc_once("health", json!({})).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let bg_guard = begin_bg_build(root);
            let _ = client
                .send_rpc_once("lease", json!({ "hubPid": std::process::id() }))
                .await
                .unwrap();
            let _ = client
                .send_rpc_once("release", json!({ "hubPid": std::process::id() }))
                .await
                .unwrap();

            tokio::time::sleep(Duration::from_millis(220)).await;
            assert!(
                !server_task.is_finished(),
                "orphan watchdog must NOT exit while a background build is active"
            );

            drop(bg_guard);
            let joined = tokio::time::timeout(Duration::from_secs(3), server_task)
                .await
                .expect("daemon should exit once active bg build finishes")
                .expect("server join ok");
            assert!(joined.is_ok());
        }

        // 2. Never-leased daemon keeps idle TTL path and also waits for active bg builds.
        {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            create_temp_crate(root);
            let pipe = unique_pipe("ttl-bg-guard");
            let backend = Arc::new(RustWorkspaceBackend::new(root.join("Cargo.toml")));
            let srv_pipe = pipe.clone();
            let srv_backend = Arc::clone(&backend);
            let server_task = tokio::spawn(async move {
                serve_rust_daemon_on_pipe_with_options(
                    &srv_pipe,
                    srv_backend,
                    Some(Duration::from_secs(1)),
                    Duration::from_millis(80),
                    Duration::from_millis(50),
                )
                .await
            });

            let client = RustDaemonClient::with_pipe_path(root.join("Cargo.toml"), pipe);
            for _ in 0..40 {
                if client.send_rpc_once("health", json!({})).await.is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            let bg_guard = begin_bg_build(root);
            tokio::time::sleep(Duration::from_millis(1250)).await;
            assert!(
                !server_task.is_finished(),
                "idle TTL watchdog must NOT exit while a background build is active"
            );

            drop(bg_guard);
            let joined = tokio::time::timeout(Duration::from_secs(3), server_task)
                .await
                .expect("never-leased daemon should exit on idle TTL after bg build completes")
                .expect("server join ok");
            assert!(joined.is_ok());
        }
    }

    #[tokio::test]
    async fn dotnet_client_handles_unknown_method_lease_once_and_hub_shutdown_releases_connected_daemon() {
        // 1. Old C# daemon returning "Unknown method 'lease'" is tolerated and logged once.
        let tmp1 = tempfile::tempdir().unwrap();
        let sln1 = tmp1.path().join("OldDaemon.sln");
        fs::write(&sln1, "").unwrap();
        let pipe1 = pipe_path_for(&sln1);

        let lease_calls = Arc::new(AtomicUsize::new(0));
        let lease_calls_srv = Arc::clone(&lease_calls);
        let mut srv1 = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe1)
            .expect("mock old pipe");
        let pipe1_loop = pipe1.clone();
        let srv1_task = tokio::spawn(async move {
            for _ in 0..6 {
                if srv1.connect().await.is_err() {
                    break;
                }
                let conn = srv1;
                srv1 = match ServerOptions::new().create(&pipe1_loop) {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let lc = Arc::clone(&lease_calls_srv);
                tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(conn);
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if let Ok(n) = reader.read_line(&mut line).await {
                        if n > 0 {
                            let req: Value = serde_json::from_str(line.trim()).unwrap();
                            let id = req["id"].as_str().unwrap_or("1");
                            let method = req["method"].as_str().unwrap_or("");
                            let resp = match method {
                                "health" => json!({
                                    "id": id,
                                    "result": { "status": "ok", "summary": "warm", "data": { "ready": true } }
                                }),
                                "lease" => {
                                    lc.fetch_add(1, Ordering::SeqCst);
                                    json!({
                                        "id": id,
                                        "error": { "code": -32601, "message": "Unknown method 'lease'." }
                                    })
                                }
                                _ => json!({
                                    "id": id,
                                    "result": { "status": "ok", "summary": "ok", "data": { "items": [] } }
                                }),
                            };
                            let mut out = serde_json::to_string(&resp).unwrap();
                            out.push('\n');
                            let _ = w.write_all(out.as_bytes()).await;
                            let _ = w.flush().await;
                        }
                    }
                });
            }
        });

        let client = DotnetDaemonClient::new(sln1);
        assert!(client.is_warm().await);
        let r1 = client.call_tool("search", json!({ "query": "Foo" })).await;
        let r2 = client.call_tool("search", json!({ "query": "Bar" })).await;
        assert!(!r1.is_error());
        assert!(!r2.is_error());
        assert_eq!(
            lease_calls.load(Ordering::SeqCst),
            1,
            "lease should be attempted once when daemon replies 'unknown method'"
        );
        srv1_task.abort();

        // 2. Lease-capable C# daemon receives lease on connect and release on Hub::shutdown.
        let tmp2 = tempfile::tempdir().unwrap();
        let sln2 = tmp2.path().join("LeaseDaemon.sln");
        fs::write(&sln2, "").unwrap();
        let pipe2 = pipe_path_for(&sln2);

        let events = Arc::new(std::sync::Mutex::new(Vec::<(String, Option<u64>)>::new()));
        let events_srv = Arc::clone(&events);
        let mut srv2 = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&pipe2)
            .expect("mock lease pipe");
        let pipe2_loop = pipe2.clone();
        let srv2_task = tokio::spawn(async move {
            for _ in 0..6 {
                if srv2.connect().await.is_err() {
                    break;
                }
                let conn = srv2;
                srv2 = match ServerOptions::new().create(&pipe2_loop) {
                    Ok(s) => s,
                    Err(_) => break,
                };
                let ev = Arc::clone(&events_srv);
                tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(conn);
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    if let Ok(n) = reader.read_line(&mut line).await {
                        if n > 0 {
                            let req: Value = serde_json::from_str(line.trim()).unwrap();
                            let id = req["id"].as_str().unwrap_or("1");
                            let method = req["method"].as_str().unwrap_or("").to_string();
                            let hub_pid = req["params"].get("hubPid").and_then(Value::as_u64);
                            ev.lock().unwrap().push((method.clone(), hub_pid));
                            let resp = match method.as_str() {
                                "health" => json!({
                                    "id": id,
                                    "result": { "status": "ok", "summary": "warm", "data": { "ready": true } }
                                }),
                                "lease" => json!({
                                    "id": id,
                                    "result": { "ok": true, "leases": 1 }
                                }),
                                "release" => json!({
                                    "id": id,
                                    "result": { "ok": true }
                                }),
                                _ => json!({
                                    "id": id,
                                    "result": { "status": "ok", "summary": "ok", "data": {} }
                                }),
                            };
                            let mut out = serde_json::to_string(&resp).unwrap();
                            out.push('\n');
                            let _ = w.write_all(out.as_bytes()).await;
                            let _ = w.flush().await;
                        }
                    }
                });
            }
        });

        let hub = Hub::discover(None, Some(&sln2)).expect("discover sln2");
        let status = hub.dispatch("workspace", json!({ "action": "status" })).await;
        assert!(!status.is_error());
        hub.shutdown().await;
        srv2_task.abort();

        let recorded = events.lock().unwrap().clone();
        let my_pid = u64::from(std::process::id());
        assert!(
            recorded.iter().any(|(m, p)| m == "lease" && *p == Some(my_pid)),
            "expected lease with hubPid={my_pid}, got: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|(m, p)| m == "release" && *p == Some(my_pid)),
            "expected release on Hub::shutdown with hubPid={my_pid}, got: {recorded:?}"
        );
    }
}
