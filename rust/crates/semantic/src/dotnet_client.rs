use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use crate::daemon_lease::is_unknown_method_error;
use crate::types::{canonical_windows_key, AgentResult, AgentResultExt};

/// Computes the canonical 16-char lowercase hex hash for a solution/project path,
/// matching .NET's `SHA256(Path.GetFullPath(slnPath).Replace('/', '\\').ToLowerInvariant())[..8]`.
pub fn solution_hash16(sln_path: &Path) -> String {
    let canonical = canonical_windows_key(sln_path);
    let digest = Sha256::digest(canonical.as_bytes());
    hex::encode(&digest[..8])
}

/// Pipe name (without `\\.\pipe\` prefix): `semantic-v2-<hash16>`.
pub fn pipe_name_for(sln_path: &Path) -> String {
    format!("semantic-v2-{}", solution_hash16(sln_path))
}

/// Full Windows Named Pipe path: `\\.\pipe\semantic-v2-<hash16>`.
pub fn pipe_path_for(sln_path: &Path) -> String {
    format!(r"\\.\pipe\{}", pipe_name_for(sln_path))
}

/// Base v2 state directory: `%LOCALAPPDATA%\semantic\v2`.
pub fn v2_state_dir() -> PathBuf {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    local_app_data.join("semantic").join("v2")
}

/// Registry JSON path: `%LOCALAPPDATA%\semantic\v2\daemons\<hash16>.json`.
pub fn registry_path_for(sln_path: &Path) -> PathBuf {
    v2_state_dir()
        .join("daemons")
        .join(format!("{}.json", solution_hash16(sln_path)))
}

/// Loading lock marker path: `%LOCALAPPDATA%\semantic\v2\loading\<hash16>.json`.
pub fn loading_marker_path_for(sln_path: &Path) -> PathBuf {
    v2_state_dir()
        .join("loading")
        .join(format!("{}.json", solution_hash16(sln_path)))
}

#[derive(Debug, Serialize)]
struct RpcRequest<'a> {
    id: String,
    method: &'a str,
    params: Value,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    #[allow(dead_code)]
    code: i32,
    message: String,
}

#[derive(Debug, Deserialize)]
struct RpcResponse {
    #[allow(dead_code)]
    id: Option<String>,
    result: Option<Value>,
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoadingMarker {
    pid: Option<u32>,
}

/// Thin NDJSON Windows Named Pipe client + non-inheriting detached auto-launcher for `Semantic.Daemon.exe`.
pub struct DotnetDaemonClient {
    sln_path: PathBuf,
    configuration: Option<String>,
    pipe_path: String,
    loading_marker: PathBuf,
    launch_lock: Mutex<()>,
    spawned_pid: std::sync::Mutex<Option<u32>>,
    req_seq: AtomicU64,
    warm_hint: AtomicBool,
    degraded_hint: AtomicBool,
    has_active_bg_build: AtomicBool,
    auto_restore_info: std::sync::Mutex<Option<Value>>,
    leased: AtomicBool,
    lease_unsupported: AtomicBool,
    lease_unsupported_logged: AtomicBool,
}

impl DotnetDaemonClient {
    pub fn new(sln_path: PathBuf) -> Self {
        Self::with_configuration(sln_path, None)
    }

    pub fn with_configuration(sln_path: PathBuf, configuration: Option<String>) -> Self {
        let pipe_path = pipe_path_for(&sln_path);
        let loading_marker = loading_marker_path_for(&sln_path);
        Self {
            sln_path,
            configuration,
            pipe_path,
            loading_marker,
            launch_lock: Mutex::new(()),
            spawned_pid: std::sync::Mutex::new(None),
            req_seq: AtomicU64::new(1),
            warm_hint: AtomicBool::new(false),
            degraded_hint: AtomicBool::new(false),
            has_active_bg_build: AtomicBool::new(false),
            auto_restore_info: std::sync::Mutex::new(None),
            leased: AtomicBool::new(false),
            lease_unsupported: AtomicBool::new(false),
            lease_unsupported_logged: AtomicBool::new(false),
        }
    }

    pub fn solution_path(&self) -> &Path {
        &self.sln_path
    }

    pub fn pipe_path(&self) -> &str {
        &self.pipe_path
    }

    pub fn is_degraded_fast(&self) -> bool {
        self.degraded_hint.load(Ordering::Relaxed)
    }

    pub fn auto_restore_info(&self) -> Option<Value> {
        self.auto_restore_info
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn capture_daemon_metadata(&self, res: &AgentResult) {
        if let Some(data) = res.data.as_ref() {
            if data.get("stillRunning").and_then(Value::as_bool) == Some(true) {
                self.has_active_bg_build.store(true, Ordering::Release);
            }
            if let Some(ar) = data.get("autoRestore") {
                if !ar.is_null() {
                    *self
                        .auto_restore_info
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(ar.clone());
                }
            }
            if let Some(deg) = data.get("degraded").and_then(Value::as_bool) {
                self.degraded_hint.store(deg || res.degraded, Ordering::Relaxed);
                return;
            }
        }
        if res.degraded {
            self.degraded_hint.store(true, Ordering::Relaxed);
        }
    }

    /// Polls C# daemon `health` ONLY when a prior `build` handed off to background.
    pub async fn poll_bg_builds_if_active(&self) -> Vec<Value> {
        if !self.has_active_bg_build.load(Ordering::Acquire) {
            return Vec::new();
        }
        match tokio::time::timeout(
            Duration::from_millis(500),
            self.send_rpc_once("health", json!({})),
        )
        .await
        {
            Ok(Ok(res)) if !res.is_error() => {
                self.capture_daemon_metadata(&res);
                let active = res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("activeBgBuilds"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if active == 0 {
                    self.has_active_bg_build.store(false, Ordering::Release);
                }
                res.data
                    .as_ref()
                    .and_then(|d| d.get("bgBuilds"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// Fast non-blocking warm probe (<0.2ms). Never spawns a daemon or blocks on MSBuild!
    pub fn is_warm_fast(&self) -> bool {
        if self.is_loading_marker_live() {
            self.warm_hint.store(false, Ordering::Relaxed);
            return false;
        }
        let reachable = self.probe_pipe_exists();
        self.warm_hint.store(reachable, Ordering::Relaxed);
        reachable
    }

    /// Non-blocking warm check including a quick `health` RPC if pipe is reachable.
    /// Also refreshes `degraded_hint` so `workspace(status)` accurately reports degraded daemons.
    pub async fn is_warm(&self) -> bool {
        if !self.is_warm_fast() {
            return false;
        }
        match tokio::time::timeout(
            Duration::from_millis(150),
            self.send_rpc_once("health", json!({})),
        )
        .await
        {
            Ok(Ok(res)) if !res.is_error() => {
                let ready = res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("ready").or_else(|| d.get("warm")))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let degraded = res.degraded
                    || res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("degraded"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                self.degraded_hint.store(degraded, Ordering::Relaxed);
                self.capture_daemon_metadata(&res);
                self.warm_hint.store(ready, Ordering::Relaxed);
                if ready
                    && !self.leased.load(Ordering::Acquire)
                    && !self.lease_unsupported.load(Ordering::Acquire)
                {
                    self.send_lease_best_effort().await;
                }
                ready
            }
            _ => {
                self.warm_hint.store(false, Ordering::Relaxed);
                false
            }
        }
    }

    /// Background pre-warm helper: spawns the daemon detached ONLY if not already running/loading/spawned.
    pub async fn start_warmup_background(&self) {
        let _guard = self.launch_lock.lock().await;
        self.leased.store(false, Ordering::Release);
        self.lease_unsupported.store(false, Ordering::Release);
        if self.probe_pipe_exists()
            || self.is_loading_marker_live()
            || self.is_own_spawned_pid_alive()
        {
            return;
        }
        match self.spawn_daemon_detached(true) {
            Ok(child) => {
                *self.spawned_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.pid());
                // Drop handle cleanly; PID stays tracked in `spawned_pid` to prevent single-session double-spawn.
            }
            Err(e) => {
                eprintln!(
                    "[semantic] prewarm skipped for '{}': {e}",
                    self.sln_path.display()
                );
            }
        }
    }


    async fn send_lease_best_effort(&self) {
        if self.lease_unsupported.load(Ordering::Acquire) {
            return;
        }
        let pid = std::process::id();
        match tokio::time::timeout(
            Duration::from_secs(1),
            self.send_rpc_once("lease", json!({ "hubPid": pid })),
        )
        .await
        {
            Ok(Ok(res)) if !res.is_error() => {
                self.leased.store(true, Ordering::Release);
            }
            Ok(Ok(res)) if is_unknown_method_error(&res.summary) => {
                self.lease_unsupported.store(true, Ordering::Release);
                if !self.lease_unsupported_logged.swap(true, Ordering::AcqRel) {
                    eprintln!(
                        "[semantic] [debug] C# daemon '{}' does not support 'lease' ({}); continuing without lease.",
                        self.pipe_path, res.summary
                    );
                }
            }
            Ok(Ok(res)) => {
                eprintln!(
                    "[semantic] C# daemon lease failed on '{}': {}",
                    self.pipe_path, res.summary
                );
            }
            Ok(Err(e)) => {
                eprintln!(
                    "[semantic] C# daemon lease RPC error on '{}': {e}",
                    self.pipe_path
                );
            }
            Err(_) => {
                eprintln!(
                    "[semantic] C# daemon lease RPC timed out on '{}'",
                    self.pipe_path
                );
            }
        }
    }

    /// Best-effort `"release"` RPC when a hub shuts down gracefully.
    pub async fn release_lease_best_effort(&self) {
        if !self.leased.swap(false, Ordering::AcqRel) {
            return;
        }
        if self.lease_unsupported.load(Ordering::Acquire) || !self.probe_pipe_exists() {
            return;
        }
        let pid = std::process::id();
        match tokio::time::timeout(
            Duration::from_millis(500),
            self.send_rpc_once("release", json!({ "hubPid": pid })),
        )
        .await
        {
            Ok(Ok(res)) if !res.is_error() => {}
            Ok(Ok(res)) if is_unknown_method_error(&res.summary) => {}
            Ok(Ok(res)) => {
                eprintln!(
                    "[semantic] C# daemon release failed on '{}': {}",
                    self.pipe_path, res.summary
                );
            }
            Ok(Err(e)) => {
                eprintln!(
                    "[semantic] C# daemon release RPC error on '{}': {e}",
                    self.pipe_path
                );
            }
            Err(_) => {
                eprintln!(
                    "[semantic] C# daemon release RPC timed out on '{}'",
                    self.pipe_path
                );
            }
        }
    }

    /// Ensures the daemon is running and sends one NDJSON RPC request, returning `AgentResult` directly.
    pub async fn call_tool(&self, method: &str, params: Value) -> AgentResult {
        if method.eq_ignore_ascii_case("shutdown") {
            self.leased.store(false, Ordering::Release);
        }
        // Fast path: if pipe is already listening, call immediately without taking launch_lock.
        if let Ok(res) = self.send_rpc_once(method, params.clone()).await {
            self.warm_hint.store(true, Ordering::Relaxed);
            self.capture_daemon_metadata(&res);
            if !method.eq_ignore_ascii_case("shutdown")
                && !self.leased.load(Ordering::Acquire)
                && !self.lease_unsupported.load(Ordering::Acquire)
            {
                self.send_lease_best_effort().await;
            }
            return res;
        }

        // Slow path: serialize daemon launch and wait for pipe to become ready.
        // Preview calls MUST NEVER trigger auto `dotnet restore` (strict Preview Isolation).
        let allow_auto_restore = !is_preview_call(method, &params);
        if let Err(e) = self.ensure_ready(allow_auto_restore).await {
            return AgentResult::error(e);
        }

        match self.send_rpc_once(method, params).await {
            Ok(res) => {
                self.warm_hint.store(true, Ordering::Relaxed);
                self.capture_daemon_metadata(&res);
                res
            }
            Err(e) => {
                self.warm_hint.store(false, Ordering::Relaxed);
                AgentResult::error(format!(
                    "C# daemon RPC '{method}' failed on '{}': {e}",
                    self.pipe_path
                ))
            }
        }
    }

    async fn ensure_ready(&self, allow_auto_restore: bool) -> Result<(), String> {
        let _guard = self.launch_lock.lock().await;
        self.leased.store(false, Ordering::Release);
        self.lease_unsupported.store(false, Ordering::Release);
        if self.probe_pipe_exists() && !self.is_loading_marker_live() {

            self.send_lease_best_effort().await;
            return Ok(());
        }

        let mut spawned_child: Option<DetachedChild> = None;
        if !self.probe_pipe_exists()
            && !self.is_loading_marker_live()
            && !self.is_own_spawned_pid_alive()
        {
            let child = self.spawn_daemon_detached(allow_auto_restore)?;
            *self.spawned_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.pid());
            spawned_child = Some(child);
        }

        let timeout_secs = std::env::var("SEMANTIC_DAEMON_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(120);
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let mut delay_ms = 50u64;

        loop {
            if self.probe_pipe_exists() && !self.is_loading_marker_live() {

                if let Ok(res) = self.send_rpc_once("health", json!({})).await {
                    if !res.is_error() {
                        self.warm_hint.store(true, Ordering::Relaxed);
                        self.degraded_hint.store(res.degraded, Ordering::Relaxed);
                        self.capture_daemon_metadata(&res);
                        self.send_lease_best_effort().await;
                        return Ok(());
                    }
                }
            }

            if let Some(ref mut child) = spawned_child {
                if let Some(exit_code) = child.try_wait() {
                    // Exit code 0 can mean a concurrent sibling daemon won the OS Mutex race — allow brief
                    // grace for the winning daemon to publish its loading marker or named pipe before failing.
                    let mut sibling_active =
                        exit_code == 0 && (self.probe_pipe_exists() || self.is_loading_marker_live());
                    if exit_code == 0 && !sibling_active {
                        for _ in 0..5 {
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            if self.probe_pipe_exists() || self.is_loading_marker_live() {
                                sibling_active = true;
                                break;
                            }
                        }
                    }
                    if sibling_active {
                        spawned_child = None;
                    } else {
                        return Err(format!(
                            "Semantic.Daemon exited early (code {exit_code}) while loading '{}'.",
                            self.sln_path.display()
                        ));
                    }
                }
            }

            if Instant::now() >= deadline {
                return Err(format!(
                    "Timed out after {timeout_secs}s waiting for Semantic.Daemon pipe '{}' for '{}'.",
                    self.pipe_path,
                    self.sln_path.display()
                ));
            }

            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            delay_ms = (delay_ms + 25).min(200);
        }
    }

    fn is_own_spawned_pid_alive(&self) -> bool {
        let mut guard = self.spawned_pid.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pid) = *guard else {
            return false;
        };
        if crate::daemon_lease::is_pid_alive(pid) {
            true
        } else {
            *guard = None;
            false
        }
    }

    fn spawn_daemon_detached(&self, allow_auto_restore: bool) -> Result<DetachedChild, String> {
        let launch = locate_daemon_executable(&self.sln_path).ok_or_else(|| {
            "Could not locate Semantic.Daemon.exe (set SEMANTIC_DAEMON_EXE or run tools/install.ps1).".to_string()
        })?;

        let mut args: Vec<String> = Vec::new();
        let (app_name, cmd_args) = match launch {
            DaemonLaunch::Exe(exe) => {
                args.push(self.sln_path.to_string_lossy().to_string());
                if let Some(ref cfg) = self.configuration {
                    if !cfg.trim().is_empty() {
                        args.push(cfg.trim().to_string());
                    }
                }
                if !allow_auto_restore {
                    args.push("--no-auto-restore".to_string());
                }
                (Some(exe), args)
            }
            DaemonLaunch::DotnetDll(dll) => {
                args.push(dll.to_string_lossy().to_string());
                args.push(self.sln_path.to_string_lossy().to_string());
                if let Some(ref cfg) = self.configuration {
                    if !cfg.trim().is_empty() {
                        args.push(cfg.trim().to_string());
                    }
                }
                if !allow_auto_restore {
                    args.push("--no-auto-restore".to_string());
                }
                (None, args)
            }
        };

        spawn_detached_no_inherit(app_name.as_deref(), &cmd_args)
    }

    /// Checks `%LOCALAPPDATA%\semantic\v2\loading\<hash16>.json`.
    /// Corrupt/truncated markers older than 250ms (outside an atomic rename window) are deleted and treated as stale!
    fn is_loading_marker_live(&self) -> bool {
        if !self.loading_marker.is_file() {
            return false;
        }
        if let Ok(text) = std::fs::read_to_string(&self.loading_marker) {
            if let Ok(marker) = serde_json::from_str::<LoadingMarker>(&text) {
                if let Some(pid) = marker.pid {
                    if crate::daemon_lease::is_pid_alive(pid) {
                        return true;
                    }
                    // Dead PID -> clean up stale marker immediately.
                    let _ = std::fs::remove_file(&self.loading_marker);
                    return false;
                }
            }
        }
        // Unparseable or missing PID: only give a brief 250ms grace window in case another process is mid-write.
        let recently_created = self
            .loading_marker
            .metadata()
            .and_then(|m| m.modified())
            .and_then(|t| t.elapsed().map_err(|_| std::io::Error::other("clock")))
            .map(|age| age < Duration::from_millis(250))
            .unwrap_or(false);
        if !recently_created {
            let _ = std::fs::remove_file(&self.loading_marker);
            return false;
        }
        true
    }

    #[cfg(windows)]
    fn probe_pipe_exists(&self) -> bool {
        // Pure std::fs probe so it works both inside and outside a Tokio runtime (zero reactor dependency).
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.pipe_path)
        {
            Ok(_) => true,
            Err(e) if e.raw_os_error() == Some(231) => true, // ERROR_PIPE_BUSY => server exists
            Err(_) => false,
        }
    }

    #[cfg(not(windows))]
    fn probe_pipe_exists(&self) -> bool {
        false
    }

    #[cfg(windows)]
    async fn send_rpc_once(&self, method: &str, params: Value) -> Result<AgentResult, String> {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut client = None;
        for attempt in 0..50 {
            match ClientOptions::new().open(&self.pipe_path) {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(e) if e.raw_os_error() == Some(231) && attempt < 49 => {
                    // ERROR_PIPE_BUSY
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(format!("Named pipe connect failed: {e}")),
            }
        }
        let client = client.ok_or_else(|| "Named pipe stayed busy".to_string())?;

        let id = self.req_seq.fetch_add(1, Ordering::Relaxed).to_string();
        let req = RpcRequest { id, method, params };
        let mut line =
            serde_json::to_string(&req).map_err(|e| format!("Serialize RPC request failed: {e}"))?;
        line.push('\n');

        let (read_half, mut write_half) = tokio::io::split(client);
        write_half
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("Pipe write failed: {e}"))?;
        write_half
            .flush()
            .await
            .map_err(|e| format!("Pipe flush failed: {e}"))?;

        let mut reader = BufReader::new(read_half);
        let mut resp_line = String::new();
        let n = reader
            .read_line(&mut resp_line)
            .await
            .map_err(|e| format!("Pipe read failed: {e}"))?;
        if n == 0 {
            return Err("Daemon closed named pipe before sending a response.".to_string());
        }

        let trimmed = resp_line.trim_start_matches('\u{feff}').trim();
        let rpc: RpcResponse = serde_json::from_str(trimmed)
            .map_err(|e| format!("Invalid NDJSON response from daemon: {e}"))?;

        if let Some(err) = rpc.error {
            return Ok(AgentResult::error(err.message));
        }
        let Some(result_val) = rpc.result else {
            return Err("Daemon response missing both 'result' and 'error'.".to_string());
        };
        if let Ok(agent_res) = serde_json::from_value::<AgentResult>(result_val.clone()) {
            return Ok(agent_res);
        }
        if result_val.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(AgentResult::ok("ok", result_val));
        }
        Err("Daemon response has invalid 'result' payload.".to_string())
    }

    #[cfg(not(windows))]
    async fn send_rpc_once(&self, _method: &str, _params: Value) -> Result<AgentResult, String> {
        Err("Windows Named Pipes are only supported on Windows.".to_string())
    }
}

fn is_preview_call(method: &str, params: &Value) -> bool {
    if !matches!(method.to_ascii_lowercase().as_str(), "refactor" | "cleanup") {
        return false;
    }
    let op = params
        .get("operation")
        .or_else(|| params.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(op.as_str(), "commit" | "undo") {
        return false;
    }
    let mode = params
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("preview")
        .trim()
        .to_ascii_lowercase();
    !matches!(mode.as_str(), "apply" | "commit")
}

// ---------------- Win32 Detached Spawn (bInheritHandles = FALSE) ----------------

#[cfg(windows)]
pub(crate) struct DetachedChild {
    handle: windows_sys::Win32::Foundation::HANDLE,
    pid: u32,
}

#[cfg(windows)]
unsafe impl Send for DetachedChild {}

#[cfg(windows)]
impl DetachedChild {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn try_wait(&mut self) -> Option<u32> {
        use windows_sys::Win32::Foundation::STILL_ACTIVE;
        use windows_sys::Win32::System::Threading::GetExitCodeProcess;
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(self.handle, &mut code) };
        if ok != 0 && code != STILL_ACTIVE as u32 {
            Some(code)
        } else {
            None
        }
    }
}

#[cfg(windows)]
impl Drop for DetachedChild {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(not(windows))]
pub(crate) struct DetachedChild {
    child: std::process::Child,
}

#[cfg(not(windows))]
impl DetachedChild {
    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }
    pub(crate) fn try_wait(&mut self) -> Option<u32> {
        self.child
            .try_wait()
            .ok()
            .flatten()
            .map(|s| s.code().unwrap_or(1) as u32)
    }
}

/// Spawns a detached daemon via Win32 `CreateProcessW(..., bInheritHandles = FALSE, ...)` so the child
/// NEVER inherits parent stdout/stderr pipes (preventing piped CLI hangs forever!).
#[cfg(windows)]
pub(crate) fn spawn_detached_no_inherit(
    exe_path: Option<&Path>,
    args: &[String],
) -> Result<DetachedChild, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
        DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let program = match exe_path {
        Some(p) => quote_win_arg(&p.to_string_lossy()),
        None => "dotnet".to_string(),
    };
    let mut cmdline = program;
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(&quote_win_arg(a));
    }

    let mut cmd_wide: Vec<u16> = OsStr::new(&cmdline)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let app_wide: Option<Vec<u16>> = exe_path.map(|p| {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    });
    let app_ptr = app_wide
        .as_ref()
        .map(|v| v.as_ptr())
        .unwrap_or(std::ptr::null());

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let base_flags = CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW;
    // Try CREATE_BREAKAWAY_FROM_JOB first so detached daemons survive short-lived job-wrapped CLI shells;
    // fall back cleanly to `base_flags` if the parent Job Object denies breakaway (ERROR_ACCESS_DENIED).
    let mut cmd_try = cmd_wide.clone();
    let mut ok = unsafe {
        CreateProcessW(
            app_ptr,
            cmd_try.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0, // FALSE: do NOT inherit any handles!
            base_flags | CREATE_BREAKAWAY_FROM_JOB,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 && std::io::Error::last_os_error().raw_os_error() == Some(5) {
        pi = unsafe { std::mem::zeroed() };
        ok = unsafe {
            CreateProcessW(
                app_ptr,
                cmd_wide.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0, // FALSE: do NOT inherit any handles!
                base_flags,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            )
        };
    }

    if ok == 0 {
        let err = std::io::Error::last_os_error();
        return Err(format!("CreateProcessW failed for detached daemon: {err}"));
    }

    if !pi.hThread.is_null() {
        unsafe {
            CloseHandle(pi.hThread);
        }
    }

    Ok(DetachedChild {
        handle: pi.hProcess,
        pid: pi.dwProcessId,
    })
}

#[cfg(not(windows))]
pub(crate) fn spawn_detached_no_inherit(
    exe_path: Option<&Path>,
    args: &[String],
) -> Result<DetachedChild, String> {
    use std::process::{Command, Stdio};
    let mut cmd = match exe_path {
        Some(p) => Command::new(p),
        None => Command::new("dotnet"),
    };
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn Semantic.Daemon: {e}"))?;
    Ok(DetachedChild { child })
}

/// Quotes a Windows command-line argument per Microsoft C/C++ argv parsing rules.
#[cfg(windows)]
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

enum DaemonLaunch {
    Exe(PathBuf),
    DotnetDll(PathBuf),
}

fn locate_daemon_executable(sln_path: &Path) -> Option<DaemonLaunch> {
    if let Some(env_exe) = std::env::var_os("SEMANTIC_DAEMON_EXE") {
        let p = PathBuf::from(env_exe);
        if p.is_file() {
            return Some(classify_launch(p));
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            for candidate in [
                exe_dir.join("daemon").join("Semantic.Daemon.exe"),
                exe_dir.join("daemon").join("Semantic.Daemon.dll"),
                exe_dir.join("..").join("daemon").join("Semantic.Daemon.exe"),
                exe_dir.join("..").join("daemon").join("Semantic.Daemon.dll"),
                exe_dir.join("Semantic.Daemon.exe"),
                exe_dir.join("Semantic.Daemon.dll"),
            ] {
                if candidate.is_file() {
                    return Some(classify_launch(candidate));
                }
            }

            let mut cur = Some(exe_dir);
            for _ in 0..8 {
                let Some(dir) = cur else { break };
                if let Some(found) = find_dev_daemon_in_repo(dir) {
                    return Some(found);
                }
                cur = dir.parent();
            }
        }
    }

    if let Some(sln_dir) = sln_path.parent() {
        if let Some(found) = find_dev_daemon_in_repo(sln_dir) {
            return Some(found);
        }
    }

    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let daemon_dir = PathBuf::from(local)
            .join("semantic")
            .join("bin")
            .join("daemon");
        for name in ["Semantic.Daemon.exe", "Semantic.Daemon.dll"] {
            let p = daemon_dir.join(name);
            if p.is_file() {
                return Some(classify_launch(p));
            }
        }
    }

    None
}

fn find_dev_daemon_in_repo(repo_root: &Path) -> Option<DaemonLaunch> {
    let bin_dir = repo_root.join("src").join("Semantic.Daemon").join("bin");
    if !bin_dir.is_dir() {
        return None;
    }
    for cfg in ["Release", "Debug"] {
        let cfg_dir = bin_dir.join(cfg);
        let Ok(entries) = std::fs::read_dir(&cfg_dir) else {
            continue;
        };
        let mut tfms: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        tfms.sort();
        tfms.reverse();
        for tfm in tfms {
            let exe = tfm.join("Semantic.Daemon.exe");
            if exe.is_file() {
                return Some(DaemonLaunch::Exe(exe));
            }
            let dll = tfm.join("Semantic.Daemon.dll");
            if dll.is_file() {
                return Some(DaemonLaunch::DotnetDll(dll));
            }
        }
    }
    None
}

fn classify_launch(path: PathBuf) -> DaemonLaunch {
    if path
        .extension()
        .map(|e| e.eq_ignore_ascii_case("dll"))
        .unwrap_or(false)
    {
        DaemonLaunch::DotnetDll(path)
    } else {
        DaemonLaunch::Exe(path)
    }
}
