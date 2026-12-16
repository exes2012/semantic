use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

use crate::daemon_lease::{
    is_pid_alive, is_unknown_method_error, orphan_grace_from_env, DaemonLeaseSet,
    LEASE_SWEEP_INTERVAL,
};
use crate::dotnet_client::{spawn_detached_no_inherit, v2_state_dir, DetachedChild};
use crate::types::{canonical_windows_key, AgentResult, AgentResultExt};
use rust_backend::RustWorkspaceBackend;

const DEFAULT_IDLE_SECS: u64 = 900;

/// Normalizes a Rust workspace entry point (`Cargo.toml` or workspace root dir) to its root dir.
pub fn normalize_rust_workspace_root(entry_point: &Path) -> PathBuf {
    let is_cargo_toml = entry_point
        .file_name()
        .map(|n| n.to_string_lossy().eq_ignore_ascii_case("cargo.toml"))
        .unwrap_or(false);
    if is_cargo_toml {
        entry_point
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| entry_point.to_path_buf())
    } else {
        entry_point.to_path_buf()
    }
}

/// Computes the canonical 16-char lowercase hex hash for a Rust workspace root.
pub fn rust_workspace_hash16(entry_point: &Path) -> String {
    let root = normalize_rust_workspace_root(entry_point);
    let canonical = canonical_windows_key(&root);
    let digest = Sha256::digest(canonical.as_bytes());
    hex::encode(&digest[..8])
}

/// Windows Named Pipe name (without `\\.\pipe\` prefix): `semantic-rust-v2-<hash16>`.
pub fn rust_pipe_name_for(entry_point: &Path) -> String {
    format!("semantic-rust-v2-{}", rust_workspace_hash16(entry_point))
}

/// Full Windows Named Pipe path: `\\.\pipe\semantic-rust-v2-<hash16>`.
pub fn rust_pipe_path_for(entry_point: &Path) -> String {
    format!(r"\\.\pipe\{}", rust_pipe_name_for(entry_point))
}

/// Registry JSON path: `%LOCALAPPDATA%\semantic\v2\rust-daemons\<hash16>.json`.
pub fn rust_registry_path_for(entry_point: &Path) -> PathBuf {
    v2_state_dir()
        .join("rust-daemons")
        .join(format!("{}.json", rust_workspace_hash16(entry_point)))
}

#[derive(Debug, Serialize, Deserialize)]
struct RpcRequest {
    id: String,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct RpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct RpcResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<AgentResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

// =============================================================================
// Daemon Server (`semantic --rust-daemon <cargo_toml_or_root>`)
// =============================================================================

#[cfg(windows)]
struct SingleInstanceMutex {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl SingleInstanceMutex {
    fn try_acquire(name: &str) -> Result<Option<Self>, String> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::CreateMutexW;

        let wide: Vec<u16> = OsStr::new(name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
        if handle.is_null() {
            let err = std::io::Error::last_os_error();
            return Err(format!("CreateMutexW failed for '{name}': {err}"));
        }
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(Self { handle }))
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceMutex {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Entry point for detached `semantic --rust-daemon <cargo_toml_or_root>` mode.
/// Holds a single shared `RustWorkspaceBackend` + `rust-analyzer` child per Cargo workspace
/// and serves concurrent NDJSON Named Pipe RPCs across MCP sessions, subagents, and CLI runs.
#[cfg(windows)]
pub async fn run_rust_daemon(entry_point: &Path) -> i32 {
    let root = normalize_rust_workspace_root(entry_point);
    let hash = rust_workspace_hash16(&root);
    let mutex_name = format!(r"Local\semantic-rust-v2-{hash}");

    let _instance_mutex = match SingleInstanceMutex::try_acquire(&mutex_name) {
        Ok(Some(guard)) => guard,
        Ok(None) => return 0, // Another daemon already owns this Cargo workspace.
        Err(e) => {
            eprintln!("[semantic --rust-daemon] {e}");
            return 1;
        }
    };

    let pipe_path = rust_pipe_path_for(&root);
    let registry_path = rust_registry_path_for(&root);
    write_daemon_registry(&registry_path, &root, &pipe_path);

    let backend = Arc::new(RustWorkspaceBackend::new(entry_point.to_path_buf()));

    let idle_secs = std::env::var("SEMANTIC_RUST_DAEMON_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_IDLE_SECS);
    let idle_ttl = if idle_secs == 0 {
        None
    } else {
        Some(Duration::from_secs(idle_secs))
    };

    let res = serve_rust_daemon_on_pipe(&pipe_path, Arc::clone(&backend), idle_ttl).await;
    backend.shutdown().await;
    let _ = std::fs::remove_file(&registry_path);

    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[semantic --rust-daemon] {e}");
            1
        }
    }
}

#[cfg(not(windows))]
pub async fn run_rust_daemon(_entry_point: &Path) -> i32 {
    eprintln!("[semantic --rust-daemon] Windows Named Pipes are only supported on Windows.");
    1
}

struct DaemonServerState {
    backend: Arc<RustWorkspaceBackend>,
    shutdown_notify: Notify,
    shutting_down: AtomicBool,
    in_flight: AtomicUsize,
    last_activity_secs: AtomicU64,
    leases: std::sync::Mutex<DaemonLeaseSet>,
}

struct InFlightCounter(Arc<DaemonServerState>);

impl InFlightCounter {
    fn enter(state: &Arc<DaemonServerState>) -> Self {
        state.in_flight.fetch_add(1, Ordering::AcqRel);
        state
            .last_activity_secs
            .store(unix_now_secs(), Ordering::Release);
        Self(Arc::clone(state))
    }
}

impl Drop for InFlightCounter {
    fn drop(&mut self) {
        self.0
            .last_activity_secs
            .store(unix_now_secs(), Ordering::Release);
        self.0.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs the NDJSON Windows Named Pipe server loop on `pipe_path` until `"shutdown"` RPC,
/// orphan lease expiration, or idle timeout.
/// Exported so integration tests can spin up isolated named-pipe daemons directly in-process.
#[cfg(windows)]
pub async fn serve_rust_daemon_on_pipe(
    pipe_path: &str,
    backend: Arc<RustWorkspaceBackend>,
    idle_ttl: Option<Duration>,
) -> Result<(), String> {
    serve_rust_daemon_on_pipe_with_options(
        pipe_path,
        backend,
        idle_ttl,
        orphan_grace_from_env(),
        LEASE_SWEEP_INTERVAL,
    )
    .await
}

/// Runs the NDJSON Windows Named Pipe server loop with explicit orphan grace and sweep intervals.
/// Exported for deterministic daemon lease integration tests.
#[cfg(windows)]
pub async fn serve_rust_daemon_on_pipe_with_options(
    pipe_path: &str,
    backend: Arc<RustWorkspaceBackend>,
    idle_ttl: Option<Duration>,
    orphan_grace: Duration,
    sweep_interval: Duration,
) -> Result<(), String> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(pipe_path)
        .map_err(|e| format!("Failed to create Rust daemon pipe '{pipe_path}': {e}"))?;

    let state = Arc::new(DaemonServerState {
        backend,
        shutdown_notify: Notify::new(),
        shutting_down: AtomicBool::new(false),
        in_flight: AtomicUsize::new(0),
        last_activity_secs: AtomicU64::new(unix_now_secs()),
        leases: std::sync::Mutex::new(DaemonLeaseSet::new()),
    });

    let watchdog = {
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            let mut poll = sweep_interval.max(Duration::from_millis(25));
            if let Some(ttl) = idle_ttl {
                poll = poll.min((ttl / 4).clamp(Duration::from_millis(25), Duration::from_secs(10)));
            }
            if orphan_grace < poll * 2 {
                poll = poll.min(
                    (orphan_grace / 4).clamp(Duration::from_millis(25), Duration::from_secs(10)),
                );
            }
            loop {
                tokio::time::sleep(poll).await;
                if st.shutting_down.load(Ordering::Acquire) {
                    return;
                }

                // Probe OS PID liveness outside the lease mutex.
                let pids = {
                    let leases = st.leases.lock().unwrap_or_else(|e| e.into_inner());
                    leases.pids()
                };
                let dead_pids: Vec<u32> =
                    pids.into_iter().filter(|&p| !is_pid_alive(p)).collect();

                let now = Instant::now();
                let active_bg = rust_backend::bg_build::active_bg_build_count();
                let in_flight = st.in_flight.load(Ordering::Acquire);
                if active_bg > 0 {
                    st.last_activity_secs
                        .store(unix_now_secs(), Ordering::Release);
                }

                let (ever_leased, orphan_ready) = {
                    let mut leases = st.leases.lock().unwrap_or_else(|e| e.into_inner());
                    if !dead_pids.is_empty() {
                        let dropped =
                            leases.drop_dead_with(now, |pid| !dead_pids.contains(&pid));
                        if !dropped.is_empty() {
                            eprintln!(
                                "[semantic --rust-daemon] dropped dead hub lease PID(s): {:?} (remaining={})",
                                dropped,
                                leases.active_count()
                            );
                        }
                    }
                    (
                        leases.ever_leased(),
                        leases.should_shutdown_orphan(now, orphan_grace, active_bg, in_flight),
                    )
                };

                if ever_leased {
                    if orphan_ready {
                        eprintln!(
                            "[semantic --rust-daemon] all hub leases empty for >= {}s; shutting down.",
                            orphan_grace.as_secs()
                        );
                        st.shutting_down.store(true, Ordering::Release);
                        st.shutdown_notify.notify_waiters();
                        return;
                    }
                } else if let Some(ttl) = idle_ttl {
                    let ttl_secs = ttl.as_secs().max(1);
                    if in_flight == 0 && active_bg == 0 {
                        let last = st.last_activity_secs.load(Ordering::Acquire);
                        if unix_now_secs().saturating_sub(last) >= ttl_secs {
                            eprintln!(
                                "[semantic --rust-daemon] idle TTL ({ttl_secs}s) expired; shutting down."
                            );
                            st.shutting_down.store(true, Ordering::Release);
                            st.shutdown_notify.notify_waiters();
                            return;
                        }
                    }
                }
            }
        })
    };

    loop {
        let notified = state.shutdown_notify.notified();
        tokio::select! {
            _ = notified => break,
            conn = server.connect() => {
                if let Err(e) = conn {
                    if state.shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    eprintln!("[semantic --rust-daemon] pipe connect error: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                let connected = server;
                // Immediately publish the next pipe instance before handling the accepted client
                // so concurrent callers never hit ERROR_FILE_NOT_FOUND.
                server = match ServerOptions::new().create(pipe_path) {
                    Ok(next) => next,
                    Err(e) => {
                        eprintln!("[semantic --rust-daemon] failed to recreate pipe instance: {e}");
                        break;
                    }
                };

                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    handle_pipe_connection(connected, st).await;
                });
            }
        }
    }

    watchdog.abort();

    // Briefly wait for active RPCs to finish writing their responses before closing.
    let drain_deadline = Instant::now() + Duration::from_secs(2);
    while state.in_flight.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    state.backend.shutdown().await;
    Ok(())
}

#[cfg(windows)]
async fn handle_pipe_connection(
    pipe: tokio::net::windows::named_pipe::NamedPipeServer,
    state: Arc<DaemonServerState>,
) {
    let _guard = InFlightCounter::enter(&state);
    let (read_half, mut write_half) = tokio::io::split(pipe);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    match reader.read_line(&mut line).await {
        Ok(0) | Err(_) => return,
        Ok(_) => {}
    }

    let trimmed = line.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return;
    }

    let req: RpcRequest = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(e) => {
            let err_resp = RpcResponse {
                id: None,
                result: None,
                error: Some(RpcError {
                    code: -32700,
                    message: format!("Invalid RPC JSON: {e}"),
                }),
            };
            let _ = write_rpc_response(&mut write_half, &err_resp).await;
            return;
        }
    };

    let method_lower = req.method.trim().to_ascii_lowercase();
    let mut trigger_shutdown = false;
    let mut skip_bg_attach = false;

    let mut result = match method_lower.as_str() {
        "health" => {
            let warm = state.backend.is_warm();
            let detail = state.backend.status_detail();
            let lease_count = state
                .leases
                .lock()
                .map(|l| l.active_count())
                .unwrap_or(0);
            AgentResult::ok(
                format!("Rust daemon ready (rust-analyzer={detail})."),
                json!({
                    "ready": true,
                    "warm": warm,
                    "detail": detail,
                    "pid": std::process::id(),
                    "lspPid": state.backend.lsp_pid(),
                    "leases": lease_count,
                    "activeBgBuilds": rust_backend::bg_build::active_bg_build_count(),
                }),
            )
        }
        "lease" => {
            skip_bg_attach = true;
            match parse_hub_pid(&req.params) {
                Ok(hub_pid) => {
                    let count = {
                        let mut leases = state.leases.lock().unwrap_or_else(|e| e.into_inner());
                        leases.register(hub_pid, Instant::now())
                    };
                    AgentResult::ok(
                        format!("Registered lease for hub PID {hub_pid} (leases={count})."),
                        json!({ "ok": true, "leases": count }),
                    )
                }
                Err(msg) => AgentResult::error(msg),
            }
        }
        "release" => {
            skip_bg_attach = true;
            match parse_hub_pid(&req.params) {
                Ok(hub_pid) => {
                    let count = {
                        let mut leases = state.leases.lock().unwrap_or_else(|e| e.into_inner());
                        leases.release(hub_pid, Instant::now())
                    };
                    AgentResult::ok(
                        format!("Released lease for hub PID {hub_pid} (leases={count})."),
                        json!({ "ok": true }),
                    )
                }
                Err(msg) => AgentResult::error(msg),
            }
        }
        "shutdown" => {
            skip_bg_attach = true;
            trigger_shutdown = true;
            AgentResult::ok("Rust daemon shutting down.", json!({ "shuttingDown": true }))
        }
        _ => state.backend.handle_tool(&req.method, req.params).await,
    };

    if !skip_bg_attach {
        let completed_bg = rust_backend::bg_build::take_any_completed_bg_builds();
        crate::bg_verify_hook::attach_bg_builds(&mut result, completed_bg);
    }

    let resp = RpcResponse {
        id: Some(req.id),
        result: Some(result),
        error: None,
    };
    let _ = write_rpc_response(&mut write_half, &resp).await;

    if trigger_shutdown {
        state.shutting_down.store(true, Ordering::Release);
        state.shutdown_notify.notify_waiters();
    }
}

fn parse_hub_pid(params: &Value) -> Result<u32, String> {
    let raw = params
        .get("hubPid")
        .or_else(|| params.get("request").and_then(|r| r.get("hubPid")))
        .and_then(Value::as_u64)
        .ok_or_else(|| "lease/release requires numeric 'hubPid'.".to_string())?;
    let pid = u32::try_from(raw)
        .ok()
        .filter(|&p| p > 0)
        .ok_or_else(|| "lease/release 'hubPid' must be a non-zero u32.".to_string())?;
    Ok(pid)
}

#[cfg(windows)]
async fn write_rpc_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    resp: &RpcResponse,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(resp)
        .unwrap_or_else(|e| format!("{{\"error\":{{\"code\":-32603,\"message\":\"Serialize error: {e}\"}}}}"));
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

fn write_daemon_registry(registry_path: &Path, root: &Path, pipe_path: &str) {
    if let Some(parent) = registry_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let payload = json!({
        "pid": std::process::id(),
        "root": root.to_string_lossy(),
        "pipe": pipe_path,
        "startedAtEpochSecs": unix_now_secs(),
    });
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        let tmp = registry_path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_ok() {
            let _ = std::fs::rename(&tmp, registry_path);
        }
    }
}

// =============================================================================
// Daemon Client (shared across MCP sessions, subagents, and CLI invocations)
// =============================================================================

/// Thin NDJSON Windows Named Pipe client + detached auto-launcher for `semantic --rust-daemon`.
pub struct RustDaemonClient {
    entry_point: PathBuf,
    pipe_path: String,
    launch_lock: Mutex<()>,
    spawned_pid: std::sync::Mutex<Option<u32>>,
    req_seq: AtomicU64,
    warm_hint: AtomicBool,
    has_active_bg_build: AtomicBool,
    leased: AtomicBool,
    lease_unsupported: AtomicBool,
    lease_unsupported_logged: AtomicBool,
    last_daemon_pid: std::sync::Mutex<Option<u32>>,
}

impl RustDaemonClient {
    pub fn new(entry_point: PathBuf) -> Self {
        let pipe_path = rust_pipe_path_for(&entry_point);
        Self::with_pipe_path(entry_point, pipe_path)
    }

    pub fn with_pipe_path(entry_point: PathBuf, pipe_path: String) -> Self {
        Self {
            entry_point,
            pipe_path,
            launch_lock: Mutex::new(()),
            spawned_pid: std::sync::Mutex::new(None),
            req_seq: AtomicU64::new(1),
            warm_hint: AtomicBool::new(false),
            has_active_bg_build: AtomicBool::new(false),
            leased: AtomicBool::new(false),
            lease_unsupported: AtomicBool::new(false),
            lease_unsupported_logged: AtomicBool::new(false),
            last_daemon_pid: std::sync::Mutex::new(None),
        }
    }

    pub fn has_spawned_or_connected(&self) -> bool {
        self.spawned_pid
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
            || self.leased.load(Ordering::Acquire)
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
                        "[semantic] [debug] rust daemon '{}' does not support 'lease' ({}); continuing without lease.",
                        self.pipe_path, res.summary
                    );
                }
            }
            Ok(Ok(res)) => {
                eprintln!(
                    "[semantic] rust daemon lease failed on '{}': {}",
                    self.pipe_path, res.summary
                );
            }
            Ok(Err(e)) => {
                eprintln!(
                    "[semantic] rust daemon lease RPC error on '{}': {e}",
                    self.pipe_path
                );
            }
            Err(_) => {
                eprintln!(
                    "[semantic] rust daemon lease RPC timed out on '{}'",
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
                    "[semantic] rust daemon release failed on '{}': {}",
                    self.pipe_path, res.summary
                );
            }
            Ok(Err(e)) => {
                eprintln!(
                    "[semantic] rust daemon release RPC error on '{}': {e}",
                    self.pipe_path
                );
            }
            Err(_) => {
                eprintln!(
                    "[semantic] rust daemon release RPC timed out on '{}'",
                    self.pipe_path
                );
            }
        }
    }

    fn note_daemon_pid(&self, res: &AgentResult) {
        let Some(pid) = res
            .data
            .as_ref()
            .and_then(|d| d.get("pid"))
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
        else {
            return;
        };
        let mut guard = self.last_daemon_pid.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != Some(pid) {
            *guard = Some(pid);
            self.leased.store(false, Ordering::Release);
            self.lease_unsupported.store(false, Ordering::Release);
        }
    }

    /// Polls the daemon's `health` endpoint ONLY when a prior `build` handed off to background.
    /// Zero overhead (1 atomic load) when no background build is active.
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

    pub fn pipe_path(&self) -> &str {
        &self.pipe_path
    }

    /// Fast non-blocking warm probe (<0.2ms). Returns true when the shared daemon pipe is reachable.
    pub fn is_warm_fast(&self) -> bool {
        let reachable = self.probe_pipe_exists();
        if !reachable {
            self.warm_hint.store(false, Ordering::Relaxed);
        }
        reachable && self.warm_hint.load(Ordering::Relaxed)
    }

    /// Non-blocking warm check including a quick `health` RPC (150ms timeout).
    pub async fn is_warm(&self) -> bool {
        if !self.probe_pipe_exists() {
            self.warm_hint.store(false, Ordering::Relaxed);
            return false;
        }
        match tokio::time::timeout(
            Duration::from_millis(150),
            self.send_rpc_once("health", json!({})),
        )
        .await
        {
            Ok(Ok(res)) if !res.is_error() => {
                self.note_daemon_pid(&res);
                let warm = res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("warm"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.warm_hint.store(warm, Ordering::Relaxed);
                if !self.leased.load(Ordering::Acquire) && !self.lease_unsupported.load(Ordering::Acquire) {
                    self.send_lease_best_effort().await;
                }
                warm
            }
            _ => {
                self.warm_hint.store(false, Ordering::Relaxed);
                false
            }
        }
    }

    /// Idempotently spawns the detached `--rust-daemon` process in the background (non-blocking).
    pub async fn start_warmup_background(&self) {
        let _guard = self.launch_lock.lock().await;
        if self.probe_pipe_exists() || self.is_own_spawned_pid_alive() {
            return;
        }
        match self.spawn_daemon_detached() {
            Ok(child) => {
                *self.spawned_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.pid());
            }
            Err(e) => {
                eprintln!(
                    "[semantic] rust daemon prewarm skipped for '{}': {e}",
                    self.entry_point.display()
                );
            }
        }
    }

    /// Sends a tool request to the shared Rust daemon, spawning it automatically if not running.
    pub async fn call_tool(&self, method: &str, mut params: Value) -> AgentResult {
        if method.eq_ignore_ascii_case("build") {
            if let Ok(raw) = std::env::var("SEMANTIC_MCP_SOFT_TIMEOUT_SEC") {
                if let Ok(secs) = raw.trim().parse::<u64>() {
                    if let Value::Object(ref mut map) = params {
                        map.entry("softTimeoutSec".to_string())
                            .or_insert_with(|| json!(secs.clamp(1, 600)));
                    }
                }
            }
        }
        if let Ok(res) = self.send_rpc_once(method, params.clone()).await {
            if !res.degraded && !res.is_error() {
                self.warm_hint.store(true, Ordering::Relaxed);
            }
            if res
                .data
                .as_ref()
                .and_then(|d| d.get("stillRunning"))
                .and_then(Value::as_bool)
                == Some(true)
            {
                self.has_active_bg_build.store(true, Ordering::Release);
            }
            if !method.eq_ignore_ascii_case("shutdown")
                && !self.leased.load(Ordering::Acquire)
                && !self.lease_unsupported.load(Ordering::Acquire)
            {
                self.send_lease_best_effort().await;
            }
            return res;
        }

        if let Err(e) = self.ensure_ready().await {
            return AgentResult::error(e);
        }

        match self.send_rpc_once(method, params.clone()).await {
            Ok(res) => {
                if !res.degraded && !res.is_error() {
                    self.warm_hint.store(true, Ordering::Relaxed);
                }
                if res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("stillRunning"))
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    self.has_active_bg_build.store(true, Ordering::Release);
                }
                res
            }
            Err(first_err) => {
                // One retry in case the daemon just exited on idle timeout between probe and write.
                self.warm_hint.store(false, Ordering::Relaxed);
                if self.ensure_ready().await.is_ok() {
                    if let Ok(res) = self.send_rpc_once(method, params).await {
                        if res
                            .data
                            .as_ref()
                            .and_then(|d| d.get("stillRunning"))
                            .and_then(Value::as_bool)
                            == Some(true)
                        {
                            self.has_active_bg_build.store(true, Ordering::Release);
                        }
                        return res;
                    }
                }
                AgentResult::error(format!(
                    "Rust daemon RPC '{method}' failed on '{}': {first_err}",
                    self.pipe_path
                ))
            }
        }
    }

    /// Sends graceful `"shutdown"` to the shared Rust daemon (called only on explicit close/shutdown).
    pub async fn shutdown_remote(&self) {
        self.leased.store(false, Ordering::Release);
        if !self.probe_pipe_exists() {
            return;
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.send_rpc_once("shutdown", json!({})),
        )
        .await;
        self.warm_hint.store(false, Ordering::Relaxed);
    }

    async fn ensure_ready(&self) -> Result<(), String> {
        let _guard = self.launch_lock.lock().await;
        self.leased.store(false, Ordering::Release);
        self.lease_unsupported.store(false, Ordering::Release);
        if self.probe_pipe_exists() {
            if let Ok(res) = self.send_rpc_once("health", json!({})).await {
                if !res.is_error() {
                    self.note_daemon_pid(&res);
                    let warm = res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("warm"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    self.warm_hint.store(warm, Ordering::Relaxed);
                    self.send_lease_best_effort().await;
                    return Ok(());
                }
            }
        }

        let mut spawned_child: Option<DetachedChild> = None;
        if !self.probe_pipe_exists() && !self.is_own_spawned_pid_alive() {
            let child = self.spawn_daemon_detached()?;
            *self.spawned_pid.lock().unwrap_or_else(|e| e.into_inner()) = Some(child.pid());
            spawned_child = Some(child);
        }

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut delay_ms = 25u64;

        loop {
            if self.probe_pipe_exists() {
                if let Ok(res) = self.send_rpc_once("health", json!({})).await {
                    if !res.is_error() {
                        self.note_daemon_pid(&res);
                        let warm = res
                            .data
                            .as_ref()
                            .and_then(|d| d.get("warm"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        self.warm_hint.store(warm, Ordering::Relaxed);
                        self.send_lease_best_effort().await;
                        return Ok(());
                    }
                }
            }

            if let Some(ref mut child) = spawned_child {
                if let Some(exit_code) = child.try_wait() {
                    let mut sibling_active = exit_code == 0 && self.probe_pipe_exists();
                    if exit_code == 0 && !sibling_active {
                        for _ in 0..5 {
                            tokio::time::sleep(Duration::from_millis(60)).await;
                            if self.probe_pipe_exists() {
                                sibling_active = true;
                                break;
                            }
                        }
                    }
                    if sibling_active {
                        spawned_child = None;
                    } else {
                        return Err(format!(
                            "Rust daemon exited early (code {exit_code}) for '{}'.",
                            self.entry_point.display()
                        ));
                    }
                }
            }

            if Instant::now() >= deadline {
                return Err(format!(
                    "Timed out waiting for Rust daemon pipe '{}' for '{}'.",
                    self.pipe_path,
                    self.entry_point.display()
                ));
            }

            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            delay_ms = (delay_ms + 25).min(150);
        }
    }

    fn is_own_spawned_pid_alive(&self) -> bool {
        let mut guard = self.spawned_pid.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pid) = *guard else {
            return false;
        };
        if is_pid_alive(pid) {
            true
        } else {
            *guard = None;
            false
        }
    }

    fn spawn_daemon_detached(&self) -> Result<DetachedChild, String> {
        let exe = locate_self_daemon_exe().ok_or_else(|| {
            "Could not locate semantic.exe to spawn --rust-daemon.".to_string()
        })?;
        let args = vec![
            "--rust-daemon".to_string(),
            self.entry_point.to_string_lossy().to_string(),
        ];
        spawn_detached_no_inherit(Some(&exe), &args)
    }

    #[cfg(windows)]
    fn probe_pipe_exists(&self) -> bool {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.pipe_path)
        {
            Ok(_) => true,
            Err(e) if e.raw_os_error() == Some(231) => true,
            Err(_) => false,
        }
    }

    #[cfg(not(windows))]
    fn probe_pipe_exists(&self) -> bool {
        false
    }

    #[cfg(windows)]
    pub async fn send_rpc_once(&self, method: &str, params: Value) -> Result<AgentResult, String> {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut client = None;
        for attempt in 0..50 {
            match ClientOptions::new().open(&self.pipe_path) {
                Ok(c) => {
                    client = Some(c);
                    break;
                }
                Err(e) if e.raw_os_error() == Some(231) && attempt < 49 => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(format!("Named pipe connect failed: {e}")),
            }
        }
        let client = client.ok_or_else(|| "Named pipe stayed busy".to_string())?;

        let id = self.req_seq.fetch_add(1, Ordering::Relaxed).to_string();
        let req = RpcRequest {
            id,
            method: method.to_string(),
            params,
        };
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
            return Err("Rust daemon closed named pipe before sending a response.".to_string());
        }

        let trimmed = resp_line.trim_start_matches('\u{feff}').trim();
        let rpc: Value = serde_json::from_str(trimmed)
            .map_err(|e| format!("Invalid NDJSON response from Rust daemon: {e}"))?;

        if let Some(err) = rpc.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Rust daemon RPC error");
            return Ok(AgentResult::error(msg));
        }
        let Some(result_val) = rpc.get("result").filter(|v| !v.is_null()).cloned() else {
            return Err("Rust daemon response missing both 'result' and 'error'.".to_string());
        };
        if let Ok(agent_res) = serde_json::from_value::<AgentResult>(result_val.clone()) {
            return Ok(agent_res);
        }
        if result_val.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(AgentResult::ok("ok", result_val));
        }
        Err("Invalid NDJSON 'result' payload from Rust daemon.".to_string())
    }

    #[cfg(not(windows))]
    pub async fn send_rpc_once(&self, _method: &str, _params: Value) -> Result<AgentResult, String> {
        Err("Windows Named Pipes are only supported on Windows.".to_string())
    }
}

/// Decides whether `RustBackendHandle` should connect to a shared background `--rust-daemon`
/// or run `RustWorkspaceBackend` in-process.
pub fn should_use_rust_daemon() -> bool {
    if !cfg!(windows) {
        return false;
    }
    if let Ok(raw) = std::env::var("SEMANTIC_RUST_DAEMON") {
        let lower = raw.trim().to_ascii_lowercase();
        if matches!(lower.as_str(), "0" | "false" | "off" | "inproc" | "no") {
            return false;
        }
        if matches!(lower.as_str(), "1" | "true" | "on" | "yes" | "daemon") {
            return locate_self_daemon_exe().is_some();
        }
    }
    // Default ON only when invoked via the real `semantic.exe` binary (never inside `cargo test` harnesses!).
    std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
        })
        .is_some_and(|name| name == "semantic.exe" || name.starts_with("semantic.exe.old"))
}

fn locate_self_daemon_exe() -> Option<PathBuf> {
    if let Some(env_exe) = std::env::var_os("SEMANTIC_EXE") {
        let p = PathBuf::from(env_exe);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let name = exe
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if name == "semantic.exe" && exe.is_file() {
            return Some(exe);
        }
        if name.starts_with("semantic.exe.old") {
            if let Some(dir) = exe.parent() {
                let canonical = dir.join("semantic.exe");
                if canonical.is_file() {
                    return Some(canonical);
                }
            }
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local)
            .join("semantic")
            .join("bin")
            .join("semantic.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}
