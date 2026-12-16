use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use semantic::discovery::{detect_anchor, discover_from_anchor};
use semantic::dotnet_client::pipe_path_for;
use semantic::hub::Hub;
use semantic::types::AgentResultExt;
use serde_json::{json, Value};

#[cfg(windows)]
type RecordedCalls = Arc<Mutex<Vec<(String, Value)>>>;

#[cfg(windows)]
fn spawn_capturing_mock_daemon(
    sln_path: &Path,
) -> (RecordedCalls, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_path = pipe_path_for(sln_path);
    let recorded: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_path)
        .expect("create mock worktree daemon pipe");

    let handle = tokio::spawn(async move {
        for _ in 0..8 {
            if server.connect().await.is_err() {
                break;
            }
            let conn = server;
            server = match ServerOptions::new().create(&pipe_path) {
                Ok(s) => s,
                Err(_) => break,
            };
            let rec = Arc::clone(&recorded_clone);
            tokio::spawn(async move {
                let (r, mut w) = tokio::io::split(conn);
                let mut reader = TokioBufReader::new(r);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].as_str().unwrap_or("1");
                    let method = req["method"].as_str().unwrap_or("");
                    let params = req["params"].clone();
                    if method != "lease" && method != "release" {
                        rec.lock().unwrap().push((method.to_string(), params));
                    }
                    let resp = match method {
                        "health" => json!({
                            "id": id,
                            "result": {
                                "status": "ok",
                                "summary": "Daemon is warm.",
                                "degraded": false,
                                "data": { "ready": true, "warm": true, "degraded": false }
                            }
                        }),
                        "lease" | "release" | "shutdown" => json!({
                            "id": id,
                            "result": { "status": "ok", "summary": "ok", "degraded": false, "data": { "ok": true } }
                        }),
                        _ => json!({
                            "id": id,
                            "result": {
                                "status": "applied",
                                "summary": format!("Applied {method}."),
                                "degraded": false,
                                "data": { "ok": true }
                            }
                        }),
                    };
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    if w.write_all(out.as_bytes()).await.is_err() {
                        break;
                    }
                    if w.flush().await.is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
    });

    (recorded, handle)
}

fn write_csproj_and_files(base: &Path, ns: &str) {
    fs::create_dir_all(base.join("App")).unwrap();
    fs::write(
        base.join("App/App.csproj"),
        "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><TargetFramework>net8.0</TargetFramework></PropertyGroup></Project>\n",
    )
    .unwrap();
    fs::write(
        base.join("App/First.cs"),
        format!("namespace {ns};\npublic sealed class First {{ public int Value() => 1; }}\n"),
    )
    .unwrap();
    fs::write(
        base.join("App/Second.cs"),
        format!("namespace {ns};\npublic sealed class Second {{ public int Value() => 2; }}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn worktree_path_binds_to_worktree_unit_inherits_workspace_json_and_rebases_batch_edits() {
    // 1. Root repo has untracked `semantic.workspace.json` pinning a nested .sln (depth > 3) + configuration.
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    fs::create_dir_all(repo.join(".git/worktrees/wt")).unwrap();
    fs::write(
        repo.join("semantic.workspace.json"),
        r#"{
            "solutions": ["deep/a/b/c/WtApp.sln"],
            "aliases": { "wtapp": "deep/a/b/c/WtApp.sln" },
            "configurations": { "wtapp": "Debug.R27" }
        }"#,
    )
    .unwrap();

    // Main repo nested .sln
    let main_sln_dir = repo.join("deep/a/b/c");
    write_csproj_and_files(&main_sln_dir, "MainApp");
    fs::write(
        main_sln_dir.join("WtApp.sln"),
        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"App\\App.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\nEndProject\n",
    )
    .unwrap();

    // Worktree `.worktrees/wt` has NO `semantic.workspace.json` of its own!
    let wt_root = repo.join(".worktrees/wt");
    let wt_sln_dir = wt_root.join("deep/a/b/c");
    write_csproj_and_files(&wt_sln_dir, "WorktreeApp");
    let wt_sln = wt_sln_dir.join("WtApp.sln");
    fs::write(
        &wt_sln,
        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"App\\App.csproj\", \"{11111111-1111-1111-1111-111111111111}\"\nEndProject\n",
    )
    .unwrap();
    fs::write(
        wt_root.join(".git"),
        format!("gitdir: {}\n", repo.join(".git/worktrees/wt").display()),
    )
    .unwrap();

    // Verify worktree discovery inherits `semantic.workspace.json` (nested .sln at depth 4 + configuration + alias).
    let wt_anchor = detect_anchor(&wt_sln_dir);
    assert!(wt_anchor.is_worktree);
    let wt_disc = discover_from_anchor(wt_anchor);
    let wt_unit = wt_disc
        .units
        .iter()
        .find(|u| u.alias == "wtapp")
        .expect("inherited alias 'wtapp' for nested worktree solution");
    assert_eq!(wt_unit.configuration.as_deref(), Some("Debug.R27"));
    assert!(
        wt_unit
            .entry_point
            .to_string_lossy()
            .replace('\\', "/")
            .ends_with(".worktrees/wt/deep/a/b/c/WtApp.sln"),
        "expected worktree's own solution entry_point, got {:?}",
        wt_unit.entry_point
    );

    // 2. Also verify `mcp-roslyn.workspace.json` inheritance even when `.git` file is omitted under `.worktrees/wt/`.
    let tmp_alt = tempfile::tempdir().unwrap();
    let repo_alt = tmp_alt.path();
    fs::create_dir_all(repo_alt.join(".git")).unwrap();
    fs::write(
        repo_alt.join("mcp-roslyn.workspace.json"),
        r#"{
            "solutions": ["nested/x/y/z/Alt.sln"],
            "aliases": { "alt": "nested/x/y/z/Alt.sln" },
            "configurations": { "alt": "Release.R26" }
        }"#,
    )
    .unwrap();
    let alt_wt = repo_alt.join(".worktrees/wt");
    let alt_wt_sln_dir = alt_wt.join("nested/x/y/z");
    write_csproj_and_files(&alt_wt_sln_dir, "AltWt");
    fs::write(
        alt_wt_sln_dir.join("Alt.sln"),
        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"App\\App.csproj\", \"{22222222-2222-2222-2222-222222222222}\"\nEndProject\n",
    )
    .unwrap();

    let alt_hub = Hub::discover(Some(repo_alt), None).unwrap();
    let alt_read = alt_hub
        .dispatch(
            "read",
            json!({ "target": ".worktrees/wt/nested/x/y/z/App/First.cs", "view": "body" }),
        )
        .await;
    assert!(!alt_read.is_error(), "alt worktree read failed: {}", alt_read.summary);
    let alt_ws_root = alt_read.data.as_ref().unwrap()["workspaceRoot"]
        .as_str()
        .unwrap_or("")
        .replace('\\', "/");
    assert!(
        alt_ws_root.ends_with(".worktrees/wt"),
        "expected rebound workspaceRoot ending with .worktrees/wt, got '{alt_ws_root}'"
    );
    let alt_solutions = alt_hub
        .dispatch("workspace", json!({ "action": "solutions", "workspace": ".worktrees/wt" }))
        .await;
    assert!(!alt_solutions.is_error(), "{}", alt_solutions.summary);
    let alt_units = alt_solutions.data.as_ref().unwrap()["units"]
        .as_array()
        .unwrap();
    assert!(
        alt_units
            .iter()
            .any(|u| u["alias"] == "alt" && u["configuration"] == "Release.R26"),
        "expected inherited mcp-roslyn.workspace.json unit/config in worktree: {alt_units:?}"
    );
    alt_hub.shutdown().await;

    // 3. Hub rebind on a root-level C# worktree `.sln` rebases `arguments.edits[i].target` in `rebase_params_for_context`.
    let tmp_edit = tempfile::tempdir().unwrap();
    let repo_edit = tmp_edit.path();
    fs::create_dir_all(repo_edit.join(".git/worktrees/wt")).unwrap();
    write_csproj_and_files(repo_edit, "RootMain");
    fs::write(
        repo_edit.join("RootApp.sln"),
        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"App\\App.csproj\", \"{33333333-3333-3333-3333-333333333333}\"\nEndProject\n",
    )
    .unwrap();

    let edit_wt = repo_edit.join(".worktrees/wt");
    write_csproj_and_files(&edit_wt, "RootWt");
    let edit_wt_sln = edit_wt.join("RootApp.sln");
    fs::write(
        &edit_wt_sln,
        "Project(\"{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}\") = \"App\", \"App\\App.csproj\", \"{33333333-3333-3333-3333-333333333333}\"\nEndProject\n",
    )
    .unwrap();
    fs::write(
        edit_wt.join(".git"),
        format!("gitdir: {}\n", repo_edit.join(".git/worktrees/wt").display()),
    )
    .unwrap();

    #[cfg(windows)]
    {
        let (recorded, srv_task) = spawn_capturing_mock_daemon(&edit_wt_sln);
        let hub = Hub::discover(Some(repo_edit), None).unwrap();

        let res = hub
            .dispatch(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "apply",
                    "arguments": {
                        "edits": [
                            { "target": ".worktrees/wt/App/First.cs", "oldText": "=> 1;", "newText": "=> 10;" },
                            { "target": ".worktrees/wt/App/Second.cs::Second.Value", "oldText": "=> 2;", "newText": "=> 20;" }
                        ]
                    }
                }),
            )
            .await;

        assert!(!res.is_error(), "batch refactor failed: {}", res.summary);
        let ws_root = res.data.as_ref().unwrap()["workspaceRoot"]
            .as_str()
            .unwrap_or("")
            .replace('\\', "/");
        assert!(
            ws_root.ends_with(".worktrees/wt"),
            "expected workspaceRoot ending with .worktrees/wt, got '{ws_root}'"
        );

        {
            let calls = recorded.lock().unwrap();
            let (_, sent_params) = calls
                .iter()
                .find(|(m, _)| m == "refactor")
                .expect("expected worktree C# daemon to receive refactor RPC");
            let sent_edits = sent_params["arguments"]["edits"].as_array().unwrap();
            assert_eq!(sent_edits[0]["target"], "App/First.cs");
            assert_eq!(sent_edits[1]["target"], "App/Second.cs::Second.Value");
        }
        hub.shutdown().await;
        srv_task.abort();
    }
}
