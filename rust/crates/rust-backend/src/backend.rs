use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use regex::RegexBuilder;
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::cargo::{discover_crates_fallback, discover_crates_via_metadata, RustCrateInfo};
use crate::lsp::RustLspClient;
use crate::protocol::map_lsp_symbol_kind;
use crate::syntax::{
    extract_block_range_at_line, extract_header_at_line, extract_members_in_range,
    is_reexport_line, parse_declarations,
};
use crate::uri::{
    enumerate_workspace_files, is_inside_workspace, is_under_ignored_segment, normalize_path,
    path_key, relative_path, resolve_candidate_path, uri_to_path,
};
use crate::AgentResult;

const DEFAULT_SEARCH_LIMIT: usize = 30;
const MAX_SEARCH_LIMIT: usize = 500;
const DEFAULT_CONTEXT_BUDGET: usize = 4000;
const DEFAULT_LSP_READY_TIMEOUT_SECS: u64 = 35;

#[cfg(any(test, debug_assertions))]
tokio::task_local! {
    static TEST_DISABLE_RA: bool;
}

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub async fn scope_test_disable_ra<F: std::future::Future>(disable: bool, fut: F) -> F::Output {
    TEST_DISABLE_RA.scope(disable, fut).await
}

#[cfg(any(test, debug_assertions))]
fn is_test_ra_disabled() -> bool {
    TEST_DISABLE_RA.try_with(|v| *v).ok().unwrap_or(false)
        || std::env::var("SEMANTIC_TEST_DISABLE_RA")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"))
}

/// Configurable timeout for waiting on cold `rust-analyzer` warm-up before failing a semantic request.
pub(crate) fn lsp_ready_timeout() -> Duration {
    let secs = std::env::var("SEMANTIC_LSP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|s| s.clamp(5, 180))
        .unwrap_or(DEFAULT_LSP_READY_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

pub(crate) enum LspSlot {
    NotStarted,
    Starting,
    Running(RustLspClient),
    Failed { message: String, at: Instant },
}

pub(crate) struct PendingTransaction {
    pub label: String,
    pub old_name: Option<String>,
    pub new_name: Option<String>,
    pub prepared: Vec<(PathBuf, String)>,
    pub originals: Vec<(PathBuf, String)>,
    pub created_files: Vec<PathBuf>,
    pub files_to_delete: Vec<PathBuf>,
}

pub(crate) struct UndoTransaction {
    pub label: String,
    pub originals: Vec<(PathBuf, String)>,
    pub created_files: Vec<PathBuf>,
}

pub(crate) struct BackendInner {
    pub entry_point: PathBuf,
    pub workspace_root: PathBuf,
    pub started_at: Instant,
    pub epoch: AtomicU64,
    pub lsp_generation: AtomicU64,
    pub tx_counter: AtomicU64,
    pub dropped: AtomicBool,
    pub lsp: RwLock<LspSlot>,
    pub lsp_notify: Notify,
    pub bg_builds: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    pub crates_cache: tokio::sync::RwLock<Option<Vec<RustCrateInfo>>>,
    pub recently_modified: Mutex<HashMap<String, (PathBuf, Instant)>>,
    pub pending_transactions: Mutex<HashMap<String, PendingTransaction>>,
    pub undo_transactions: Mutex<HashMap<String, UndoTransaction>>,
    pub last_undo_id: Mutex<Option<String>>,
    pub mutation_lock: tokio::sync::Mutex<()>,
    #[cfg(any(test, debug_assertions))]
    pub test_lsp_binary: Option<String>,
    #[cfg(any(test, debug_assertions))]
    pub test_disable_ra: bool,
}

/// Async Rust semantic backend embedding a long-lived `rust-analyzer` LSP client
/// and on-demand `cargo` / `rustfmt` execution.
pub struct RustWorkspaceBackend {
    pub(crate) inner: Arc<BackendInner>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<RustWorkspaceBackend>();
};

impl Drop for RustWorkspaceBackend {
    fn drop(&mut self) {
        self.inner.dropped.store(true, Ordering::Release);
        self.inner.lsp_generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut slot) = self.inner.lsp.write() {
            // Dropping any Running(RustLspClient) triggers LspOwner::drop -> kills rust-analyzer via Job Object.
            *slot = LspSlot::NotStarted;
        }
        if let Ok(mut handles) = self.inner.bg_builds.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
    }
}

impl RustWorkspaceBackend {
    /// Creates a new backend for `cargo_toml` (either path to `Cargo.toml` or workspace root).
    /// Strictly non-blocking: does NOT spawn `rust-analyzer` or `cargo` synchronously.
    pub fn new(cargo_toml: PathBuf) -> Self {
        Self::new_inner(cargo_toml, None, false)
    }

    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn new_with_test_lsp_binary(cargo_toml: PathBuf, binary: impl Into<String>) -> Self {
        Self::new_inner(cargo_toml, Some(binary.into()), false)
    }

    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn new_without_ra_for_test(cargo_toml: PathBuf) -> Self {
        Self::new_inner(cargo_toml, None, true)
    }

    fn new_inner(
        cargo_toml: PathBuf,
        _test_lsp_binary: Option<String>,
        _test_disable_ra: bool,
    ) -> Self {
        let norm = normalize_path(&cargo_toml);
        let (entry_point, workspace_root) = if norm.is_dir() {
            (norm.join("Cargo.toml"), norm)
        } else {
            let root = norm
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| norm.clone());
            (norm, root)
        };

        Self {
            inner: Arc::new(BackendInner {
                entry_point,
                workspace_root,
                started_at: Instant::now(),
                epoch: AtomicU64::new(1),
                lsp_generation: AtomicU64::new(1),
                tx_counter: AtomicU64::new(1),
                dropped: AtomicBool::new(false),
                lsp: RwLock::new(LspSlot::NotStarted),
                lsp_notify: Notify::new(),
                bg_builds: Mutex::new(Vec::new()),
                crates_cache: tokio::sync::RwLock::new(None),
                recently_modified: Mutex::new(HashMap::new()),
                pending_transactions: Mutex::new(HashMap::new()),
                undo_transactions: Mutex::new(HashMap::new()),
                last_undo_id: Mutex::new(None),
                mutation_lock: tokio::sync::Mutex::new(()),
                #[cfg(any(test, debug_assertions))]
                test_lsp_binary: _test_lsp_binary,
                #[cfg(any(test, debug_assertions))]
                test_disable_ra: _test_disable_ra,
            }),
        }
    }

    /// Root directory of the Cargo workspace.
    pub fn root_dir(&self) -> &Path {
        &self.inner.workspace_root
    }


    /// True if `rust-analyzer` warmup or startup has been triggered (`Starting`, `Running`, or `Failed`).
    pub fn is_lsp_started(&self) -> bool {
        self.inner
            .lsp
            .read()
            .map(|slot| !matches!(&*slot, LspSlot::NotStarted))
            .unwrap_or(false)
    }

    /// True once `rust-analyzer` has finished `cachePriming` (or idle warm-up fallback).
    pub fn is_warm(&self) -> bool {
        self.current_lsp().is_some_and(|c| c.is_warm())
    }

    /// Idempotently spawns `rust-analyzer` in the background (non-blocking).
    /// Atomically transitions `NotStarted | Closed | Failed` -> `Starting` under one write lock.
    pub fn start_warmup(&self) {
        self.start_warmup_inner(false);
    }

    fn start_warmup_inner(&self, force_retry_failed: bool) {
        #[cfg(any(test, debug_assertions))]
        if self.inner.test_disable_ra || is_test_ra_disabled() {
            return;
        }
        if self.inner.dropped.load(Ordering::Acquire) {
            return;
        }
        let spawn_gen = self.inner.lsp_generation.load(Ordering::Acquire);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        {
            let Ok(mut slot) = self.inner.lsp.write() else {
                return;
            };
            match &*slot {
                LspSlot::Starting => return,
                LspSlot::Running(c) if !c.is_closed() => return,
                LspSlot::Failed { at, .. }
                    if !force_retry_failed && at.elapsed() < Duration::from_secs(2) =>
                {
                    return;
                }
                LspSlot::NotStarted | LspSlot::Running(_) | LspSlot::Failed { .. } => {
                    *slot = LspSlot::Starting;
                }
            }
        }

        let inner = Arc::clone(&self.inner);
        handle.spawn(async move {
            let root = inner.workspace_root.clone();
            #[cfg(any(test, debug_assertions))]
            let start_res = if let Some(ref bin) = inner.test_lsp_binary {
                RustLspClient::start_with_binary_for_test(root, bin.clone()).await
            } else {
                RustLspClient::start(root).await
            };
            #[cfg(not(any(test, debug_assertions)))]
            let start_res = RustLspClient::start(root).await;
            match start_res {
                Ok(client) => {
                    if inner.dropped.load(Ordering::Acquire)
                        || inner.lsp_generation.load(Ordering::Acquire) != spawn_gen
                    {
                        client.shutdown().await;
                        return;
                    }
                    if let Ok(mut slot) = inner.lsp.write() {
                        *slot = LspSlot::Running(client);
                    }
                }
                Err(err) => {
                    if inner.lsp_generation.load(Ordering::Acquire) != spawn_gen {
                        return;
                    }
                    if let Ok(mut slot) = inner.lsp.write() {
                        *slot = LspSlot::Failed {
                            message: err.to_string(),
                            at: Instant::now(),
                        };
                    }
                }
            }
            inner.lsp_notify.notify_waiters();
        });
    }

    /// Dispatches one of the 8 MCP/CLI tools (`workspace`, `search`, `read`, `context`,
    /// `refactor`, `cleanup`, `verify`, `build`) against this Rust workspace.
    pub async fn handle_tool(&self, tool: &str, params: Value) -> AgentResult {
        let lower = tool.trim().to_ascii_lowercase();
        let is_reload = lower == "workspace"
            && get_str(&params, "action")
                .is_some_and(|a| a.trim().eq_ignore_ascii_case("reload"));
        let is_non_semantic_search = lower == "search"
            && get_str(&params, "kind").is_some_and(|k| {
                matches!(
                    k.trim().to_ascii_lowercase().as_str(),
                    "text" | "regex" | "file" | "files"
                )
            });
        if !is_reload
            && !is_non_semantic_search
            && matches!(
                lower.as_str(),
                "workspace"
                    | "search"
                    | "read"
                    | "context"
                    | "refactor"
                    | "cleanup"
                    | "verify"
                    | "build"
            )
        {
            self.start_warmup();
        }
        match lower.as_str() {
            "workspace" => self.handle_workspace(&params).await,
            "search" => self.handle_search(&params).await,
            "read" => self.handle_read(&params).await,
            "context" => self.handle_context(&params).await,
            "refactor" => self.handle_refactor(&params).await,
            "cleanup" => self.handle_cleanup(&params).await,
            "verify" => self.handle_verify(&params).await,
            "build" => self.handle_build(&params).await,
            other => AgentResult::error(format!(
                "Unsupported tool '{other}'. Expected one of: workspace, search, read, context, refactor, cleanup, verify, build."
            )),
        }
    }

    /// Gracefully shuts down `rust-analyzer` and releases the Windows Job Object.
    pub async fn shutdown(&self) {
        self.inner.lsp_generation.fetch_add(1, Ordering::AcqRel);
        let client = {
            let mut slot = match self.inner.lsp.write() {
                Ok(g) => g,
                Err(_) => return,
            };
            match std::mem::replace(&mut *slot, LspSlot::NotStarted) {
                LspSlot::Running(c) => Some(c),
                _ => None,
            }
        };
        if let Some(c) = client {
            c.shutdown().await;
        }
        let bg_handles: Vec<tokio::task::JoinHandle<()>> = self
            .inner
            .bg_builds
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        for handle in &bg_handles {
            handle.abort();
        }
        for handle in bg_handles {
            let _ = tokio::time::timeout(Duration::from_millis(500), handle).await;
        }
        self.inner.lsp_notify.notify_waiters();
    }

    /// Returns the child `rust-analyzer` PID if currently running (useful for verification).
    pub fn lsp_pid(&self) -> Option<u32> {
        self.current_lsp().and_then(|c| c.child_pid())
    }

    /// Waits for `rust-analyzer` to become warm up to `timeout` (spawning warmup if not started).
    pub async fn wait_until_warm(&self, timeout: Duration) -> bool {
        self.ensure_lsp_ready(timeout).await.is_ok()
    }

    pub(crate) fn current_lsp(&self) -> Option<RustLspClient> {
        let slot = self.inner.lsp.read().ok()?;
        match &*slot {
            LspSlot::Running(c) if !c.is_closed() => Some(c.clone()),
            _ => None,
        }
    }

    /// Returns the active LSP client if alive, or triggers a non-blocking background respawn
    /// if a previously running `rust-analyzer` crashed/exited mid-session.
    pub(crate) fn current_lsp_or_respawn(&self) -> Option<RustLspClient> {
        let needs_respawn = {
            let slot = self.inner.lsp.read().ok()?;
            match &*slot {
                LspSlot::Running(c) if !c.is_closed() => return Some(c.clone()),
                LspSlot::Running(_) => true,
                LspSlot::Failed { at, .. } if at.elapsed() >= Duration::from_secs(2) => true,
                _ => false,
            }
        };
        if needs_respawn {
            self.start_warmup_inner(false);
        }
        None
    }

    pub fn status_detail(&self) -> String {
        let Ok(slot) = self.inner.lsp.read() else {
            return "unknown".to_string();
        };
        match &*slot {
            LspSlot::NotStarted => "idle".to_string(),
            LspSlot::Starting => "starting".to_string(),
            LspSlot::Running(c) if !c.is_closed() => c.status_detail(),
            LspSlot::Running(_) => "stopped (crashed)".to_string(),
            LspSlot::Failed { message, .. } => format!("failed: {message}"),
        }
    }

    pub(crate) async fn ensure_lsp_ready(
        &self,
        timeout: Duration,
    ) -> Result<RustLspClient, String> {
        let deadline = Instant::now() + timeout;

        // Atomically start or respawn if NotStarted, Closed, or Failed.
        self.start_warmup_inner(true);

        // Wait until initialize completes.
        let client = loop {
            let notified = self.inner.lsp_notify.notified();
            {
                let slot = self
                    .inner
                    .lsp
                    .read()
                    .map_err(|_| "LSP lock poisoned".to_string())?;
                match &*slot {
                    LspSlot::Running(c) if !c.is_closed() => break c.clone(),
                    LspSlot::Failed { message, .. } => {
                        return Err(format!("rust-analyzer failed: {message}"));
                    }
                    LspSlot::NotStarted | LspSlot::Running(_) => {
                        drop(slot);
                        self.start_warmup_inner(false);
                    }
                    LspSlot::Starting => {}
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(
                    "rust-analyzer is still starting; retry shortly or use level=\"cargo\"."
                        .to_string(),
                );
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        };

        if client.is_warm() {
            return Ok(client);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() && client.wait_for_warm(remaining).await {
            return Ok(client);
        }
        if client.is_closed() {
            // rust-analyzer exited mid-warmup; trigger one automatic restart if budget remains.
            self.start_warmup_inner(false);
            let retry_remaining = deadline.saturating_duration_since(Instant::now());
            if !retry_remaining.is_zero() {
                let restarted = loop {
                    let notified = self.inner.lsp_notify.notified();
                    {
                        let slot = self
                            .inner
                            .lsp
                            .read()
                            .map_err(|_| "LSP lock poisoned".to_string())?;
                        match &*slot {
                            LspSlot::Running(c) if !c.is_closed() => break Some(c.clone()),
                            LspSlot::Failed { message, .. } => {
                                return Err(format!("rust-analyzer failed: {message}"));
                            }
                            LspSlot::Starting => {}
                            LspSlot::NotStarted | LspSlot::Running(_) => break None,
                        }
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break None;
                    }
                    let _ = tokio::time::timeout(rem, notified).await;
                };
                if let Some(c) = restarted {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if c.is_warm() || (!rem.is_zero() && c.wait_for_warm(rem).await) {
                        return Ok(c);
                    }
                    if !c.is_closed() {
                        return Err(format!(
                            "rust-analyzer is still indexing ({}); retry shortly or pass level=\"cargo\".",
                            c.status_detail()
                        ));
                    }
                }
            }
            return Err(
                "rust-analyzer stopped unexpectedly; retry or pass level=\"cargo\".".to_string(),
            );
        }
        Err(format!(
            "rust-analyzer is still indexing ({}); retry shortly or pass level=\"cargo\".",
            client.status_detail()
        ))
    }

    pub(crate) async fn get_crates(&self) -> Vec<RustCrateInfo> {
        {
            let guard = self.inner.crates_cache.read().await;
            if let Some(ref cached) = *guard {
                return cached.clone();
            }
        }
        let discovered = discover_crates_via_metadata(&self.inner.workspace_root).await;
        let mut guard = self.inner.crates_cache.write().await;
        *guard = Some(discovered.clone());
        discovered
    }

    pub(crate) async fn find_owning_crate(&self, path_or_name: &str) -> Option<RustCrateInfo> {
        let trimmed = path_or_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let crates = self.get_crates().await;
        if let Some(by_name) = crates
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(trimmed))
        {
            return Some(by_name.clone());
        }

        let lower = trimmed.to_ascii_lowercase();
        let looks_like_path = trimmed.contains('/')
            || trimmed.contains('\\')
            || lower.ends_with(".rs")
            || lower.ends_with("cargo.toml");
        let candidate = resolve_candidate_path(&self.inner.workspace_root, trimmed)?;
        if !looks_like_path && !candidate.exists() {
            return None;
        }
        crates
            .into_iter()
            .filter(|c| is_inside_workspace(&c.root_dir, &candidate))
            .max_by_key(|c| c.root_dir.as_os_str().len())
    }

    pub(crate) fn record_modified(&self, full_path: &Path) {
        self.inner.epoch.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.inner.recently_modified.lock() {
            map.insert(
                path_key(full_path),
                (full_path.to_path_buf(), Instant::now()),
            );
        }
    }

    pub(crate) fn relative_path(&self, full_path: &Path) -> String {
        relative_path(&self.inner.workspace_root, full_path)
    }

    // -------------------------------------------------------------------------
    // Tool: workspace
    // -------------------------------------------------------------------------
    async fn handle_workspace(&self, params: &Value) -> AgentResult {
        let action = get_str(params, "action")
            .unwrap_or("status")
            .trim()
            .to_ascii_lowercase();

        match action.as_str() {
            "projects" | "crates" => self.handle_workspace_crates().await,
            "capabilities" => self.handle_workspace_capabilities(),
            "reload" => self.handle_workspace_reload().await,
            "tree" => self.handle_workspace_tree(params),
            _ => self.handle_workspace_status().await,
        }
    }

    async fn handle_workspace_status(&self) -> AgentResult {
        let crates = self
            .inner
            .crates_cache
            .read()
            .await
            .clone()
            .unwrap_or_else(|| discover_crates_fallback(&self.inner.workspace_root));
        let rs_files = enumerate_workspace_files(
            &self.inner.workspace_root,
            &self.inner.workspace_root,
            &["rs"],
        )
        .len();
        let warm = self.is_warm();
        let detail = self.status_detail();
        let ws_name = self
            .inner
            .workspace_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rust-workspace".to_string());
        let crate_names: Vec<String> = crates.iter().map(|c| c.name.clone()).collect();
        let uptime = (self.inner.started_at.elapsed().as_secs_f64() * 10.0).round() / 10.0;
        let epoch = self.inner.epoch.load(Ordering::Relaxed);

        AgentResult::ok(
            format!(
                "Rust workspace '{ws_name}': {} crate(s), {rs_files} .rs file(s), rust-analyzer={detail}.",
                crates.len()
            ),
            json!({
                "status": if warm { "warm" } else { "indexing" },
                "isWarm": warm,
                "detail": detail,
                "entryPoint": self.inner.entry_point.to_string_lossy(),
                "workspaceRoot": self.inner.workspace_root.to_string_lossy(),
                "crates": crate_names,
                "projects": crates.len(),
                "rustFiles": rs_files,
                "uptimeSeconds": uptime,
                "epoch": epoch,
            }),
        )
        .with_degraded(!warm)
    }

    async fn handle_workspace_crates(&self) -> AgentResult {
        let crates = self.get_crates().await;
        let items: Vec<Value> = crates
            .iter()
            .map(|c| {
                json!({
                    "name": c.name,
                    "version": c.version,
                    "edition": c.edition,
                    "path": self.relative_path(&c.root_dir),
                    "manifest": self.relative_path(&c.manifest_path),
                    "targets": c.targets,
                })
            })
            .collect();
        AgentResult::ok(
            format!("{} Cargo crate(s) in workspace.", items.len()),
            json!({
                "total": items.len(),
                "crates": items,
            }),
        )
    }

    fn handle_workspace_capabilities(&self) -> AgentResult {
        AgentResult::ok(
            "Rust LSP backend capabilities.",
            json!({
                "engine": "rust-analyzer-lsp + rust-syntax-outliner + cargo-json",
                "workspaceActions": ["status", "projects", "crates", "capabilities", "reload", "tree"],
                "searchKinds": ["symbol", "file", "text", "regex"],
                "readViews": ["auto", "outline", "skeleton", "signature", "members", "body", "range", "callers", "callees", "references", "implementations", "diagnostics"],
                "refactorOperations": ["edit", "rename", "safe_delete", "split_to_dir_mod", "extract_module", "move_items", "delete_file", "move_file", "rewrite_use_path", "auto_import", "code_action", "commit", "undo"],
                "cleanupProfiles": ["format", "auto_import", "code-actions"],
                "verifyLevels": ["diagnostics", "semantic", "affected", "cargo"],
                "buildActions": ["check", "build", "test", "clippy", "clippy_test", "check_test", "fmt", "fmt_check"],
            }),
        )
    }

    async fn handle_workspace_reload(&self) -> AgentResult {
        // Clear crate cache and reload metadata.
        {
            let mut cache = self.inner.crates_cache.write().await;
            *cache = None;
        }
        let crates = self.get_crates().await;
        self.inner.epoch.fetch_add(1, Ordering::Relaxed);

        let lsp_action = if let Some(client) = self.current_lsp() {
            let _ = client.sync_all_opened_docs().await;
            if client
                .send_request("rust-analyzer/reloadWorkspace", Some(Value::Null))
                .await
                .is_ok()
            {
                "reloaded via rust-analyzer/reloadWorkspace"
            } else {
                self.shutdown().await;
                self.start_warmup();
                "restarted rust-analyzer"
            }
        } else {
            self.shutdown().await;
            self.start_warmup();
            "started rust-analyzer"
        };

        AgentResult::ok(
            format!(
                "Workspace reloaded ({} crate(s), {lsp_action}).",
                crates.len()
            ),
            json!({
                "crates": crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                "lsp": lsp_action,
                "isWarm": self.is_warm(),
                "epoch": self.inner.epoch.load(Ordering::Relaxed),
            }),
        )
    }

    fn handle_workspace_tree(&self, params: &Value) -> AgentResult {
        let depth = get_usize(params, "depth").unwrap_or(2).clamp(1, 6);
        let root = get_str(params, "target")
            .and_then(|t| resolve_candidate_path(&self.inner.workspace_root, t))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| self.inner.workspace_root.clone());

        let mut lines = Vec::new();
        render_tree(&root, &self.inner.workspace_root, depth, 0, &mut lines);
        AgentResult::ok(
            format!(
                "Workspace tree for '{}' (depth {depth}, {} entries).",
                self.relative_path(&root),
                lines.len()
            ),
            json!({
                "root": self.relative_path(&root),
                "depth": depth,
                "tree": lines.join("\n"),
            }),
        )
    }

    // -------------------------------------------------------------------------
    // Tool: search
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_search(&self, params: &Value) -> AgentResult {
        let query = get_str(params, "query").unwrap_or("").trim();
        let kind = get_str(params, "kind")
            .unwrap_or("symbol")
            .trim()
            .to_ascii_lowercase();
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);

        match kind.as_str() {
            "file" | "files" => self.search_files(query, params, offset, limit).await,
            "text" | "regex" => {
                self.search_text(query, kind == "regex", params, offset, limit)
                    .await
            }
            _ => self.search_symbols(query, params, offset, limit).await,
        }
    }

    pub(crate) async fn search_symbols(
        &self,
        query: &str,
        params: &Value,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        let path_filter = get_arg_str(params, "path");
        let project_filter = get_arg_str(params, "project")
            .or_else(|| get_arg_str(params, "crate"))
            .or_else(|| {
                // `scope` may be a crate name or relative dir
                get_str(params, "scope").filter(|s| !s.is_empty() && *s != "workspace")
            });
        let kind_filter = get_arg_string_set(params, "symbolKinds");

        // If already started and almost warm, wait briefly; auto-respawn if crashed!
        if let Some(client) = self.current_lsp_or_respawn() {
            if !client.is_warm() {
                let _ = client.wait_for_warm(Duration::from_secs(2)).await;
            }
        }

        let mut used_fallback = false;
        let mut items: Option<Vec<Value>> = None;

        if let Some(client) = self.current_lsp_or_respawn() {
            if client.is_warm() {
                let _ = client.sync_all_opened_docs().await;
                items = self.query_lsp_workspace_symbols(&client, query).await;
            }
        }

        if items.is_none()
            || (items.as_ref().is_some_and(|v| v.is_empty()) && !self.is_warm())
        {
            used_fallback = true;
            items = Some(
                self.search_syntax_symbols(query, path_filter, project_filter)
                    .await,
            );
        }

        let raw_items = items.unwrap_or_default();
        let filtered = self
            .filter_and_rank_symbols(
                raw_items,
                query,
                path_filter,
                project_filter,
                kind_filter.as_ref(),
            )
            .await;

        let include_members = get_arg_str(params, "include")
            .is_some_and(|v| v.eq_ignore_ascii_case("members") || v.eq_ignore_ascii_case("body"));
        let mut page = paginate(filtered, offset, limit);
        self.enrich_symbol_search_page(&mut page, query, include_members);
        let returned = page["returned"].as_u64().unwrap_or(0);
        let total = page["total"].as_u64().unwrap_or(0);

        if used_fallback && total == 0 && !query.trim().is_empty() && query.trim() != "*" {
            let search_root = self.resolve_search_root(path_filter, project_filter).await;
            let macro_hits = crate::syntax_search::scan_macro_text_candidates(
                &self.inner.workspace_root,
                &search_root,
                query,
                10,
            );
            let in_macro_count = macro_hits.iter().filter(|h| h.in_macro).count();
            if let Value::Object(ref mut map) = page {
                map.insert("macroBlind".to_string(), json!(true));
                map.insert(
                    "degradedReasons".to_string(),
                    json!(["rust-analyzer warming: cold syntax index cannot expand macro_rules! or proc-macro definitions"]),
                );
                map.insert(
                    "checksSkipped".to_string(),
                    json!(["macro-expansion symbol index"]),
                );
                if !macro_hits.is_empty() {
                    map.insert(
                        "macroTextHits".to_string(),
                        json!(macro_hits.iter().map(|h| h.to_json()).collect::<Vec<_>>()),
                    );
                }
            }
            if let Some(first) = macro_hits.first() {
                let start_l = first.line.saturating_sub(5).max(1);
                let end_l = first.line + 15;
                let summary = format!(
                    "0 syntax-indexed Rust symbol match(es) for '{query}' (rust-analyzer warming; macro-generated symbols not indexed yet), but found {} text/macro candidate(s) ({in_macro_count} inside macro invocation; first: {}:{}).",
                    macro_hits.len(),
                    first.file,
                    first.line,
                );
                return AgentResult::ok(summary, page)
                    .with_degraded(true)
                    .with_next(vec![
                        format!("read(\"{}:{start_l}-{end_l}\")", first.file),
                        format!("search(\"{query}\", kind=\"text\")"),
                    ]);
            }
            return AgentResult::ok(
                format!(
                    "0 of 0 Rust symbol match(es) for '{query}' (syntax index only; rust-analyzer warming — macro-generated symbols not yet indexed)."
                ),
                page,
            )
            .with_degraded(true);
        }

        let mode_note = if used_fallback {
            " (syntax index; rust-analyzer warming)"
        } else {
            ""
        };

        AgentResult::ok(
            format!("{returned} of {total} Rust symbol match(es) for '{query}'{mode_note}."),
            page,
        )
        .with_degraded(used_fallback)
    }

    async fn query_lsp_workspace_symbols(
        &self,
        client: &RustLspClient,
        query: &str,
    ) -> Option<Vec<Value>> {
        let lsp_query = if query == "*" || query.is_empty() {
            ""
        } else {
            strip_rust_qualifier(query)
        };
        let resp = client
            .send_request("workspace/symbol", Some(json!({ "query": lsp_query })))
            .await
            .ok()?;
        let arr = resp.as_array()?;

        let mut file_cache: HashMap<PathBuf, String> = HashMap::new();
        let mut decl_cache: HashMap<PathBuf, Vec<crate::syntax::RustDeclaration>> = HashMap::new();
        let mut results = Vec::new();
        let crates = self.get_crates().await;

        for sym in arr {
            let Some(name) = sym.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let Some(uri) = sym
                .get("location")
                .and_then(|l| l.get("uri"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(full_path) = uri_to_path(uri) else {
                continue;
            };
            let full_path = normalize_path(&full_path);
            if !is_inside_workspace(&self.inner.workspace_root, &full_path)
                || is_under_ignored_segment(&self.inner.workspace_root, &full_path)
                || !full_path.is_file()
            {
                continue;
            }

            let start = sym.get("location").and_then(|l| l.get("range")).and_then(|r| r.get("start"));
            let line = start.and_then(|s| s.get("line")).and_then(Value::as_u64).unwrap_or(0) as usize + 1;
            let col = start.and_then(|s| s.get("character")).and_then(Value::as_u64).unwrap_or(0) as u32;
            let kind = map_lsp_symbol_kind(sym.get("kind").and_then(Value::as_u64).unwrap_or(0));
            let rel_path = self.relative_path(&full_path);

            let content = file_cache
                .entry(full_path.clone())
                .or_insert_with(|| std::fs::read_to_string(&full_path).unwrap_or_default());

            let reexport = is_reexport_line(content, line);

            let mut container = sym
                .get("containerName")
                .and_then(Value::as_str)
                .filter(|c| !c.trim().is_empty())
                .map(ToString::to_string);

            // Enrich missing impl container from syntax outliner so `Type::method` queries match!
            if container.is_none() && matches!(kind, "fn" | "method" | "const") {
                let decls = decl_cache
                    .entry(full_path.clone())
                    .or_insert_with(|| parse_declarations(content));
                if let Some(found) = decls
                    .iter()
                    .find(|d| d.name == name && d.start_line.abs_diff(line) <= 2)
                {
                    container = found.container.clone();
                }
            }

            let display_name = match &container {
                Some(c) => format!("{c}::{name}"),
                None => name.to_string(),
            };
            let signature = extract_header_at_line(content, line);
            let (_, end_line) = extract_block_range_at_line(content, line);

            let mut item = json!({
                "id": build_symbol_id(&rel_path, line, col, name),
                "name": display_name,
                "shortName": name,
                "kind": kind,
                "file": rel_path,
                "line": line,
                "endLine": end_line,
            });
            if let Some(sig) = signature {
                item["signature"] = json!(sig);
            }
            if reexport {
                item["reexport"] = json!(true);
            }
            if let Some(c) = container {
                item["container"] = json!(c);
            }
            if let Some(cr) = find_crate_in_list(&crates, &full_path) {
                item["crate"] = json!(cr.name);
            }
            results.push(item);
        }

        Some(results)
    }

    async fn search_syntax_symbols(
        &self,
        query: &str,
        path_filter: Option<&str>,
        project_filter: Option<&str>,
    ) -> Vec<Value> {
        let matcher = crate::syntax_search::SyntaxQueryMatcher::parse(query);
        let search_root = self.resolve_search_root(path_filter, project_filter).await;
        let crates = self.get_crates().await;

        let mut results = Vec::new();
        for file in enumerate_workspace_files(&search_root, &self.inner.workspace_root, &["rs"]) {
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            let rel_path = self.relative_path(&file);
            let crate_name = find_crate_in_list(&crates, &file).map(|c| c.name.as_str());

            for decl in parse_declarations(&content) {
                if decl.kind == "impl" && !matcher.include_impls() {
                    continue;
                }
                let display_name = match &decl.container {
                    Some(c) => format!("{c}::{}", decl.name),
                    None => decl.name.clone(),
                };
                if !matcher.matches_decl(&decl, &display_name) {
                    continue;
                }
                let mut item = json!({
                    "id": build_symbol_id(&rel_path, decl.start_line, decl.name_column, &decl.name),
                    "name": display_name,
                    "shortName": decl.name,
                    "kind": decl.kind,
                    "file": rel_path,
                    "line": decl.start_line,
                    "endLine": decl.end_line,
                    "signature": decl.signature,
                });
                if let Some(c) = decl.container {
                    item["container"] = json!(c);
                }
                if let Some(cr) = crate_name {
                    item["crate"] = json!(cr);
                }
                results.push(item);
            }
        }
        results
    }

    async fn filter_and_rank_symbols(
        &self,
        items: Vec<Value>,
        query: &str,
        path_filter: Option<&str>,
        project_filter: Option<&str>,
        kind_filter: Option<&HashSet<String>>,
    ) -> Vec<Value> {
        let norm_path = path_filter.map(|p| {
            p.replace('\\', "/")
                .trim_start_matches("./")
                .trim_matches('/')
                .to_ascii_lowercase()
        });
        let crate_root_rel = match project_filter {
            Some(pf) => self
                .find_owning_crate(pf)
                .await
                .map(|c| self.relative_path(&c.root_dir).to_ascii_lowercase()),
            None => None,
        };
        let bare_query = strip_rust_qualifier(query);

        // Collect all short names that have a real (non-reexport) definition.
        let defined_names: HashSet<String> = items
            .iter()
            .filter(|i| i.get("reexport").and_then(Value::as_bool) != Some(true))
            .filter_map(|i| i.get("shortName").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();

        let mut filtered: Vec<Value> = items
            .into_iter()
            .filter(|item| {
                // Drop `pub use` re-exports whenever a real definition exists!
                let is_reexport = item.get("reexport").and_then(Value::as_bool) == Some(true);
                if is_reexport {
                    let short = item.get("shortName").and_then(Value::as_str).unwrap_or("");
                    if defined_names.contains(short) {
                        return false;
                    }
                }
                true
            })
            .filter(|item| {
                let file = item.get("file").and_then(Value::as_str).unwrap_or("");
                let file_lower = file.to_ascii_lowercase();
                if let Some(ref np) = norm_path {
                    if !file_lower.contains(np) {
                        return false;
                    }
                }
                if let Some(pf) = project_filter {
                    let crate_matches = item
                        .get("crate")
                        .and_then(Value::as_str)
                        .is_some_and(|c| c.eq_ignore_ascii_case(pf));
                    let path_matches = crate_root_rel
                        .as_deref()
                        .is_some_and(|cr| cr.is_empty() || file_lower.starts_with(cr))
                        || file_lower.contains(&pf.to_ascii_lowercase());
                    if !crate_matches && !path_matches {
                        return false;
                    }
                }
                if let Some(kinds) = kind_filter {
                    let kind = item
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if !kinds.contains(&kind) {
                        return false;
                    }
                }
                if query.contains('|') || query.trim().to_ascii_lowercase().starts_with("impl ") {
                    let matcher = crate::syntax_search::SyntaxQueryMatcher::parse(query);
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let short = item.get("shortName").and_then(Value::as_str).unwrap_or("");
                    let sig = item.get("signature").and_then(Value::as_str).unwrap_or("");
                    return matcher.matches_ranked_item(name, short, sig);
                }
                matches_qualified_query(item, query)
            })
            .collect();

        // Drop loose fuzzy-only matches whenever true substring matches exist.
        if !query.is_empty() && query != "*" {
            let has_substring = filtered
                .iter()
                .any(|item| is_substring_symbol_match(item, query, bare_query));
            if has_substring {
                filtered.retain(|item| is_substring_symbol_match(item, query, bare_query));
            }
        }

        filtered.sort_by(|a, b| {
            let sa = score_symbol_match(a, query, bare_query);
            let sb = score_symbol_match(b, query, bare_query);
            sb.cmp(&sa)
                .then_with(|| {
                    a.get("file")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .cmp(
                            &b.get("file")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_ascii_lowercase(),
                        )
                })
                .then_with(|| {
                    a.get("line")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .cmp(&b.get("line").and_then(Value::as_u64).unwrap_or(0))
                })
        });

        filtered
    }

    /// Attaches compact struct fields / enum variants to symbol search results when explicitly requested
    /// (`include="members"`) or automatically for top exact-match structs/enums in small result sets (<= 5).
    fn enrich_symbol_search_page(&self, page: &mut Value, query: &str, explicit_members: bool) {
        let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) else {
            return;
        };
        let auto_attach = !explicit_members && items.len() <= 5 && !query.is_empty() && query != "*";
        if !explicit_members && !auto_attach {
            return;
        }
        let bare_query = strip_rust_qualifier(query).to_ascii_lowercase();
        let mut file_cache: HashMap<PathBuf, String> = HashMap::new();
        let mut enriched = 0usize;

        for item in items.iter_mut() {
            if enriched >= 5 {
                break;
            }
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if !matches!(kind.as_str(), "struct" | "enum" | "trait") {
                continue;
            }
            if auto_attach {
                let short = item
                    .get("shortName")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("name").and_then(Value::as_str))
                    .unwrap_or("");
                if !short.eq_ignore_ascii_case(&bare_query) {
                    continue;
                }
            }
            let Some(rel) = item.get("file").and_then(Value::as_str).map(ToString::to_string) else {
                continue;
            };
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
            if line == 0 {
                continue;
            }
            let full = self.inner.workspace_root.join(&rel);
            let content = file_cache
                .entry(full.clone())
                .or_insert_with(|| std::fs::read_to_string(&full).unwrap_or_default());
            if content.is_empty() {
                continue;
            }
            let (start_line, end_line) = extract_block_range_at_line(content, line);
            if kind == "trait" {
                let decls = parse_declarations(content);
                let trait_name = item
                    .get("shortName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let methods: Vec<String> = decls
                    .iter()
                    .filter(|d| {
                        d.start_line > start_line
                            && d.end_line <= end_line
                            && matches!(d.kind.as_str(), "fn" | "type" | "const")
                            && d.container.as_deref() == Some(trait_name)
                    })
                    .take(20)
                    .map(|d| d.signature.clone())
                    .collect();
                if !methods.is_empty() {
                    item["members"] = json!(methods);
                    enriched += 1;
                }
            } else if let Some(members) = extract_members_in_range(content, &kind, start_line, end_line) {
                let capped: Vec<String> = members.into_iter().take(25).collect();
                if !capped.is_empty() {
                    item["members"] = json!(capped);
                    enriched += 1;
                }
            }
        }
    }

    async fn search_files(
        &self,
        query: &str,
        params: &Value,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        let root = self
            .resolve_search_root(get_arg_str(params, "path"), get_arg_str(params, "project"))
            .await;
        let query_lower = query.to_ascii_lowercase();
        let all = enumerate_workspace_files(
            &root,
            &self.inner.workspace_root,
            &["rs", "toml", "yaml", "yml", "md", "json", "txt"],
        );
        let hits: Vec<Value> = all
            .into_iter()
            .map(|p| self.relative_path(&p))
            .filter(|rel| {
                query_lower.is_empty()
                    || query_lower == "*"
                    || rel.to_ascii_lowercase().contains(&query_lower)
            })
            .map(|rel| json!({ "file": rel }))
            .collect();

        let page = paginate(hits, offset, limit);
        AgentResult::ok(
            format!(
                "{} of {} file(s) matching '{query}'.",
                page["returned"], page["total"]
            ),
            page,
        )
    }

    async fn search_text(
        &self,
        query: &str,
        is_regex: bool,
        params: &Value,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        if query.is_empty() {
            return AgentResult::error("Text search requires a non-empty query.");
        }
        let root = self
            .resolve_search_root(get_arg_str(params, "path"), get_arg_str(params, "project"))
            .await;
        let ignore_case = get_arg_bool(params, "ignoreCase").unwrap_or(true);
        let max_per_file = get_arg_usize(params, "maxPerFile")
            .unwrap_or(10)
            .clamp(1, 200);

        let regex = if is_regex {
            match RegexBuilder::new(query)
                .case_insensitive(ignore_case)
                .build()
            {
                Ok(re) => Some(re),
                Err(e) => return AgentResult::error(format!("Invalid regex '{query}': {e}")),
            }
        } else {
            None
        };
        let query_lower = query.to_ascii_lowercase();

        let mut hits = Vec::new();
        for file in enumerate_workspace_files(
            &root,
            &self.inner.workspace_root,
            &["rs", "toml", "yaml", "yml", "json", "md"],
        ) {
            let Ok(content) = std::fs::read_to_string(&file) else {
                continue;
            };
            let rel = self.relative_path(&file);
            let mut per_file = 0usize;
            for (idx, line) in content.lines().enumerate() {
                let matched = match &regex {
                    Some(re) => re.is_match(line),
                    None if ignore_case => line.to_ascii_lowercase().contains(&query_lower),
                    None => line.contains(query),
                };
                if !matched {
                    continue;
                }
                hits.push(json!({
                    "file": rel,
                    "line": idx + 1,
                    "text": truncate_snippet(line.trim(), 160),
                }));
                per_file += 1;
                if per_file >= max_per_file {
                    break;
                }
            }
        }

        let page = paginate(hits, offset, limit);
        AgentResult::ok(
            format!(
                "{} of {} text match(es) for '{query}'.",
                page["returned"], page["total"]
            ),
            page,
        )
    }

    async fn resolve_search_root(
        &self,
        path_filter: Option<&str>,
        project_filter: Option<&str>,
    ) -> PathBuf {
        if let Some(pf) = project_filter {
            if let Some(cr) = self.find_owning_crate(pf).await {
                return cr.root_dir;
            }
        }
        if let Some(pf) = path_filter {
            if let Some(dir) = resolve_candidate_path(&self.inner.workspace_root, pf) {
                if dir.is_dir() {
                    return dir;
                }
            }
        }
        self.inner.workspace_root.clone()
    }

    // -------------------------------------------------------------------------
    // Tool: context
    // -------------------------------------------------------------------------
    async fn handle_context(&self, params: &Value) -> AgentResult {
        let query = get_str(params, "task")
            .or_else(|| get_str(params, "query"))
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return AgentResult::error("context requires a task description or symbol keyword.");
        }
        let budget = get_usize(params, "budget")
            .unwrap_or(DEFAULT_CONTEXT_BUDGET)
            .clamp(500, 32_000);
        let scope = get_str(params, "scope");

        let keywords = extract_task_keywords(query);
        let mut seen_ids = HashSet::new();
        let mut raw_hits = Vec::new();

        for kw in keywords.iter().take(5) {
            let mut search_params = json!({ "query": kw, "kind": "symbol", "limit": 8 });
            if let Some(sc) = scope {
                search_params["scope"] = json!(sc);
            }
            let res = self.handle_search(&search_params).await;
            if let Some(items) = res
                .data
                .as_ref()
                .and_then(|d| d.get("items"))
                .and_then(Value::as_array)
            {
                for item in items {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    if !id.is_empty() && seen_ids.insert(id.to_string()) {
                        raw_hits.push(item.clone());
                    }
                }
            }
        }

        // Enrich top symbols with signature, callers/callees, and file diagnostics within `budget`.
        let mut enriched = Vec::new();
        let mut used_chars = 0usize;
        let mut truncated = false;
        let mut touched_files = HashSet::new();

        for (idx, mut hit) in raw_hits.into_iter().enumerate() {
            if let Some(file) = hit.get("file").and_then(Value::as_str) {
                touched_files.insert(file.to_string());
            }
            if idx < 4 {
                if let Some(id) = hit.get("id").and_then(Value::as_str).map(ToString::to_string) {
                    let sig = self
                        .handle_read(&json!({ "target": id, "view": "signature" }))
                        .await;
                    if let Some(sig_data) = sig.data {
                        if let Some(s) = sig_data.get("signature") {
                            hit["signature"] = s.clone();
                        }
                        if let Some(h) = sig_data.get("hover") {
                            hit["hover"] = h.clone();
                        }
                    }
                    if self.is_warm() && idx < 2 {
                        let callers = self
                            .handle_read(&json!({ "target": id, "view": "callers", "limit": 5 }))
                            .await;
                        if let Some(cd) = callers.data {
                            if let Some(total) = cd.get("total").and_then(Value::as_u64) {
                                hit["callerCount"] = json!(total);
                                if let Some(citems) = cd.get("items") {
                                    hit["topCallers"] = citems.clone();
                                }
                            }
                        }
                        let callees = self
                            .handle_read(&json!({ "target": id, "view": "callees", "limit": 5 }))
                            .await;
                        if let Some(cd) = callees.data {
                            if let Some(total) = cd.get("total").and_then(Value::as_u64) {
                                hit["calleeCount"] = json!(total);
                                if let Some(citems) = cd.get("items") {
                                    hit["topCallees"] = citems.clone();
                                }
                            }
                        }
                    }
                }
            }

            let entry_len = hit.to_string().len();
            if !enriched.is_empty() && used_chars + entry_len > budget {
                truncated = true;
                break;
            }
            used_chars += entry_len;
            enriched.push(hit);
        }

        // Attach compact diagnostics for touched files when warm and budget permits.
        let mut diagnostics = Vec::new();
        if let Some(client) = self.current_lsp_or_respawn() {
            if client.is_warm() {
                for rel in touched_files.iter().take(4) {
                    let full = self.inner.workspace_root.join(rel);
                    if let Ok(diags) = client.get_diagnostics(&full).await {
                        for d in diags {
                            let item = json!({
                                "file": self.relative_path(Path::new(&d.file)),
                                "line": d.line,
                                "severity": d.severity,
                                "code": d.code,
                                "message": d.message,
                            });
                            let len = item.to_string().len();
                            if used_chars + len > budget {
                                truncated = true;
                                break;
                            }
                            used_chars += len;
                            diagnostics.push(item);
                        }
                    }
                }
            }
        }

        let crates = self.get_crates().await;
        let warm = self.is_warm();
        AgentResult::ok(
            format!(
                "Rust task context: {} symbol(s), {} diagnostic(s) across {} crate(s) ({}).",
                enriched.len(),
                diagnostics.len(),
                crates.len(),
                self.status_detail()
            ),
            json!({
                "workspace": self.inner.workspace_root.to_string_lossy(),
                "status": self.status_detail(),
                "crates": crates.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
                "budget": budget,
                "truncated": truncated,
                "symbols": enriched,
                "diagnostics": diagnostics,
            }),
        )
        .with_degraded(!warm)
    }
}

// -----------------------------------------------------------------------------
// Shared helper functions used across backend / reads / refactor modules
// -----------------------------------------------------------------------------

pub(crate) fn paginate(all: Vec<Value>, offset: usize, limit: usize) -> Value {
    let total = all.len();
    let items: Vec<Value> = all.into_iter().skip(offset).take(limit).collect();
    let returned = items.len();
    let truncated = offset + returned < total;
    let mut page = json!({
        "total": total,
        "returned": returned,
        "truncated": truncated,
        "items": items,
    });
    if truncated {
        page["nextOffset"] = json!(offset + returned);
    }
    page
}

pub(crate) fn build_symbol_id(rel_path: &str, line: usize, col: u32, name: &str) -> String {
    format!("rs:{}:{}:{}:{}", rel_path.replace('\\', "/"), line, col, name)
}

pub(crate) fn strip_rust_qualifier(query: &str) -> &str {
    match query.rfind("::") {
        Some(idx) => &query[idx + 2..],
        None => query,
    }
}

fn matches_qualified_query(item: &Value, query: &str) -> bool {
    if !query.contains("::") {
        return true;
    }
    let full_name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let short_name = item.get("shortName").and_then(Value::as_str).unwrap_or("");
    let container = item.get("container").and_then(Value::as_str).unwrap_or("");
    let file = item.get("file").and_then(Value::as_str).unwrap_or("");
    let query_lower = query.to_ascii_lowercase();
    if full_name.to_ascii_lowercase().contains(&query_lower) {
        return true;
    }
    if let Some((lhs, rhs)) = query.split_once("::") {
        let lhs_norm = lhs.trim().replace('\\', "/").to_ascii_lowercase();
        if lhs_norm.contains('/') || lhs_norm.ends_with(".rs") {
            let file_norm = file.replace('\\', "/").to_ascii_lowercase();
            let file_matches = file_norm == lhs_norm
                || file_norm.ends_with(&format!("/{lhs_norm}"))
                || file_norm.contains(&lhs_norm);
            if !file_matches {
                return false;
            }
            return if rhs.contains("::") {
                matches_qualified_query(item, rhs)
            } else {
                short_name.eq_ignore_ascii_case(rhs) || full_name.eq_ignore_ascii_case(rhs)
            };
        }
    }
    if let Some((owner, member)) = query.rsplit_once("::") {
        let owner_lower = owner.to_ascii_lowercase();
        let member_matches = short_name.eq_ignore_ascii_case(member);
        if member_matches {
            // If container is known, require it to match; if LSP omitted container, allow fallback
            // with lower score in `score_symbol_match`.
            return container.is_empty() || container.to_ascii_lowercase().contains(&owner_lower);
        }
    }
    false
}

fn is_substring_symbol_match(item: &Value, query: &str, bare_query: &str) -> bool {
    if query.is_empty() || query == "*" {
        return true;
    }
    let full_name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let short_name = item.get("shortName").and_then(Value::as_str).unwrap_or(full_name);
    let query_lower = query.to_ascii_lowercase();
    let bare_lower = bare_query.to_ascii_lowercase();
    short_name.to_ascii_lowercase().contains(&bare_lower)
        || full_name.to_ascii_lowercase().contains(&query_lower)
}

fn score_symbol_match(item: &Value, query: &str, bare_query: &str) -> i32 {
    if query.is_empty() || query == "*" {
        return 0;
    }
    let full_name = item.get("name").and_then(Value::as_str).unwrap_or("");
    let short_name = item.get("shortName").and_then(Value::as_str).unwrap_or(full_name);
    let full_lower = full_name.to_ascii_lowercase();
    let short_lower = short_name.to_ascii_lowercase();
    let query_lower = query.to_ascii_lowercase();
    let bare_lower = bare_query.to_ascii_lowercase();
    let penalty = if item.get("reexport").and_then(Value::as_bool) == Some(true) {
        35
    } else {
        0
    };

    let raw = if full_name == query {
        120
    } else if query.contains("::") && full_lower == query_lower {
        110
    } else if query.contains("::") && full_name.ends_with(&format!("::{query}")) {
        105
    } else if short_name == bare_query {
        90
    } else if short_lower == bare_lower {
        80
    } else if short_lower.starts_with(&bare_lower) {
        60
    } else if short_name.contains(bare_query) || full_name.contains(query) {
        45
    } else if short_lower.contains(&bare_lower) || full_lower.contains(&query_lower) {
        35
    } else {
        10
    };
    raw - penalty
}

fn find_crate_in_list<'a>(crates: &'a [RustCrateInfo], full_path: &Path) -> Option<&'a RustCrateInfo> {
    crates
        .iter()
        .filter(|c| is_inside_workspace(&c.root_dir, full_path))
        .max_by_key(|c| c.root_dir.as_os_str().len())
}

fn extract_task_keywords(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    // Preserve `Type::method` tokens intact as well as identifier tokens.
    for token in query.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':')) {
        let cleaned = token.trim_matches(':');
        if cleaned.len() >= 3 {
            let lower = cleaned.to_ascii_lowercase();
            if seen.insert(lower) {
                out.push(cleaned.to_string());
            }
        }
    }
    out
}

fn render_tree(
    dir: &Path,
    workspace_root: &Path,
    max_depth: usize,
    cur_depth: usize,
    out: &mut Vec<String>,
) {
    if cur_depth >= max_depth || out.len() >= 200 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| {
        let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(true);
        (is_file, e.file_name().to_string_lossy().to_ascii_lowercase())
    });

    let indent = "  ".repeat(cur_depth);
    for entry in entries {
        let path = entry.path();
        if is_under_ignored_segment(workspace_root, &path) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            out.push(format!("{indent}{name}/"));
            render_tree(&path, workspace_root, max_depth, cur_depth + 1, out);
        } else {
            out.push(format!("{indent}{name}"));
        }
        if out.len() >= 200 {
            break;
        }
    }
}

pub(crate) fn truncate_snippet(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{prefix}...")
}

pub(crate) fn get_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

pub(crate) fn get_arg_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get("arguments")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
        .or_else(|| params.get(key).and_then(Value::as_str))
}

fn value_as_usize(val: &Value) -> Option<usize> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        .map(|v| v as usize)
}

fn value_as_bool(val: &Value) -> Option<bool> {
    val.as_bool().or_else(|| {
        val.as_str().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" | "none" | "off" => Some(false),
            _ => None,
        })
    })
}

pub(crate) fn get_usize(params: &Value, key: &str) -> Option<usize> {
    params.get(key).and_then(value_as_usize)
}

pub(crate) fn get_arg_usize(params: &Value, key: &str) -> Option<usize> {
    params
        .get("arguments")
        .and_then(|a| a.get(key))
        .and_then(value_as_usize)
        .or_else(|| params.get(key).and_then(value_as_usize))
}

pub(crate) fn get_arg_bool(params: &Value, key: &str) -> Option<bool> {
    params
        .get("arguments")
        .and_then(|a| a.get(key))
        .and_then(value_as_bool)
        .or_else(|| params.get(key).and_then(value_as_bool))
}

pub(crate) fn get_arg_string_set(params: &Value, key: &str) -> Option<HashSet<String>> {
    let val = params
        .get("arguments")
        .and_then(|a| a.get(key))
        .or_else(|| params.get(key))?;
    let mut set = HashSet::new();
    match val {
        Value::String(s) if !s.trim().is_empty() => {
            set.insert(s.trim().to_ascii_lowercase());
        }
        Value::Array(arr) => {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        set.insert(s.trim().to_ascii_lowercase());
                    }
                }
            }
        }
        _ => return None,
    }
    (!set.is_empty()).then_some(set)
}
