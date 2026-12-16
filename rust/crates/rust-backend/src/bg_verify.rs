//! Non-blocking background `cargo check -p <pkg>` runner for fast post-edit verification.
//!
//! After a Rust `refactor(edit)` returns immediately with fast LSP diagnostics
//! (`VERIFY: lsp-only, compile not checked`), this manager runs `cargo check -p <touched_crate>`
//! asynchronously on the warm target directory and attaches the result to the very next
//! tool response on the same workspace — giving agents zero edit latency AND honest compiler
//! feedback without false zeroes.
//!
//! Concurrency & lock invariants:
//! - Our own `rust-analyzer` runs with `checkOnSave: false` and `cargo.targetDir: true`
//!   (`protocol::build_settings_object`), so it NEVER contends on the workspace `target/.cargo-lock`.
//! - If an **external** `cargo` process holds the build lock (`Blocking waiting for file lock`
//!   on stderr for longer than `lock_wait_ms`, default 1.5 s), we kill our background process
//!   tree immediately and report `status: "lock_busy"` instead of hanging until the 45 s timeout.
//! - Monotonic `AtomicU64` generation counter: a newer edit or explicit `build`/`verify(cargo)`
//!   immediately cancels the running background task (dropping `WindowsJobObject` tears down
//!   the entire `cargo -> rustc` process tree) and discards any superseded results.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::cargo::{build_cargo_args, cargo_binary, parse_cargo_json_diagnostics, CargoRunOptions};
use crate::diag_enrich::enrich_rust_diagnostics;
use crate::job::WindowsJobObject;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Default debounce window before launching background `cargo check`.
pub const DEFAULT_BG_VERIFY_DEBOUNCE_MS: u64 = 150;
/// Hard timeout for background `cargo check` so a cold workspace never lingers indefinitely.
pub const DEFAULT_BG_VERIFY_TIMEOUT_SECS: u64 = 45;
/// Grace window after Cargo prints `Blocking waiting for file lock` before reporting `lock_busy`.
pub const DEFAULT_BG_VERIFY_LOCK_WAIT_MS: u64 = 1_500;
/// Max diagnostics kept in a piggybacked background check summary.
const MAX_BG_DIAGNOSTICS: usize = 12;

/// Completed background `cargo check` report ready to attach to the next tool response.
#[derive(Debug, Clone)]
pub struct BgVerifyReport {
    pub generation: u64,
    pub edit_label: String,
    pub packages: Vec<String>,
    pub status: String, // "ok" | "failed" | "lock_busy" | "timed_out"
    pub duration_seconds: f64,
    pub error_count: usize,
    pub warning_count: usize,
    pub diagnostics: Vec<Value>,
    pub hints: Vec<String>,
    pub lock_message: Option<String>,
}

impl BgVerifyReport {
    pub fn to_json(&self) -> Value {
        let mut obj = json!({
            "generation": self.generation,
            "editLabel": self.edit_label,
            "packages": self.packages,
            "status": self.status,
            "durationSeconds": self.duration_seconds,
            "errorCount": self.error_count,
            "warningCount": self.warning_count,
        });
        if !self.diagnostics.is_empty() {
            obj["diagnostics"] = json!(self.diagnostics);
        }
        if !self.hints.is_empty() {
            obj["hints"] = json!(self.hints);
        }
        if let Some(ref msg) = self.lock_message {
            obj["lockMessage"] = json!(msg);
        }
        obj
    }
}

struct BgVerifyState {
    active_task: Option<JoinHandle<()>>,
    active_packages: Vec<String>,
    completed: Option<BgVerifyReport>,
}

/// Per-workspace background `cargo check` coordinator.
pub struct BgVerifyManager {
    generation: Arc<AtomicU64>,
    state: Arc<Mutex<BgVerifyState>>,
}

impl Default for BgVerifyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BgVerifyManager {
    pub fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            state: Arc::new(Mutex::new(BgVerifyState {
                active_task: None,
                active_packages: Vec::new(),
                completed: None,
            })),
        }
    }

    /// Returns `false` when background cargo verification is disabled via `SEMANTIC_BG_VERIFY=0`.
    pub fn is_enabled() -> bool {
        !std::env::var("SEMANTIC_BG_VERIFY")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
    }

    /// Cancels any running background `cargo check` (aborting its task drops the Windows Job Object
    /// and kills the child process tree immediately) and clears any undelivered stale report.
    pub fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = guard.active_task.take() {
            handle.abort();
        }
        guard.active_packages.clear();
        guard.completed = None;
    }

    /// Schedules a debounced background `cargo check` for `packages` (or whole workspace if empty).
    /// Returns the assigned generation number, or `None` if disabled or no Tokio runtime is active.
    pub fn schedule(
        &self,
        workspace_root: PathBuf,
        packages: Vec<String>,
        edit_label: String,
        debounce_ms: u64,
    ) -> Option<u64> {
        self.schedule_with_opts(workspace_root, packages, edit_label, debounce_ms, None, None)
    }

    /// Schedules background `cargo check` with optional custom `target_dir` and `lock_wait_ms`.
    pub fn schedule_with_opts(
        &self,
        workspace_root: PathBuf,
        packages: Vec<String>,
        edit_label: String,
        debounce_ms: u64,
        target_dir: Option<String>,
        lock_wait_ms_override: Option<u64>,
    ) -> Option<u64> {
        if !Self::is_enabled() {
            return None;
        }
        let runtime = tokio::runtime::Handle::try_current().ok()?;

        let gen_id = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let clean_pkgs: Vec<String> = packages
            .into_iter()
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .collect();

        let generation = Arc::clone(&self.generation);
        let state = Arc::clone(&self.state);
        let pkgs_for_task = clean_pkgs.clone();

        let task = runtime.spawn(async move {
            if debounce_ms > 0 {
                tokio::time::sleep(Duration::from_millis(debounce_ms)).await;
            }
            if generation.load(Ordering::Acquire) != gen_id {
                return;
            }

            let timeout_secs = std::env::var("SEMANTIC_BG_VERIFY_TIMEOUT_SEC")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|s| s.clamp(5, 180))
                .unwrap_or(DEFAULT_BG_VERIFY_TIMEOUT_SECS);
            let lock_wait_ms = lock_wait_ms_override.unwrap_or_else(|| {
                std::env::var("SEMANTIC_BG_VERIFY_LOCK_WAIT_MS")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(|ms| ms.clamp(100, 15_000))
                    .unwrap_or(DEFAULT_BG_VERIFY_LOCK_WAIT_MS)
            });

            let report = run_bg_cargo_with_lock_watch(
                &workspace_root,
                &pkgs_for_task,
                target_dir.as_deref(),
                gen_id,
                edit_label,
                Duration::from_secs(timeout_secs),
                Duration::from_millis(lock_wait_ms),
            )
            .await;

            if generation.load(Ordering::Acquire) != gen_id {
                return;
            }

            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if generation.load(Ordering::Acquire) == gen_id {
                guard.active_task = None;
                guard.active_packages.clear();
                guard.completed = Some(report);
            }
        });

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(prev) = guard.active_task.replace(task) {
            prev.abort();
        }
        guard.active_packages = clean_pkgs;
        guard.completed = None;
        Some(gen_id)
    }

    /// Drains the completed background verification report once (returns `None` if still running,
    /// already delivered, or superseded by a newer generation).
    pub fn take_completed(&self) -> Option<BgVerifyReport> {
        let cur_gen = self.generation.load(Ordering::Acquire);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.completed.take() {
            Some(rep) if rep.generation == cur_gen => Some(rep),
            _ => None,
        }
    }

    /// Returns the package list if a background check is currently in flight.
    pub fn in_flight_packages(&self) -> Option<Vec<String>> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_task.as_ref().is_some_and(|h| !h.is_finished()) {
            Some(guard.active_packages.clone())
        } else {
            None
        }
    }

    /// Waits up to `timeout` for any in-flight background check to complete (test helper).
    pub async fn wait_until_ready(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let done = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.completed.is_some()
                    || guard.active_task.as_ref().is_none_or(|h| h.is_finished())
            };
            if done {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

impl Drop for BgVerifyManager {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Runs `cargo check --all-targets --message-format=json` with live stderr lock monitoring.
/// If another external process holds Cargo's file lock beyond `lock_wait`, kills the child
/// immediately and returns `status = "lock_busy"`.
async fn run_bg_cargo_with_lock_watch(
    workspace_root: &Path,
    packages: &[String],
    target_dir: Option<&str>,
    generation: u64,
    edit_label: String,
    timeout: Duration,
    lock_wait: Duration,
) -> BgVerifyReport {
    let args = build_cargo_args(&CargoRunOptions {
        action: "check",
        crate_info: None,
        packages,
        features: &[],
        all_features: false,
        no_default_features: false,
        target_dir,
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
        is_verify: true,
        all_targets: true,
        deny_warnings: false,
        strict_lints: false,
        lib_only: false,
        release: false,
        tests_only: false,
        workspace_all: false,
        jobs: None,
        timeout_secs: Some(timeout.as_secs().max(5)),
        soft_timeout_override: None,
    });

    let mut cmd = Command::new(cargo_binary());
    cmd.current_dir(workspace_root)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let started = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return BgVerifyReport {
                generation,
                edit_label,
                packages: packages.to_vec(),
                status: "failed".to_string(),
                duration_seconds: 0.0,
                error_count: 1,
                warning_count: 0,
                diagnostics: vec![json!({
                    "severity": "Error",
                    "file": "",
                    "line": 0,
                    "code": Value::Null,
                    "message": format!("Failed to spawn cargo check: {e}"),
                })],
                hints: Vec::new(),
                lock_message: None,
            };
        }
    };

    let job = WindowsJobObject::new();
    match job.as_ref() {
        Some(j) => {
            if !j.attach_child(&child) {
                eprintln!(
                    "[rust-backend] warning: failed to attach bg_verify cargo (pid={:?}) to Windows Job Object",
                    child.id()
                );
            }
        }
        None if cfg!(windows) => {
            eprintln!(
                "[rust-backend] warning: Windows Job Object unavailable for bg_verify cargo (pid={:?})",
                child.id()
            );
        }
        None => {}
    }

    let stdout_buf = Arc::new(Mutex::new(String::new()));
    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let saw_compiler_output = Arc::new(AtomicBool::new(false));
    let (lock_tx, mut lock_rx) = oneshot::channel::<String>();
    let lock_tx = Arc::new(Mutex::new(Some(lock_tx)));

    let stdout_task = child.stdout.take().map(|reader| {
        let buf = Arc::clone(&stdout_buf);
        let saw_out = Arc::clone(&saw_compiler_output);
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    saw_out.store(true, Ordering::Release);
                }
                if let Ok(mut g) = buf.lock() {
                    if g.len() < 4 * 1024 * 1024 {
                        g.push_str(&line);
                        g.push('\n');
                    }
                }
            }
        })
    });

    let stderr_task = child.stderr.take().map(|reader| {
        let buf = Arc::clone(&stderr_buf);
        let tx_slot = Arc::clone(&lock_tx);
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if is_cargo_lock_wait_line(trimmed) {
                    if let Ok(mut slot) = tx_slot.lock() {
                        if let Some(tx) = slot.take() {
                            let _ = tx.send(trimmed.to_string());
                        }
                    }
                }
                if let Ok(mut g) = buf.lock() {
                    if g.len() < 256 * 1024 {
                        g.push_str(&line);
                        g.push('\n');
                    }
                }
            }
        })
    });

    enum WaitOutcome {
        Exited(i32),
        LockBusy(String),
        TimedOut,
    }

    let deadline = tokio::time::Instant::now() + timeout;
    let outcome = tokio::select! {
        res = child.wait() => {
            match res {
                Ok(status) => WaitOutcome::Exited(status.code().unwrap_or(-1)),
                Err(_) => WaitOutcome::Exited(-1),
            }
        }
        lock_msg = &mut lock_rx => {
            if let Ok(msg) = lock_msg {
                // Allow a short grace window for transient locks to clear before aborting as lock_busy.
                let grace_res = tokio::time::timeout(lock_wait, child.wait()).await;
                match grace_res {
                    Ok(Ok(status)) => WaitOutcome::Exited(status.code().unwrap_or(-1)),
                    Ok(Err(_)) => WaitOutcome::Exited(-1),
                    Err(_) => {
                        if saw_compiler_output.load(Ordering::Acquire) {
                            // Lock already cleared and rustc is emitting JSON; wait up to remaining timeout.
                            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                            match tokio::time::timeout(rem, child.wait()).await {
                                Ok(Ok(status)) => WaitOutcome::Exited(status.code().unwrap_or(-1)),
                                Ok(Err(_)) => WaitOutcome::Exited(-1),
                                Err(_) => WaitOutcome::TimedOut,
                            }
                        } else {
                            WaitOutcome::LockBusy(msg)
                        }
                    }
                }
            } else {
                // Stderr closed without lock message; wait for child exit up to deadline.
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(rem, child.wait()).await {
                    Ok(Ok(status)) => WaitOutcome::Exited(status.code().unwrap_or(-1)),
                    Ok(Err(_)) => WaitOutcome::Exited(-1),
                    Err(_) => WaitOutcome::TimedOut,
                }
            }
        }
        _ = tokio::time::sleep_until(deadline) => {
            WaitOutcome::TimedOut
        }
    };

    match outcome {
        WaitOutcome::LockBusy(msg) => {
            let _ = child.start_kill();
            drop(job);
            let _ = tokio::time::timeout(Duration::from_millis(300), child.wait()).await;
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            BgVerifyReport {
                generation,
                edit_label,
                packages: packages.to_vec(),
                status: "lock_busy".to_string(),
                duration_seconds: dur,
                error_count: 0,
                warning_count: 0,
                diagnostics: Vec::new(),
                hints: Vec::new(),
                lock_message: Some(msg),
            }
        }
        WaitOutcome::TimedOut => {
            let _ = child.start_kill();
            drop(job);
            let _ = tokio::time::timeout(Duration::from_millis(300), child.wait()).await;
            if let Some(t) = stdout_task {
                t.abort();
            }
            if let Some(t) = stderr_task {
                t.abort();
            }
            let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            BgVerifyReport {
                generation,
                edit_label,
                packages: packages.to_vec(),
                status: "timed_out".to_string(),
                duration_seconds: dur,
                error_count: 0,
                warning_count: 0,
                diagnostics: Vec::new(),
                hints: Vec::new(),
                lock_message: None,
            }
        }
        WaitOutcome::Exited(exit_code) => {
            // Brief grace for pipes to drain after process exit.
            if let Some(t) = stdout_task {
                let _ = tokio::time::timeout(Duration::from_millis(250), t).await;
            }
            if let Some(t) = stderr_task {
                let _ = tokio::time::timeout(Duration::from_millis(250), t).await;
            }
            drop(job);
            let dur = (started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
            let stdout = stdout_buf
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let stderr = stderr_buf
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();

            let parsed = parse_cargo_json_diagnostics(&stdout);
            let mut errs = Vec::new();
            let mut warns = Vec::new();
            for d in parsed {
                let is_err = d
                    .get("severity")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("error"));
                if is_err {
                    errs.push(d);
                } else {
                    warns.push(d);
                }
            }
            let error_count = errs.len();
            let warning_count = warns.len();
            let mut diagnostics = errs;
            diagnostics.extend(warns);
            diagnostics.truncate(MAX_BG_DIAGNOSTICS);

            let hints = if error_count > 0 {
                enrich_rust_diagnostics(workspace_root, &diagnostics)
            } else {
                Vec::new()
            };

            let status = if error_count > 0 || exit_code != 0 {
                if diagnostics.is_empty() {
                    let msg = stderr
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("cargo check exited non-zero")
                        .trim()
                        .to_string();
                    diagnostics.push(json!({
                        "severity": "Error",
                        "file": "",
                        "line": 0,
                        "code": Value::Null,
                        "message": msg,
                    }));
                }
                "failed".to_string()
            } else {
                "ok".to_string()
            };

            BgVerifyReport {
                generation,
                edit_label,
                packages: packages.to_vec(),
                status,
                duration_seconds: dur,
                error_count: if exit_code != 0 && error_count == 0 {
                    1
                } else {
                    error_count
                },
                warning_count,
                diagnostics,
                hints,
                lock_message: None,
            }
        }
    }
}

fn is_cargo_lock_wait_line(line: &str) -> bool {
    line.to_ascii_lowercase()
        .contains("blocking waiting for file lock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::build_settings_object;

    #[test]
    fn rust_analyzer_config_disables_flycheck_and_isolates_target_dir() {
        // Invariant: our own rust-analyzer must NEVER lock the workspace's target/.cargo-lock,
        // so `lock_busy` only fires for genuinely external cargo processes.
        let settings = build_settings_object();
        assert_eq!(settings["checkOnSave"], json!(false));
        assert_eq!(settings["cargo"]["targetDir"], json!(true));
    }

    #[tokio::test]
    async fn bg_verify_catches_type_error_delivers_once_and_cancels_stale_generation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"bg_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn broken() -> i32 { \"not_an_int\" }\n",
        )
        .unwrap();

        let shared_target = std::env::temp_dir()
            .join("semantic-fixture-shared-target")
            .to_string_lossy()
            .to_string();
        let mgr = BgVerifyManager::new();
        let g1 = mgr
            .schedule_with_opts(
                root.clone(),
                vec!["bg_fx".to_string()],
                "edit 'src/lib.rs'".to_string(),
                10,
                Some(shared_target.clone()),
                None,
            )
            .expect("schedule g1");
        assert!(mgr.wait_until_ready(Duration::from_secs(30)).await);
        let rep = mgr.take_completed().expect("first take delivers report");
        assert_eq!(rep.generation, g1);
        assert_eq!(rep.status, "failed");
        assert!(rep.error_count >= 1, "expected E0308 error, got: {rep:?}");
        assert!(
            rep.diagnostics
                .iter()
                .any(|d| d.get("code").and_then(Value::as_str) == Some("E0308")),
            "expected E0308 in diagnostics: {:?}",
            rep.diagnostics
        );
        // One-shot drain: second call must return None.
        assert!(mgr.take_completed().is_none());

        // Superseding: schedule with broken code + long debounce, immediately fix & reschedule!
        let _g2 = mgr
            .schedule(root.clone(), vec!["bg_fx".to_string()], "broken".to_string(), 400)
            .expect("schedule g2");
        std::fs::write(root.join("src/lib.rs"), "pub fn fixed() -> i32 { 42 }\n").unwrap();
        let g3 = mgr
            .schedule_with_opts(
                root.clone(),
                vec!["bg_fx".to_string()],
                "fixed".to_string(),
                10,
                Some(shared_target),
                None,
            )
            .expect("schedule g3");
        assert!(mgr.wait_until_ready(Duration::from_secs(30)).await);
        let rep3 = mgr.take_completed().expect("g3 report");
        assert_eq!(rep3.generation, g3);
        assert_eq!(rep3.status, "ok", "expected ok after fix, got: {rep3:?}");
        assert_eq!(rep3.error_count, 0);

        // Explicit cancel must clear pending/completed report cleanly.
        let _g4 = mgr
            .schedule(root, vec!["bg_fx".to_string()], "cancelled".to_string(), 200)
            .expect("schedule g4");
        mgr.cancel();
        assert!(mgr.take_completed().is_none());
        assert!(mgr.in_flight_packages().is_none());
    }

    #[tokio::test]
    async fn bg_verify_reports_lock_busy_promptly_when_external_process_holds_cargo_lock() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"lock_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("build.rs"),
            "fn main() {\n    if std::env::var_os(\"HOLD_CARGO_LOCK\").is_some() {\n        std::thread::sleep(std::time::Duration::from_secs(20));\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();

        // Spawn a real external `cargo check` holding `target/.cargo-lock` inside build.rs.
        let mut ext_cmd = Command::new(cargo_binary());
        ext_cmd
            .current_dir(&root)
            .args(["check"])
            .env("HOLD_CARGO_LOCK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        ext_cmd.creation_flags(CREATE_NO_WINDOW);
        let mut holder = ext_cmd.spawn().expect("spawn external cargo lock holder");
        let holder_job = WindowsJobObject::new();
        if let Some(ref j) = holder_job {
            assert!(j.attach_child(&holder), "attach test lock holder to Job Object");
        }

        // Wait until Cargo has created `target/.cargo-lock` (up to 5s).
        let lock_file = root.join("target").join(".cargo-lock");
        let wait_deadline = Instant::now() + Duration::from_secs(5);
        while !lock_file.exists() && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Small settle so build.rs has entered sleep while holding the lock.
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = Instant::now();
        let mgr = BgVerifyManager::new();
        mgr.schedule_with_opts(
            root.clone(),
            vec!["lock_fx".to_string()],
            "edit 'src/lib.rs'".to_string(),
            10,
            None,
            Some(400),
        )
        .expect("schedule bg verify under external lock");
        assert!(
            mgr.wait_until_ready(Duration::from_secs(10)).await,
            "bg_verify must report lock_busy quickly instead of timing out at 45s"
        );
        let elapsed = started.elapsed();
        let rep = mgr.take_completed().expect("lock_busy report");

        // Clean up external lock holder immediately.
        let _ = holder.start_kill();
        drop(holder_job);
        let _ = tokio::time::timeout(Duration::from_secs(2), holder.wait()).await;

        assert_eq!(
            rep.status, "lock_busy",
            "expected lock_busy, got: {rep:?} (elapsed={elapsed:?})"
        );
        assert!(
            rep.lock_message
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().contains("file lock")),
            "expected Cargo file lock message: {rep:?}"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "lock_busy took too long ({elapsed:?}), should abort promptly"
        );
    }
}
