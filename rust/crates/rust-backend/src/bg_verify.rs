//! Non-blocking background `cargo check -p <pkg>` runner for fast post-edit verification.
//!
//! After a Rust `refactor(edit)` returns immediately with fast LSP diagnostics
//! (`VERIFY: lsp-only, compile not checked`), this manager runs `cargo check -p <touched_crate>`
//! asynchronously on the warm target directory and attaches the result to the very next
//! tool response on the same workspace — giving agents zero edit latency AND honest compiler
//! feedback without false zeroes.
//!
//! Concurrency invariants:
//! - Monotonic `AtomicU64` generation counter: a newer edit or explicit `build`/`verify(cargo)`
//!   immediately cancels the running background task (dropping `WindowsJobObject` tears down
//!   the entire `cargo -> rustc` process tree) and discards any superseded results.
//! - Short debounce (default 150 ms) collapses rapid consecutive edits into one `cargo check`.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::task::JoinHandle;

use crate::cargo::{run_cargo, CargoRunOptions};
use crate::diag_enrich::enrich_rust_diagnostics;

/// Default debounce window before launching background `cargo check`.
pub const DEFAULT_BG_VERIFY_DEBOUNCE_MS: u64 = 150;
/// Hard timeout for background `cargo check` so a cold workspace never lingers indefinitely.
pub const DEFAULT_BG_VERIFY_TIMEOUT_SECS: u64 = 45;
/// Max diagnostics kept in a piggybacked background check summary.
const MAX_BG_DIAGNOSTICS: usize = 12;

/// Completed background `cargo check` report ready to attach to the next tool response.
#[derive(Debug, Clone)]
pub struct BgVerifyReport {
    pub generation: u64,
    pub edit_label: String,
    pub packages: Vec<String>,
    pub status: String, // "ok" | "failed" | "timed_out"
    pub duration_seconds: f64,
    pub error_count: usize,
    pub warning_count: usize,
    pub diagnostics: Vec<Value>,
    pub hints: Vec<String>,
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

            let res = run_cargo(
                &workspace_root,
                CargoRunOptions {
                    action: "check",
                    crate_info: None,
                    packages: &pkgs_for_task,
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
                    is_verify: true,
                    all_targets: true,
                    deny_warnings: false,
                    strict_lints: false,
                    lib_only: false,
                    timeout_secs: Some(timeout_secs),
                },
            )
            .await;

            if generation.load(Ordering::Acquire) != gen_id {
                return;
            }

            let data = res.data.as_ref();
            let timed_out = data
                .and_then(|d| d.get("timedOut"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let duration_seconds = data
                .and_then(|d| d.get("durationSeconds"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let error_count = data
                .and_then(|d| d.get("errorCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let warning_count = data
                .and_then(|d| d.get("warningCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let exit_code = data
                .and_then(|d| d.get("exitCode"))
                .and_then(Value::as_i64)
                .unwrap_or(if res.status == "ok" { 0 } else { 1 });

            let mut diagnostics: Vec<Value> = data
                .and_then(|d| d.get("items"))
                .and_then(Value::as_array)
                .map(|arr| {
                    // Prioritize errors before warnings in the compact piggybacked snippet.
                    let mut errs: Vec<Value> = Vec::new();
                    let mut warns: Vec<Value> = Vec::new();
                    for item in arr {
                        let is_err = item
                            .get("severity")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.eq_ignore_ascii_case("error"));
                        if is_err {
                            errs.push(item.clone());
                        } else {
                            warns.push(item.clone());
                        }
                    }
                    errs.extend(warns);
                    errs.truncate(MAX_BG_DIAGNOSTICS);
                    errs
                })
                .unwrap_or_default();

            let hints = if error_count > 0 {
                enrich_rust_diagnostics(&workspace_root, &diagnostics)
            } else {
                Vec::new()
            };

            let status = if timed_out {
                "timed_out".to_string()
            } else if error_count > 0 || exit_code != 0 {
                if diagnostics.is_empty() && !res.summary.is_empty() {
                    diagnostics.push(json!({
                        "severity": "Error",
                        "file": "",
                        "line": 0,
                        "code": Value::Null,
                        "message": res.summary,
                    }));
                }
                "failed".to_string()
            } else {
                "ok".to_string()
            };

            let report = BgVerifyReport {
                generation: gen_id,
                edit_label,
                packages: pkgs_for_task,
                status,
                duration_seconds,
                error_count: if exit_code != 0 && error_count == 0 && !timed_out {
                    1
                } else {
                    error_count
                },
                warning_count,
                diagnostics,
                hints,
            };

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

#[cfg(test)]
mod tests {
    use super::*;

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

        let mgr = BgVerifyManager::new();
        let g1 = mgr
            .schedule(root.clone(), vec!["bg_fx".to_string()], "edit 'src/lib.rs'".to_string(), 10)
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

        // Now test superseding: schedule with broken code + long debounce, immediately fix & reschedule!
        let _g2 = mgr
            .schedule(root.clone(), vec!["bg_fx".to_string()], "broken".to_string(), 400)
            .expect("schedule g2");
        std::fs::write(root.join("src/lib.rs"), "pub fn fixed() -> i32 { 42 }\n").unwrap();
        let g3 = mgr
            .schedule(root.clone(), vec!["bg_fx".to_string()], "fixed".to_string(), 10)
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
}
