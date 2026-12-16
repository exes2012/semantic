//! Non-killing soft-timeout handoff for long-running `build` commands (Rust & TypeScript).
//!
//! MCP clients enforce a hard ~180 s per-tool-call deadline. Instead of killing a slow
//! `cargo test` / `npm test` at 165 s and losing its work, `run_soft_bounded_command`
//! snapshots the partial output + `artifact://build/<id>`, returns immediately to the
//! caller, and lets the child finish in the background. On completion, the background task
//! atomically updates `artifact://build/<id>` with the full log and queues a one-shot
//! `BgBuildReport` that piggybacks onto the next tool response for the workspace.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

use crate::job::WindowsJobObject;
use crate::process_exec::BoundedOutput;
use crate::uri::path_key;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Default soft-timeout handoff ceiling (165 s — 15 s headroom before 180 s MCP transport deadline).
pub const DEFAULT_MCP_SOFT_TIMEOUT_SECS: u64 = 165;
/// Minimum effective soft-timeout floor (5 s) when subtracting pre-spawn elapsed time.
pub const MIN_EFFECTIVE_SOFT_TIMEOUT_SECS: u64 = 5;
/// Internal parameter carrying the hub/daemon request-start timestamp across IPC.
pub const REQUEST_STARTED_UNIX_MS_PARAM: &str = "_requestStartedUnixMs";
const MAX_STREAM_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

tokio::task_local! {
    static REQUEST_STARTED_UNIX_MS: Option<u64>;
}

#[cfg(any(test, debug_assertions))]
tokio::task_local! {
    static TEST_MIN_SOFT_TIMEOUT_MS: Option<u64>;
}

#[cfg(any(test, debug_assertions))]
const TEST_MIN_SOFT_TIMEOUT_MS_PARAM: &str = "_testMinSoftTimeoutMs";

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub fn extract_test_min_soft_timeout_ms(params: &Value) -> Option<u64> {
    let raw = params
        .get(TEST_MIN_SOFT_TIMEOUT_MS_PARAM)
        .or_else(|| {
            params
                .get("arguments")
                .and_then(|a| a.get(TEST_MIN_SOFT_TIMEOUT_MS_PARAM))
        });
    match raw {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub async fn scope_test_min_soft_timeout_ms<F: Future>(
    min_ms: Option<u64>,
    fut: F,
) -> F::Output {
    TEST_MIN_SOFT_TIMEOUT_MS.scope(min_ms, fut).await
}

#[cfg(any(test, debug_assertions))]
fn resolve_test_min_soft_timeout(base_soft: Duration) -> Option<Duration> {
    let ms = TEST_MIN_SOFT_TIMEOUT_MS
        .try_with(|v| *v)
        .ok()
        .flatten()
        .or_else(|| {
            std::env::var("SEMANTIC_TEST_MIN_SOFT_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        })?;
    let clamped = ms.clamp(50, 60_000);
    Some(Duration::from_millis(clamped).min(base_soft))
}

/// Returns the current wall-clock timestamp in Unix epoch milliseconds.
pub fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Extracts `_requestStartedUnixMs` from top-level `params` or `params.arguments`, if present.
pub fn extract_request_started_unix_ms(params: &Value) -> Option<u64> {
    let raw = params
        .get(REQUEST_STARTED_UNIX_MS_PARAM)
        .or_else(|| params.get("arguments").and_then(|a| a.get(REQUEST_STARTED_UNIX_MS_PARAM)));
    match raw {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// Removes internal deadline-tracking keys from `params` so they are never echoed.
pub fn strip_internal_request_meta(params: &mut Value) {
    if let Some(map) = params.as_object_mut() {
        map.remove(REQUEST_STARTED_UNIX_MS_PARAM);
        #[cfg(any(test, debug_assertions))]
        map.remove(TEST_MIN_SOFT_TIMEOUT_MS_PARAM);
        if let Some(Value::Object(args)) = map.get_mut("arguments") {
            args.remove(REQUEST_STARTED_UNIX_MS_PARAM);
            #[cfg(any(test, debug_assertions))]
            args.remove(TEST_MIN_SOFT_TIMEOUT_MS_PARAM);
        }
    }
}

/// Runs `fut` with a task-local request-start timestamp so downstream soft-bounded commands
/// subtract pre-spawn elapsed time uniformly (including `verify(level="cargo")`).
pub async fn scope_request_started_unix_ms<F: Future>(
    started_unix_ms: Option<u64>,
    fut: F,
) -> F::Output {
    REQUEST_STARTED_UNIX_MS.scope(started_unix_ms, fut).await
}

/// Returns the active task-local request-start timestamp, if inside `scope_request_started_unix_ms`.
pub fn current_scoped_request_started_unix_ms() -> Option<u64> {
    REQUEST_STARTED_UNIX_MS.try_with(|v| *v).ok().flatten()
}

/// Computes `max(5 s, base_soft - elapsed_before_spawn)` (preserving sub-5 s test overrides).
pub fn resolve_remaining_soft_timeout(
    base_soft: Duration,
    request_started_unix_ms: Option<u64>,
) -> Duration {
    let Some(started_ms) = request_started_unix_ms else {
        return base_soft;
    };
    let elapsed = Duration::from_millis(current_unix_ms().saturating_sub(started_ms));
    #[cfg(any(test, debug_assertions))]
    if let Some(test_floor) = resolve_test_min_soft_timeout(base_soft) {
        return base_soft.saturating_sub(elapsed).max(test_floor);
    }
    let min_floor = if base_soft >= Duration::from_secs(MIN_EFFECTIVE_SOFT_TIMEOUT_SECS) {
        Duration::from_secs(MIN_EFFECTIVE_SOFT_TIMEOUT_SECS)
    } else {
        Duration::from_millis(250).min(base_soft)
    };
    base_soft.saturating_sub(elapsed).max(min_floor)
}

/// Resolves the soft handoff deadline (`SEMANTIC_MCP_SOFT_TIMEOUT_SEC`, clamped 1..=600, default 165 s).
pub fn resolve_soft_build_timeout() -> Duration {
    let secs = std::env::var("SEMANTIC_MCP_SOFT_TIMEOUT_SEC")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| s.clamp(1, 600))
        .unwrap_or(DEFAULT_MCP_SOFT_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Final completion summary of a build/test command that continued in the background past the soft limit.
#[derive(Debug, Clone)]
pub struct BgBuildReport {
    pub label: String,
    pub artifact: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub duration_seconds: f64,
    pub summary: String,
}

impl BgBuildReport {
    pub fn to_json(&self) -> Value {
        json!({
            "label": self.label,
            "artifact": self.artifact,
            "exitCode": self.exit_code,
            "timedOut": self.timed_out,
            "durationSeconds": self.duration_seconds,
            "summary": self.summary,
        })
    }
}

#[derive(Default)]
struct BgBuildStore {
    completed_by_ws: HashMap<String, Vec<BgBuildReport>>,
    in_flight_by_ws: HashMap<String, Arc<AtomicUsize>>,
}

fn store() -> &'static Mutex<BgBuildStore> {
    static STORE: OnceLock<Mutex<BgBuildStore>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(BgBuildStore::default()))
}

/// RAII lease tracking an active background build so tests/callers can observe completion deterministically.
pub struct BgBuildInFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for BgBuildInFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Marks one background build as in-flight for `workspace_root` until the returned guard is dropped.
pub fn begin_bg_build(workspace_root: &Path) -> BgBuildInFlightGuard {
    let key = path_key(workspace_root);
    let mut g = store().lock().unwrap_or_else(|e| e.into_inner());
    let counter = g
        .in_flight_by_ws
        .entry(key)
        .or_insert_with(|| Arc::new(AtomicUsize::new(0)))
        .clone();
    counter.fetch_add(1, Ordering::AcqRel);
    BgBuildInFlightGuard { counter }
}

/// Records a finished background build report so the next tool call on `workspace_root` surfaces it.
pub fn record_completed_bg_build(workspace_root: &Path, report: BgBuildReport) {
    let key = path_key(workspace_root);
    let mut g = store().lock().unwrap_or_else(|e| e.into_inner());
    let list = g.completed_by_ws.entry(key).or_default();
    list.push(report);
    if list.len() > 8 {
        let drop_n = list.len() - 8;
        list.drain(0..drop_n);
    }
}

/// Drains all finished background build reports for `workspace_root` (one-shot delivery).
pub fn take_completed_bg_builds(workspace_root: &Path) -> Vec<BgBuildReport> {
    let key = path_key(workspace_root);
    let mut g = store().lock().unwrap_or_else(|e| e.into_inner());
    g.completed_by_ws.remove(&key).unwrap_or_default()
}

/// Drains all finished background build reports across every workspace (for global `workspace(status)`).
pub fn take_any_completed_bg_builds() -> Vec<BgBuildReport> {
    let mut g = store().lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    for (_, mut list) in g.completed_by_ws.drain() {
        out.append(&mut list);
    }
    out
}

/// Returns the total number of currently in-flight background builds across all workspaces.
pub fn active_bg_build_count() -> usize {
    let g = store().lock().unwrap_or_else(|e| e.into_inner());
    g.in_flight_by_ws
        .values()
        .map(|c| c.load(Ordering::Acquire))
        .sum()
}

/// Waits up to `timeout` until no background builds are in-flight for `workspace_root`.
pub async fn wait_bg_builds(workspace_root: &Path, timeout: Duration) -> bool {
    let key = path_key(workspace_root);
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let active = {
            let g = store().lock().unwrap_or_else(|e| e.into_inner());
            g.in_flight_by_ws
                .get(&key)
                .map(|c| c.load(Ordering::Acquire))
                .unwrap_or(0)
        };
        if active == 0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Live handle to a process that surpassed the soft timeout and is finishing in the background.
pub struct BackgroundProcess {
    child: Child,
    job: Option<WindowsJobObject>,
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    stdout_buf: Arc<Mutex<Vec<u8>>>,
    stderr_buf: Arc<Mutex<Vec<u8>>>,
    stdout_capped: Arc<AtomicBool>,
    stderr_capped: Arc<AtomicBool>,
    started: Instant,
    hard_deadline: tokio::time::Instant,
    pipe_grace: Duration,
}

impl Drop for BackgroundProcess {
    fn drop(&mut self) {
        if let Some(t) = self.stdout_task.take() {
            t.abort();
        }
        if let Some(t) = self.stderr_task.take() {
            t.abort();
        }
        let _ = self.child.start_kill();
        drop(self.job.take());
    }
}

impl BackgroundProcess {
    /// Awaits process completion up to the remaining hard timeout, killing the process tree
    /// only if the hard timeout expires.
    pub async fn wait_to_completion(mut self) -> BoundedOutput {
        let remaining = self
            .hard_deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let mut timed_out = false;
        let exit_code = match tokio::time::timeout(remaining, self.child.wait()).await {
            Ok(Ok(status)) => status.code().unwrap_or(-1),
            Ok(Err(_)) => -1,
            Err(_) => {
                timed_out = true;
                let _ = self.child.start_kill();
                drop(self.job.take());
                let _ = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await;
                let mut force_closed = false;
                wait_or_abort_readers(
                    self.stdout_task.take(),
                    self.stderr_task.take(),
                    Duration::from_millis(150),
                    &mut force_closed,
                )
                .await;
                let dur = (self.started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                return BoundedOutput {
                    exit_code: -1,
                    stdout: snapshot_lossy(&self.stdout_buf),
                    stderr: snapshot_lossy(&self.stderr_buf),
                    duration_seconds: dur,
                    timed_out,
                    pipe_force_closed: force_closed,
                    stream_capped: self.stdout_capped.load(Ordering::Relaxed)
                        || self.stderr_capped.load(Ordering::Relaxed),
                };
            }
        };

        let mut pipe_force_closed = false;
        wait_or_abort_readers(
            self.stdout_task.take(),
            self.stderr_task.take(),
            self.pipe_grace,
            &mut pipe_force_closed,
        )
        .await;
        drop(self.job.take());

        let dur = (self.started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        BoundedOutput {
            exit_code,
            stdout: snapshot_lossy(&self.stdout_buf),
            stderr: snapshot_lossy(&self.stderr_buf),
            duration_seconds: dur,
            timed_out,
            pipe_force_closed,
            stream_capped: self.stdout_capped.load(Ordering::Relaxed)
                || self.stderr_capped.load(Ordering::Relaxed),
        }
    }
}

/// Outcome of executing a command with both a soft handoff deadline and a hard kill timeout.
pub enum SoftBoundedOutcome {
    /// Command completed (or hit its hard kill timeout when `hard_timeout <= soft_timeout`).
    Finished(BoundedOutput),
    /// Command exceeded `soft_timeout` while `hard_timeout > soft_timeout`: NOT killed;
    /// `partial` holds all output captured so far and `bg` continues running in the background.
    ContinuedInBackground {
        partial: BoundedOutput,
        bg: Box<BackgroundProcess>,
    },
}

/// Runs `cmd` with Job Object tree containment and non-killing soft-timeout handoff.
///
/// - If the process finishes before `min(soft_timeout, hard_timeout)` -> `Finished`.
/// - If `hard_timeout <= soft_timeout` and it times out -> kills process tree -> `Finished(timed_out=true)`.
/// - If `soft_timeout < hard_timeout` and `soft_timeout` elapses -> keeps process alive and
///   returns `ContinuedInBackground` with a clean partial output snapshot.
pub async fn run_soft_bounded_command(
    cmd: Command,
    soft_timeout: Duration,
    hard_timeout: Duration,
    pipe_grace: Duration,
) -> std::io::Result<SoftBoundedOutcome> {
    run_soft_bounded_command_from(cmd, None, soft_timeout, hard_timeout, pipe_grace).await
}

/// Runs `cmd` with Job Object containment and soft handoff measured from `request_started_unix_ms`
/// (or the active `scope_request_started_unix_ms`), clamping effective soft timeout to at least 5 s
/// for standard `>= 5 s` soft budgets.
pub async fn run_soft_bounded_command_from(
    mut cmd: Command,
    request_started_unix_ms: Option<u64>,
    soft_budget: Duration,
    hard_timeout: Duration,
    pipe_grace: Duration,
) -> std::io::Result<SoftBoundedOutcome> {
    let effective_started_ms =
        request_started_unix_ms.or_else(current_scoped_request_started_unix_ms);
    let soft_timeout = resolve_remaining_soft_timeout(soft_budget, effective_started_ms);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let started = Instant::now();
    let hard_deadline = tokio::time::Instant::now() + hard_timeout;
    let mut child = cmd.spawn()?;

    let job = WindowsJobObject::new();
    match job.as_ref() {
        Some(j) => {
            if !j.attach_child(&child) {
                eprintln!(
                    "[rust-backend] warning: failed to attach soft-bounded command (pid={:?}) to Windows Job Object",
                    child.id()
                );
            }
        }
        None if cfg!(windows) => {
            eprintln!(
                "[rust-backend] warning: Windows Job Object unavailable for soft-bounded command (pid={:?})",
                child.id()
            );
        }
        None => {}
    }

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdout_capped = Arc::new(AtomicBool::new(false));
    let stderr_capped = Arc::new(AtomicBool::new(false));

    let stdout_task = child.stdout.take().map(|mut reader| {
        let buf = Arc::clone(&stdout_buf);
        let capped = Arc::clone(&stdout_capped);
        tokio::spawn(async move {
            drain_stream(&mut reader, &buf, &capped).await;
        })
    });
    let stderr_task = child.stderr.take().map(|mut reader| {
        let buf = Arc::clone(&stderr_buf);
        let capped = Arc::clone(&stderr_capped);
        tokio::spawn(async move {
            drain_stream(&mut reader, &buf, &capped).await;
        })
    });

    let wait_limit = soft_timeout.min(hard_timeout);
    let can_handoff = soft_timeout < hard_timeout;

    match tokio::time::timeout(wait_limit, child.wait()).await {
        Ok(Ok(status)) => {
            let mut pipe_force_closed = false;
            wait_or_abort_readers(stdout_task, stderr_task, pipe_grace, &mut pipe_force_closed)
                .await;
            drop(job);
            let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            Ok(SoftBoundedOutcome::Finished(BoundedOutput {
                exit_code: status.code().unwrap_or(-1),
                stdout: snapshot_lossy(&stdout_buf),
                stderr: snapshot_lossy(&stderr_buf),
                duration_seconds: dur,
                timed_out: false,
                pipe_force_closed,
                stream_capped: stdout_capped.load(Ordering::Relaxed)
                    || stderr_capped.load(Ordering::Relaxed),
            }))
        }
        Ok(Err(e)) => {
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            drop(job);
            Err(e)
        }
        Err(_) if can_handoff => {
            let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            let partial = BoundedOutput {
                exit_code: -1,
                stdout: snapshot_lossy(&stdout_buf),
                stderr: snapshot_lossy(&stderr_buf),
                duration_seconds: dur,
                timed_out: false,
                pipe_force_closed: false,
                stream_capped: stdout_capped.load(Ordering::Relaxed)
                    || stderr_capped.load(Ordering::Relaxed),
            };
            let bg = BackgroundProcess {
                child,
                job,
                stdout_task,
                stderr_task,
                stdout_buf,
                stderr_buf,
                stdout_capped,
                stderr_capped,
                started,
                hard_deadline,
                pipe_grace,
            };
            Ok(SoftBoundedOutcome::ContinuedInBackground {
                partial,
                bg: Box::new(bg),
            })
        }
        Err(_) => {
            let _ = child.start_kill();
            drop(job);
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            let mut force_closed = false;
            wait_or_abort_readers(
                stdout_task,
                stderr_task,
                Duration::from_millis(150),
                &mut force_closed,
            )
            .await;
            let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            Ok(SoftBoundedOutcome::Finished(BoundedOutput {
                exit_code: -1,
                stdout: snapshot_lossy(&stdout_buf),
                stderr: snapshot_lossy(&stderr_buf),
                duration_seconds: dur,
                timed_out: true,
                pipe_force_closed: force_closed,
                stream_capped: stdout_capped.load(Ordering::Relaxed)
                    || stderr_capped.load(Ordering::Relaxed),
            }))
        }
    }
}

async fn drain_stream<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    buf: &Arc<Mutex<Vec<u8>>>,
    capped: &Arc<AtomicBool>,
) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut guard = buf.lock().unwrap_or_else(|e| e.into_inner());
                if guard.len() < MAX_STREAM_CAPTURE_BYTES {
                    let remaining = MAX_STREAM_CAPTURE_BYTES - guard.len();
                    let take = n.min(remaining);
                    guard.extend_from_slice(&chunk[..take]);
                    if take < n {
                        capped.store(true, Ordering::Relaxed);
                    }
                } else {
                    capped.store(true, Ordering::Relaxed);
                }
            }
        }
    }
}

async fn wait_or_abort_readers(
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    grace: Duration,
    pipe_force_closed: &mut bool,
) {
    let deadline = tokio::time::Instant::now() + grace;
    if let Some(mut handle) = stdout_task {
        if tokio::time::timeout_at(deadline, &mut handle).await.is_err() {
            handle.abort();
            *pipe_force_closed = true;
        }
    }
    if let Some(mut handle) = stderr_task {
        if tokio::time::timeout_at(deadline, &mut handle).await.is_err() {
            handle.abort();
            *pipe_force_closed = true;
        }
    }
}

fn snapshot_lossy(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let guard = buf.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&guard).into_owned()
}

/// Formats a compact partial+still-running log snapshot stored at `artifact://build/<id>`.
pub fn format_partial_running_log(body: &str, label: &str, elapsed_secs: f64, hard_secs: u64) -> String {
    let mut out = String::from(body);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "--- STILL RUNNING IN BACKGROUND: {label} (elapsed {elapsed_secs:.1}s, hard timeout {hard_secs}s) ---\n"
    ));
    out
}

/// Formats a completed background log written atomically back into `artifact://build/<id>`.
pub fn format_completed_bg_log(body: &str, summary: &str) -> String {
    let mut out = String::from(body);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!("=== FINAL RESULT: {summary} ===\n"));
    out
}

/// Helper to spawn a background build continuation that updates `artifact_id` and records a
/// one-shot `BgBuildReport` for piggyback delivery on the next tool call.
pub fn spawn_bg_build_continuation<F>(
    workspace_root: PathBuf,
    artifact_id: String,
    artifact_handle: String,
    label: String,
    bg: BackgroundProcess,
    render_final: F,
) -> JoinHandle<()>
where
    F: FnOnce(&BoundedOutput) -> (String, String) + Send + 'static,
{
    spawn_bg_build_continuation_inner(
        workspace_root,
        artifact_id,
        artifact_handle,
        label,
        bg,
        None::<fn() -> String>,
        render_final,
    )
}

/// Spawns a background build continuation and writes the initial partial snapshot to `artifact_id`
/// via `spawn_blocking` so large partial logs do not delay returning the soft-handoff response.
pub fn spawn_bg_build_continuation_with_initial<I, F>(
    workspace_root: PathBuf,
    artifact_id: String,
    artifact_handle: String,
    label: String,
    bg: BackgroundProcess,
    render_initial: I,
    render_final: F,
) -> JoinHandle<()>
where
    I: FnOnce() -> String + Send + 'static,
    F: FnOnce(&BoundedOutput) -> (String, String) + Send + 'static,
{
    spawn_bg_build_continuation_inner(
        workspace_root,
        artifact_id,
        artifact_handle,
        label,
        bg,
        Some(render_initial),
        render_final,
    )
}

fn spawn_bg_build_continuation_inner<I, F>(
    workspace_root: PathBuf,
    artifact_id: String,
    artifact_handle: String,
    label: String,
    bg: BackgroundProcess,
    render_initial: Option<I>,
    render_final: F,
) -> JoinHandle<()>
where
    I: FnOnce() -> String + Send + 'static,
    F: FnOnce(&BoundedOutput) -> (String, String) + Send + 'static,
{
    let guard = begin_bg_build(&workspace_root);
    tokio::spawn(async move {
        let _keep_guard = guard;
        let initial_write = render_initial.map(|render_init| {
            let init_id = artifact_id.clone();
            tokio::task::spawn_blocking(move || {
                let partial_log = render_init();
                let _ = crate::build_log::update_build_log(&init_id, &partial_log);
            })
        });

        let final_out = bg.wait_to_completion().await;
        // Wait for initial partial write before updating with final output so it can never overwrite it.
        if let Some(handle) = initial_write {
            let _ = handle.await;
        }

        let final_outcome = tokio::task::spawn_blocking(move || {
            let (final_summary, raw_log) = render_final(&final_out);
            let full_log = format_completed_bg_log(&raw_log, &final_summary);
            let _ = crate::build_log::update_build_log(&artifact_id, &full_log);
            (
                final_summary,
                final_out.exit_code,
                final_out.timed_out,
                final_out.duration_seconds,
            )
        })
        .await;

        if let Ok((final_summary, exit_code, timed_out, duration_seconds)) = final_outcome {
            record_completed_bg_build(
                &workspace_root,
                BgBuildReport {
                    label,
                    artifact: artifact_handle,
                    exit_code,
                    timed_out,
                    duration_seconds,
                    summary: final_summary,
                },
            );
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_log::{read_build_log, store_build_log};

    #[tokio::test]
    async fn soft_timeout_returns_partial_without_killing_then_writes_full_result_to_artifact_and_piggybacks() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().to_path_buf();

        let cmd = if cfg!(windows) {
            let mut c = Command::new("cmd.exe");
            // Emit PARTIAL immediately, sleep ~1.2s, then emit FINAL_DONE and exit 0.
            c.args([
                "/C",
                "echo PARTIAL_LINE_BEFORE_SOFT & ping -n 2 127.0.0.1 >nul & echo FINAL_LINE_AFTER_SOFT",
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                "echo PARTIAL_LINE_BEFORE_SOFT; sleep 1.2; echo FINAL_LINE_AFTER_SOFT",
            ]);
            c
        };

        let outcome = run_soft_bounded_command(
            cmd,
            Duration::from_millis(350),
            Duration::from_secs(15),
            Duration::from_millis(200),
        )
        .await
        .expect("spawn failed");

        let (partial, bg) = match outcome {
            SoftBoundedOutcome::ContinuedInBackground { partial, bg } => (partial, bg),
            SoftBoundedOutcome::Finished(out) => {
                panic!("expected ContinuedInBackground, got Finished: {out:?}")
            }
        };

        assert!(
            partial.stdout.contains("PARTIAL_LINE_BEFORE_SOFT"),
            "partial output before soft limit must be captured: {:?}",
            partial.stdout
        );
        assert!(
            !partial.stdout.contains("FINAL_LINE_AFTER_SOFT"),
            "final line should not have been printed yet at 350ms"
        );

        let partial_log = format_partial_running_log(&partial.stdout, "demo build", partial.duration_seconds, 15);
        let stored = store_build_log(&partial_log).expect("store partial log");

        // Partial artifact read shows STILL RUNNING + partial line immediately.
        let before_read = read_build_log(&format!("{}:1-50", stored.handle), None, None, None, 2, None);
        let before_txt = before_read.data.as_ref().unwrap()["content"].as_str().unwrap();
        assert!(before_txt.contains("PARTIAL_LINE_BEFORE_SOFT"));
        assert!(before_txt.contains("STILL RUNNING IN BACKGROUND"));

        spawn_bg_build_continuation(
            ws.clone(),
            stored.id.clone(),
            stored.handle.clone(),
            "demo build".to_string(),
            *bg,
            |final_out| {
                let summary = format!(
                    "demo build exited {} in {:.1}s",
                    final_out.exit_code, final_out.duration_seconds
                );
                let raw = format!("{}\n{}", final_out.stdout, final_out.stderr);
                (summary, raw)
            },
        );

        assert!(
            wait_bg_builds(&ws, Duration::from_secs(10)).await,
            "background build did not finish within 10s"
        );

        // 1. Artifact now contains the FULL final output + FINAL RESULT marker.
        let after_read = read_build_log(&format!("{}:1-50", stored.handle), None, None, None, 2, None);
        let after_txt = after_read.data.as_ref().unwrap()["content"].as_str().unwrap();
        assert!(
            after_txt.contains("FINAL_LINE_AFTER_SOFT"),
            "final output missing from updated artifact:\n{after_txt}"
        );
        assert!(
            after_txt.contains("FINAL RESULT: demo build exited 0"),
            "final summary missing from updated artifact:\n{after_txt}"
        );

        // 2. One-shot piggyback queue delivers completion report once, then drains.
        let reports = take_completed_bg_builds(&ws);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].exit_code, 0);
        assert!(!reports[0].timed_out);
        assert_eq!(reports[0].artifact, stored.handle);
        assert!(take_completed_bg_builds(&ws).is_empty());

        let _ = std::fs::remove_file(&stored.path);
    }
}
