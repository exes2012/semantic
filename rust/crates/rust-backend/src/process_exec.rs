//! Bounded child-process runner for build/test/lint commands.
//!
//! Guarantees three Windows & cross-platform safety invariants:
//! 1. **Job Object containment (Windows):** every spawned command is bound to a fresh
//!    `WindowsJobObject` (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), so timeouts or drops
//!    terminate the entire process tree (e.g. `cargo` -> test binary -> spawned helper).
//! 2. **Hung-pipe protection:** once the main child process exits, stdout/stderr readers
//!    receive a short grace window (`pipe_grace`, default 200 ms) to observe EOF; if a
//!    leaked descendant keeps the pipe open, readers are aborted and captured output is
//!    returned immediately instead of stalling indefinitely.
//! 3. **Hard timeout:** commands exceeding `timeout` (default 300 s) are killed cleanly
//!    while preserving all output collected prior to the timeout.

use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::job::WindowsJobObject;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Default build/test command timeout (5 minutes).
pub const DEFAULT_BUILD_TIMEOUT_SECS: u64 = 300;
/// Minimum allowed timeout via parameter/env (5 seconds).
pub const MIN_BUILD_TIMEOUT_SECS: u64 = 5;
/// Maximum allowed timeout via parameter/env (30 minutes).
pub const MAX_BUILD_TIMEOUT_SECS: u64 = 1800;
/// Default grace window after main process exit before force-closing inherited pipes.
pub const DEFAULT_PIPE_GRACE_MS: u64 = 200;
/// Per-stream memory ceiling (16 MiB) to guard against runaway output floods.
const MAX_STREAM_CAPTURE_BYTES: usize = 16 * 1024 * 1024;

/// Output captured from a bounded external command execution.
#[derive(Debug, Clone)]
pub struct BoundedOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_seconds: f64,
    pub timed_out: bool,
    pub pipe_force_closed: bool,
    pub stream_capped: bool,
}

/// Resolves the effective timeout duration from an optional per-call `timeoutSec`,
/// falling back to `SEMANTIC_BUILD_TIMEOUT_SEC` and finally `DEFAULT_BUILD_TIMEOUT_SECS`.
pub fn resolve_build_timeout(explicit_secs: Option<u64>) -> Duration {
    let raw = explicit_secs.unwrap_or_else(|| {
        std::env::var("SEMANTIC_BUILD_TIMEOUT_SEC")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_BUILD_TIMEOUT_SECS)
    });
    Duration::from_secs(raw.clamp(MIN_BUILD_TIMEOUT_SECS, MAX_BUILD_TIMEOUT_SECS))
}

/// Resolves the hung-pipe grace window from `SEMANTIC_PIPE_GRACE_MS` (default 200 ms).
pub fn resolve_pipe_grace() -> Duration {
    let ms = std::env::var("SEMANTIC_PIPE_GRACE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PIPE_GRACE_MS)
        .clamp(25, 5_000);
    Duration::from_millis(ms)
}

/// Runs `cmd` with detached stdin (`Stdio::null()`), Job Object tree containment, hard timeout,
/// and post-exit hung-pipe cutoff.
///
/// Detaching stdin is critical when called inside a stdio MCP server on Windows: child processes
/// (especially MSYS2/git and Node) otherwise inherit the parent's synchronous `STDIN` pipe while
/// `tokio::io::stdin()` holds an active `ReadFile`, deadlocking kernel handle queries until timeout.
pub async fn run_bounded_command(
    mut cmd: Command,
    timeout: Duration,
    pipe_grace: Duration,
) -> std::io::Result<BoundedOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let started = Instant::now();
    let mut child = cmd.spawn()?;

    // Bind to a dedicated Windows Job Object so killing or dropping terminates descendants too.
    let job = WindowsJobObject::new();
    match job.as_ref() {
        Some(j) => {
            if !j.attach_child(&child) {
                eprintln!(
                    "[rust-backend] warning: failed to attach bounded command (pid={:?}) to Windows Job Object",
                    child.id()
                );
            }
        }
        None if cfg!(windows) => {
            eprintln!(
                "[rust-backend] warning: Windows Job Object unavailable for bounded command (pid={:?})",
                child.id()
            );
        }
        None => {}
    }

    let stdout_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdout_capped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stderr_capped = Arc::new(std::sync::atomic::AtomicBool::new(false));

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

    let mut timed_out = false;
    let exit_code = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => status.code().unwrap_or(-1),
        Ok(Err(e)) => {
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            drop(job);
            return Err(e);
        }
        Err(_) => {
            timed_out = true;
            let _ = child.start_kill();
            // Drop the Job Object immediately to tear down any grandchildren on Windows.
            drop(job);
            let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
            let mut force_closed = false;
            wait_or_abort_readers(stdout_task, stderr_task, Duration::from_millis(150), &mut force_closed).await;
            let duration_seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            return Ok(BoundedOutput {
                exit_code: -1,
                stdout: take_lossy(&stdout_buf),
                stderr: take_lossy(&stderr_buf),
                duration_seconds,
                timed_out,
                pipe_force_closed: force_closed,
                stream_capped: stdout_capped.load(std::sync::atomic::Ordering::Relaxed)
                    || stderr_capped.load(std::sync::atomic::Ordering::Relaxed),
            });
        }
    };

    // Main process exited: give readers a short grace window for normal pipe EOF.
    // If a leaked descendant still holds stdout/stderr open, abort readers and drop the Job Object.
    let mut pipe_force_closed = false;
    wait_or_abort_readers(stdout_task, stderr_task, pipe_grace, &mut pipe_force_closed).await;
    drop(job);

    let duration_seconds = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
    Ok(BoundedOutput {
        exit_code,
        stdout: take_lossy(&stdout_buf),
        stderr: take_lossy(&stderr_buf),
        duration_seconds,
        timed_out,
        pipe_force_closed,
        stream_capped: stdout_capped.load(std::sync::atomic::Ordering::Relaxed)
            || stderr_capped.load(std::sync::atomic::Ordering::Relaxed),
    })
}

async fn drain_stream<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
    buf: &Arc<Mutex<Vec<u8>>>,
    capped: &Arc<std::sync::atomic::AtomicBool>,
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
                        capped.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                } else {
                    capped.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
    }
}

async fn wait_or_abort_readers(
    stdout_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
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

fn take_lossy(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let guard = buf.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&guard).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_kills_process_tree_and_preserves_partial_output() {
        let cmd = if cfg!(windows) {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", "echo PARTIAL_BEFORE_TIMEOUT & ping -n 15 127.0.0.1 >nul"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "echo PARTIAL_BEFORE_TIMEOUT; sleep 15"]);
            c
        };

        let started = Instant::now();
        let out = run_bounded_command(cmd, Duration::from_millis(500), Duration::from_millis(150))
            .await
            .expect("spawn failed");
        let elapsed = started.elapsed();

        assert!(out.timed_out, "expected timed_out=true, got: {out:?}");
        assert_eq!(out.exit_code, -1);
        assert!(
            out.stdout.contains("PARTIAL_BEFORE_TIMEOUT"),
            "partial stdout before kill must be preserved, got: {:?}",
            out.stdout
        );
        // DERIVATION: 500ms timeout + <=500ms kill wait + 150ms reader grace << 15s child sleep.
        assert!(
            elapsed < Duration::from_secs(4),
            "command did not terminate promptly after timeout: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn hung_pipe_descendant_is_force_closed_within_grace_window() {
        let cmd = if cfg!(windows) {
            let mut c = Command::new("cmd.exe");
            // `start /B` launches a background child that inherits the stdout pipe handle while
            // the parent `cmd.exe` exits immediately — the exact Windows EOF-hang scenario.
            c.args([
                "/C",
                "echo BEFORE_HUNG_PIPE & start /B ping -n 15 127.0.0.1",
            ]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "echo BEFORE_HUNG_PIPE; (sleep 15) &"]);
            c
        };

        let started = Instant::now();
        let out = run_bounded_command(cmd, Duration::from_secs(10), Duration::from_millis(200))
            .await
            .expect("spawn failed");
        let elapsed = started.elapsed();

        assert!(!out.timed_out, "parent exited quickly; must not time out");
        assert_eq!(out.exit_code, 0);
        assert!(
            out.pipe_force_closed,
            "expected hung descendant pipe to trigger pipe_force_closed=true"
        );
        assert!(
            out.stdout.contains("BEFORE_HUNG_PIPE"),
            "stdout emitted prior to fork must be captured, got: {:?}",
            out.stdout
        );
        // DERIVATION: parent exits in <200ms + 200ms pipe grace << 14s descendant ping.
        assert!(
            elapsed < Duration::from_secs(4),
            "hung pipe stalled for {elapsed:?} instead of closing after 200ms grace"
        );
    }
}
