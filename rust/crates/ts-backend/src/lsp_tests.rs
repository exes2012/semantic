use super::*;
use crate::lsp_resolve::{resolve_cmd_shim_js_entry, resolve_tsls_command_in};
use rust_backend::protocol::{read_frame, write_frame};
use tokio::io::BufReader;

#[cfg(windows)]
fn spawn_sleeping_tree() -> Child {
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/C", "ping -n 30 127.0.0.1 >nul"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    cmd.spawn().expect("spawn cmd/ping test tree")
}

#[cfg(not(windows))]
fn spawn_sleeping_tree() -> Child {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "sleep 30"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd.spawn().expect("spawn sh sleep test tree")
}

#[cfg(windows)]
fn is_os_pid_alive(pid: u32) -> bool {
    let script = format!(
        "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ 'ALIVE' }}"
    );
    let Ok(out) = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).contains("ALIVE")
}

#[cfg(not(windows))]
fn is_os_pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(windows)]
fn descendant_node_pids(root_pid: u32) -> Vec<u32> {
    let script = format!(
        "$all = Get-CimInstance Win32_Process | Select-Object ProcessId, ParentProcessId, Name; \
         $byParent = @{{}}; \
         foreach ($p in $all) {{ \
             $pp = [uint32]$p.ParentProcessId; \
             if (-not $byParent.ContainsKey($pp)) {{ $byParent[$pp] = @() }}; \
             $byParent[$pp] += $p \
         }}; \
         $q = [System.Collections.Generic.Queue[uint32]]::new(); \
         $q.Enqueue({root_pid}); \
         $seen = [System.Collections.Generic.HashSet[uint32]]::new(); \
         while ($q.Count -gt 0) {{ \
             $cur = $q.Dequeue(); \
             if ($byParent.ContainsKey($cur)) {{ \
                 foreach ($child in $byParent[$cur]) {{ \
                     $cid = [uint32]$child.ProcessId; \
                     if ($seen.Add($cid)) {{ \
                         $q.Enqueue($cid); \
                         if ($child.Name -match '^node(\\.exe)?$') {{ Write-Output $cid }} \
                     }} \
                 }} \
             }} \
         }}"
    );
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .expect("run Win32_Process descendant probe");
    assert!(
        out.status.success(),
        "PowerShell process probe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .collect()
}

#[cfg(not(windows))]
fn descendant_node_pids(root_pid: u32) -> Vec<u32> {
    let out = std::process::Command::new("ps")
        .args(["-eo", "pid=,ppid=,comm="])
        .output()
        .expect("run ps probe");
    let mut by_parent: HashMap<u32, Vec<(u32, String)>> = HashMap::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = line.split_whitespace();
        let (Some(p), Some(pp), Some(cmd)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if let (Ok(pid), Ok(ppid)) = (p.parse::<u32>(), pp.parse::<u32>()) {
            by_parent
                .entry(ppid)
                .or_default()
                .push((pid, cmd.to_string()));
        }
    }
    let mut queue = std::collections::VecDeque::from([root_pid]);
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    while let Some(cur) = queue.pop_front() {
        if let Some(children) = by_parent.get(&cur) {
            for (cid, comm) in children {
                if seen.insert(*cid) {
                    queue.push_back(*cid);
                    if comm == "node" || comm == "node.exe" {
                        found.push(*cid);
                    }
                }
            }
        }
    }
    found
}

#[tokio::test]
async fn shutdown_orders_graceful_rpc_before_job_close_and_child_kill_and_releases_shared_state() {
    let tmp = tempfile::tempdir().unwrap();
    let (client_stdin, server_stdin) = tokio::io::duplex(4096);
    // Keep `_server_stdout` alive across shutdown to prove reader JoinHandle abort frees SharedState.
    let (_server_stdout, client_stdout) = tokio::io::duplex(4096);

    let received_methods = Arc::new(StdMutex::new(Vec::<String>::new()));
    let methods_log = Arc::clone(&received_methods);
    let server_task = tokio::spawn(async move {
        let mut reader = BufReader::new(server_stdin);
        let mut writer = _server_stdout;
        while let Ok(Some(msg)) = read_frame(&mut reader).await {
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                methods_log.lock().unwrap().push(method.to_string());
                if let Some(id) = msg.get("id").cloned() {
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null });
                    let _ = write_frame(&mut writer, &reply).await;
                }
                if method == "exit" {
                    // Intentionally keep `writer` open until test ends (simulating hung pipe).
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    break;
                }
            }
        }
    });

    let client = TsLspClient::start_with_streams(
        tmp.path().to_path_buf(),
        client_stdout,
        client_stdin,
        None,
        None,
        false,
    );
    let phases = Arc::new(StdMutex::new(Vec::new()));
    let phases_hook = Arc::clone(&phases);
    client.set_shutdown_observer(Arc::new(move |p| {
        phases_hook.lock().unwrap().push(p);
    }));
    let weak = client.weak_shared();

    client.shutdown().await;
    drop(client);

    assert_eq!(
        *received_methods.lock().unwrap(),
        vec!["shutdown".to_string(), "exit".to_string()]
    );
    assert_eq!(
        *phases.lock().unwrap(),
        vec![
            ShutdownPhase::GracefulRpc,
            ShutdownPhase::AbortTasks,
            ShutdownPhase::CloseJob,
            ShutdownPhase::KillChild,
        ]
    );
    assert!(
        weak.upgrade().is_none(),
        "SharedState must be released immediately once reader task is aborted"
    );

    server_task.abort();
}

#[tokio::test]
async fn shutdown_kills_child_process_tree_via_job_object_even_when_rpc_hangs() {
    let tmp = tempfile::tempdir().unwrap();
    let child = spawn_sleeping_tree();
    let pid = child.id().expect("spawned child PID");
    let job = WindowsJobObject::new();
    if let Some(ref j) = job {
        assert!(j.attach_child(&child), "attach child to Job Object");
    }

    // Hold server streams open and never reply to `shutdown` RPC.
    let (client_stdin, _server_stdin) = tokio::io::duplex(4096);
    let (_server_stdout, client_stdout) = tokio::io::duplex(4096);
    let client = TsLspClient::start_with_streams(
        tmp.path().to_path_buf(),
        client_stdout,
        client_stdin,
        Some(child),
        job,
        false,
    );

    // Non-vacuous check: process is actually running before shutdown.
    assert!(is_os_pid_alive(pid), "child pid {pid} should be alive prior to shutdown");

    let phases = Arc::new(StdMutex::new(Vec::new()));
    let phases_hook = Arc::clone(&phases);
    client.set_shutdown_observer(Arc::new(move |p| {
        phases_hook.lock().unwrap().push(p);
    }));
    let weak = client.weak_shared();

    let started = Instant::now();
    client.shutdown().await;
    let elapsed = started.elapsed();
    drop(client);

    assert_eq!(
        *phases.lock().unwrap(),
        vec![
            ShutdownPhase::GracefulRpc,
            ShutdownPhase::AbortTasks,
            ShutdownPhase::CloseJob,
            ShutdownPhase::KillChild,
        ]
    );
    // DERIVATION: graceful shutdown RPC timeout 1s + reader/wait margins << 30s child sleep.
    assert!(
        elapsed < Duration::from_secs(4),
        "hung LSP shutdown took too long: {elapsed:?}"
    );
    assert!(
        weak.upgrade().is_none(),
        "SharedState must be released when reader task is aborted"
    );
    assert!(
        !is_os_pid_alive(pid),
        "child pid {pid} must be terminated after Job Object close + kill"
    );
}

#[tokio::test]
async fn drop_without_shutdown_kills_child_aborts_reader_and_releases_shared_state() {
    let tmp = tempfile::tempdir().unwrap();
    let child = spawn_sleeping_tree();
    let pid = child.id().expect("spawned child PID");
    let job = WindowsJobObject::new();
    if let Some(ref j) = job {
        assert!(j.attach_child(&child), "attach child to Job Object");
    }

    let (client_stdin, _server_stdin) = tokio::io::duplex(4096);
    let (_server_stdout, client_stdout) = tokio::io::duplex(4096);
    let client = TsLspClient::start_with_streams(
        tmp.path().to_path_buf(),
        client_stdout,
        client_stdin,
        Some(child),
        job,
        false,
    );
    assert!(is_os_pid_alive(pid));
    let weak = client.weak_shared();

    drop(client);

    // Give Tokio scheduler a brief turn to drop the aborted reader task.
    for _ in 0..20 {
        if weak.upgrade().is_none() && !is_os_pid_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(
        weak.upgrade().is_none(),
        "dropping TsLspClient must abort reader task and release SharedState"
    );
    assert!(
        !is_os_pid_alive(pid),
        "dropping TsLspClient must close Job Object and terminate child pid {pid}"
    );
}

#[test]
fn resolve_cmd_shim_js_entry_resolves_npm_pnpm_and_logs_unresolvable_fallback() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Standard npm shim (`%dp0%\node_modules\...`) with sibling node.exe absent
    let npm_dir = tmp.path().join("npm_global");
    let npm_entry = npm_dir
        .join("node_modules")
        .join("typescript-language-server")
        .join("lib")
        .join("cli.mjs");
    std::fs::create_dir_all(npm_entry.parent().unwrap()).unwrap();
    std::fs::write(&npm_entry, "// cli\n").unwrap();
    let npm_cmd = npm_dir.join("typescript-language-server.cmd");
    std::fs::write(
        &npm_cmd,
        "@ECHO off\r\nendLocal & \"%_prog%\"  \"%dp0%\\node_modules\\typescript-language-server\\lib\\cli.mjs\" %*\r\n",
    )
    .unwrap();

    let (prog, resolved) =
        resolve_cmd_shim_js_entry(&npm_cmd).expect("npm shim should resolve to cli.mjs");
    assert_eq!(prog, crate::lsp_resolve::node_binary());
    assert_eq!(resolved, npm_entry);

    let ws = tmp.path().join("empty_ws");
    std::fs::create_dir_all(&ws).unwrap();
    let path_env = std::env::join_paths([&npm_dir]).unwrap();
    let (cmd_prog, cmd_args) =
        resolve_tsls_command_in(&ws, None, Some(&path_env), true).unwrap();
    assert_eq!(cmd_prog, crate::lsp_resolve::node_binary());
    assert_eq!(
        cmd_args,
        vec![npm_entry.to_string_lossy().into_owned(), "--stdio".to_string()]
    );

    // 2. pnpm / `.bin` shim (`%~dp0..\typescript-language-server\lib\cli.mjs`) + sibling node.exe
    let pnpm_root = tmp.path().join("pnpm_store");
    let bin_dir = pnpm_root.join(".bin");
    let pnpm_entry = pnpm_root
        .join("typescript-language-server")
        .join("lib")
        .join("cli.mjs");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(pnpm_entry.parent().unwrap()).unwrap();
    std::fs::write(&pnpm_entry, "// pnpm cli\n").unwrap();
    let sibling_node = bin_dir.join(crate::lsp_resolve::node_binary());
    std::fs::write(&sibling_node, "").unwrap();
    let pnpm_cmd = bin_dir.join("typescript-language-server.cmd");
    std::fs::write(
        &pnpm_cmd,
        "@ECHO off\r\n\"%node_exe%\" \"%~dp0..\\typescript-language-server\\lib\\cli.mjs\" %*\r\n",
    )
    .unwrap();

    let (pnpm_prog, pnpm_resolved) =
        resolve_cmd_shim_js_entry(&pnpm_cmd).expect("pnpm shim should resolve to cli.mjs");
    assert_eq!(pnpm_prog, sibling_node.to_string_lossy().into_owned());
    assert_eq!(
        std::fs::canonicalize(pnpm_resolved).unwrap(),
        std::fs::canonicalize(pnpm_entry).unwrap()
    );

    // 3. Unresolvable `.cmd` shim falls back to `cmd.exe /C <shim> --stdio`
    let custom_dir = tmp.path().join("custom_bin");
    std::fs::create_dir_all(&custom_dir).unwrap();
    let custom_cmd = custom_dir.join("typescript-language-server.cmd");
    std::fs::write(&custom_cmd, "@echo off\r\ncall some-wrapper.exe %*\r\n").unwrap();
    assert!(resolve_cmd_shim_js_entry(&custom_cmd).is_none());

    let custom_path = std::env::join_paths([&custom_dir]).unwrap();
    let (fb_prog, fb_args) =
        resolve_tsls_command_in(&ws, None, Some(&custom_path), true).unwrap();
    assert_eq!(fb_prog, "cmd.exe");
    assert_eq!(
        fb_args,
        vec![
            "/C".to_string(),
            custom_cmd.to_string_lossy().into_owned(),
            "--stdio".to_string()
        ]
    );
}

/// Live integration smoke test verifying real `typescript-language-server` (`node.exe` ->
/// `tsserver.js` -> optional `typingsInstaller`) spawns cleanly and leaves ZERO `node.exe`
/// children/descendants of the test process after `TsLspClient::shutdown().await`.
///
/// Prerequisites: `node` (`node.exe`), `typescript-language-server`, and `typescript` installed
/// locally (`node_modules`) or globally (`npm i -g typescript-language-server typescript`).
///
/// Run manually with:
/// `cargo test -p ts-backend --lib live_ts_lsp_spawn_and_shutdown_leaves_no_node_children -- --ignored --nocapture`
#[ignore = "requires live node + typescript-language-server + typescript installed"]
#[tokio::test]
async fn live_ts_lsp_spawn_and_shutdown_leaves_no_node_children() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        r#"{ "compilerOptions": { "target": "ES2022", "module": "ESNext", "strict": true } }"#,
    )
    .unwrap();
    std::fs::write(
        root.join("src/index.ts"),
        "export function add(a: number, b: number): number { return a + b; }\n",
    )
    .unwrap();

    let self_pid = std::process::id();
    let before_nodes = descendant_node_pids(self_pid);

    let client = TsLspClient::spawn(root).expect("spawn real typescript-language-server");
    let pid = client.child_pid().expect("spawned LSP PID");
    assert!(
        client.wait_for_warm(Duration::from_secs(30)).await,
        "real typescript-language-server did not warm up within 30s"
    );

    let while_warm_nodes = descendant_node_pids(self_pid);
    assert!(
        while_warm_nodes.len() > before_nodes.len() && while_warm_nodes.contains(&pid),
        "expected spawned node.exe child pid {pid} among descendants while warm (before={before_nodes:?}, warm={while_warm_nodes:?})"
    );

    let weak = client.weak_shared();
    client.shutdown().await;
    drop(client);

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let surviving = descendant_node_pids(self_pid);
        if surviving.is_empty() || Instant::now() >= deadline {
            assert!(
                surviving.is_empty(),
                "leaked node.exe descendant(s) survived TsLspClient::shutdown: {surviving:?}"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        weak.upgrade().is_none(),
        "SharedState must be dropped after live shutdown"
    );
}
