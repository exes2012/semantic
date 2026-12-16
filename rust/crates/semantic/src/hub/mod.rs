mod build_changed;
mod build_routing;
mod lifecycle;
mod read_fallback;
mod read_guidance;
mod read_ops;
mod read_passport;
mod routing_ops;
mod search_kind;
mod search_ops;
mod workspace_ops;

pub(crate) use read_guidance::{strip_guidance_fields, GUIDANCE_SESSION_KEY, GUIDANCE_SKIP_KEY};

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use tokio::task::JoinSet;

use rust_backend::bg_verify::BgVerifyManager;
use rust_backend::build_log::parse_build_log_target;

use crate::bg_verify_hook;
use crate::discovery::{discover_workspace, DiscoveryResult};
use crate::dotnet_client::DotnetDaemonClient;
use crate::fast_search::run_fast_search;
use crate::file_cache::invalidate_workspace_file_cache;
use crate::routing::{route_unit, RouteDecision};
use crate::rust_bridge::RustBackendHandle;
use crate::session_cache::SessionWorkingSet;
use crate::types::{
    canonical_windows_key, relative_forward, AgentResult, AgentResultExt, AnchorInfo,
    WorkspaceUnit, WorkspaceUnitKind,
};
use ts_backend::TsWorkspaceBackend;

const DEFAULT_MAX_CONTEXTS: usize = 8;
const DEFAULT_PREWARM_MAX: usize = 2;

/// One anchored workspace root (e.g. a main repo, a git worktree, or a manifest container)
/// with its discovered units and lazily warmed semantic backends.
pub struct WorkspaceContext {
    anchor: AnchorInfo,
    units: Vec<WorkspaceUnit>,
    warnings: Vec<String>,
    active_alias: RwLock<Option<String>>,
    rust_backends: HashMap<String, Arc<RustBackendHandle>>,
    dotnet_clients: HashMap<String, Arc<DotnetDaemonClient>>,
    ts_backends: HashMap<String, Arc<TsWorkspaceBackend>>,
    in_flight: AtomicUsize,
    mutation_lock: tokio::sync::Mutex<()>,
    bg_verify: BgVerifyManager,
}

/// RAII guard pinning a `WorkspaceContext` against LRU/idle eviction while a tool call is active.
pub struct OwnedInFlightGuard {
    ctx: Arc<WorkspaceContext>,
}

impl OwnedInFlightGuard {
    fn acquire(ctx: Arc<WorkspaceContext>) -> Self {
        ctx.in_flight.fetch_add(1, Ordering::AcqRel);
        Self { ctx }
    }

    fn arc(&self) -> &Arc<WorkspaceContext> {
        &self.ctx
    }
}

impl std::ops::Deref for OwnedInFlightGuard {
    type Target = WorkspaceContext;
    fn deref(&self) -> &Self::Target {
        &self.ctx
    }
}

impl Drop for OwnedInFlightGuard {
    fn drop(&mut self) {
        self.ctx.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl WorkspaceContext {
    pub fn from_discovery(discovery: DiscoveryResult) -> Arc<Self> {
        let mut rust_backends = HashMap::new();
        let mut dotnet_clients = HashMap::new();
        let mut ts_backends = HashMap::new();

        for unit in &discovery.units {
            let key = unit.alias.to_ascii_lowercase();
            if unit.kind.is_rust() {
                rust_backends.insert(
                    key,
                    Arc::new(RustBackendHandle::new(unit.entry_point.clone())),
                );
            } else if unit.kind.is_dotnet() {
                dotnet_clients.insert(
                    key,
                    Arc::new(DotnetDaemonClient::with_configuration(
                        unit.entry_point.clone(),
                        unit.configuration.clone(),
                    )),
                );
            } else if unit.kind.is_frontend() {
                ts_backends.insert(
                    key,
                    Arc::new(TsWorkspaceBackend::new(unit.root_dir.clone())),
                );
            }
        }

        Arc::new(Self {
            anchor: discovery.anchor,
            units: discovery.units,
            warnings: discovery.warnings,
            active_alias: RwLock::new(None),
            rust_backends,
            dotnet_clients,
            ts_backends,
            in_flight: AtomicUsize::new(0),
            mutation_lock: tokio::sync::Mutex::new(()),
            bg_verify: BgVerifyManager::new(),
        })
    }

    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn anchor(&self) -> &AnchorInfo {
        &self.anchor
    }

    pub fn units(&self) -> &[WorkspaceUnit] {
        &self.units
    }

    /// Bounded background warmup (default max 2 semantic units; skipped in multi-repo containers).
    pub fn start_prewarm(&self) {
        if std::env::var("SEMANTIC_PREWARM")
            .map(|v| v.trim() == "0" || v.eq_ignore_ascii_case("false"))
            .unwrap_or(false)
        {
            return;
        }

        let max_prewarm = std::env::var("SEMANTIC_PREWARM_MAX")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_PREWARM_MAX);

        if max_prewarm == 0 {
            return;
        }

        // Never auto-prewarm a whole multi-repo container (avoids spawning 10+ compilers on startup).
        if self.anchor.source == "container" && self.semantic_unit_count() > max_prewarm {
            return;
        }

        let has_solution = self
            .units
            .iter()
            .any(|u| u.kind == WorkspaceUnitKind::Solution);
        let mut started = 0usize;
        for unit in &self.units {
            if !unit.kind.is_semantic() || started >= max_prewarm {
                continue;
            }
            // Skip auxiliary standalone .csproj units during prewarm when a .sln exists.
            if has_solution && unit.kind == WorkspaceUnitKind::Project {
                continue;
            }
            // Frontend tsserver starts in ~0.25s lazily on first TS/Angular call; skip prewarm when a primary backend exists.
            if unit.kind.is_frontend() && (has_solution || !self.rust_backends.is_empty()) {
                continue;
            }
            let key = unit.alias.to_ascii_lowercase();
            if self.rust_backends.contains_key(&key) {
                // rust-analyzer starts lazily on the first request routed to the Rust backend.
                continue;
            } else if let Some(client) = self.dotnet_clients.get(&key) {
                let client = Arc::clone(client);
                tokio::spawn(async move {
                    client.start_warmup_background().await;
                });
                started += 1;
            } else if let Some(ts) = self.ts_backends.get(&key) {
                ts.start_warmup();
                started += 1;
            }
        }
    }

    /// Shuts down embedded in-process Rust backends while keeping shared detached `--rust-daemon` warm.
    pub async fn shutdown(&self) {
        self.bg_verify.cancel();
        let mut set = JoinSet::new();
        for backend in self.rust_backends.values() {
            let b = Arc::clone(backend);
            set.spawn(async move {
                b.shutdown_local().await;
            });
        }
        for client in self.dotnet_clients.values() {
            let d = Arc::clone(client);
            set.spawn(async move {
                d.release_lease_best_effort().await;
            });
        }
        for ts in self.ts_backends.values() {
            let t = Arc::clone(ts);
            set.spawn(async move {
                t.shutdown().await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    /// Explicitly shuts down BOTH embedded Rust backends AND shared remote `--rust-daemon` processes.
    pub async fn shutdown_explicit(&self) {
        let mut set = JoinSet::new();
        for backend in self.rust_backends.values() {
            let b = Arc::clone(backend);
            set.spawn(async move {
                b.shutdown_explicit().await;
            });
        }
        for ts in self.ts_backends.values() {
            let t = Arc::clone(ts);
            set.spawn(async move {
                t.shutdown().await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    fn has_any_warm_dotnet(&self) -> bool {
        self.dotnet_clients.values().any(|c| c.is_warm_fast())
    }

    fn is_any_unit_warm_fast(&self) -> bool {
        self.units.iter().any(|u| self.is_unit_warm_fast(u))
    }

    fn is_unit_warm_fast(&self, unit: &WorkspaceUnit) -> bool {
        let key = unit.alias.to_ascii_lowercase();
        if let Some(rb) = self.rust_backends.get(&key) {
            return rb.is_warm_fast();
        }
        if let Some(dc) = self.dotnet_clients.get(&key) {
            return dc.is_warm_fast();
        }
        if let Some(ts) = self.ts_backends.get(&key) {
            return ts.is_warm();
        }
        false
    }

    pub(crate) fn is_path_unit_warm_fast(&self, path: &Path) -> bool {
        let rel = relative_forward(&self.anchor.root, path);
        match route_unit(
            &self.units,
            &self.anchor.root,
            Some(&rel),
            self.active_alias().as_deref(),
        ) {
            RouteDecision::Unit(u) => self.is_unit_warm_fast(u),
            _ => false,
        }
    }

    fn is_unit_degraded_fast(&self, unit: &WorkspaceUnit) -> bool {
        let key = unit.alias.to_ascii_lowercase();
        if let Some(dc) = self.dotnet_clients.get(&key) {
            return dc.is_degraded_fast();
        }
        false
    }

    pub(super) fn unit_auto_restore_fast(&self, unit: &WorkspaceUnit) -> Option<Value> {
        let key = unit.alias.to_ascii_lowercase();
        self.dotnet_clients
            .get(&key)
            .and_then(|dc| dc.auto_restore_info())
    }

    async fn is_unit_warm(&self, unit: &WorkspaceUnit) -> bool {
        let key = unit.alias.to_ascii_lowercase();
        if let Some(rb) = self.rust_backends.get(&key) {
            return rb.is_warm().await;
        }
        if let Some(dc) = self.dotnet_clients.get(&key) {
            return dc.is_warm().await;
        }
        if let Some(ts) = self.ts_backends.get(&key) {
            return ts.is_warm();
        }
        false
    }

    fn warm_aliases_fast(&self) -> Vec<String> {
        self.units
            .iter()
            .filter(|u| self.is_unit_warm_fast(u))
            .map(|u| u.alias.clone())
            .collect()
    }

    fn semantic_unit_count(&self) -> usize {
        self.units.iter().filter(|u| u.kind.is_semantic()).count()
    }

    fn active_alias(&self) -> Option<String> {
        self.active_alias
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn drain_completed_bg_builds(&self) -> Vec<rust_backend::bg_build::BgBuildReport> {
        let mut out = rust_backend::bg_build::take_completed_bg_builds(&self.anchor.root);
        for u in &self.units {
            out.extend(rust_backend::bg_build::take_completed_bg_builds(&u.root_dir));
        }
        out
    }

    pub(super) async fn drain_remote_bg_builds(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for rb in self.rust_backends.values() {
            out.extend(rb.poll_bg_builds_if_active().await);
        }
        for dc in self.dotnet_clients.values() {
            out.extend(dc.poll_bg_builds_if_active().await);
        }
        out
    }

    fn owns_git_root(&self, git_dir_root: &Path) -> bool {
        let key = canonical_windows_key(git_dir_root);
        self.units.iter().any(|u| {
            let rk = canonical_windows_key(&u.root_dir);
            rk == key || rk.starts_with(&format!("{key}\\"))
        })
    }
}

struct ContextEntry {
    ctx: Arc<WorkspaceContext>,
    last_used: u64,
    last_used_at: Instant,
}

type LoadedContext = (OwnedInFlightGuard, Vec<Arc<WorkspaceContext>>);

/// Unified multi-language Hub backed by a dynamic LRU `HubRegistry` of `WorkspaceContext`s.
/// Transparently handles mid-session git worktrees (`.worktrees/<name>` and sibling worktrees)
/// and valid cross-repo paths while blocking arbitrary OS path traversal.
pub struct Hub {
    primary: RwLock<Arc<WorkspaceContext>>,
    contexts: RwLock<HashMap<String, ContextEntry>>,
    lru_seq: AtomicU64,
    max_contexts: usize,
}


impl Hub {
    /// Discovers the initial workspace with strict precedence and loud errors on invalid `--dir`/`--sln`.
    pub fn discover(
        explicit_dir: Option<&Path>,
        explicit_sln: Option<&Path>,
    ) -> Result<Arc<Self>, String> {
        let discovery = discover_workspace(explicit_dir, explicit_sln)?;
        Ok(Self::from_discovery(discovery))
    }

    pub fn from_discovery(discovery: DiscoveryResult) -> Arc<Self> {
        let max_contexts = std::env::var("SEMANTIC_MAX_CONTEXTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_CONTEXTS)
            .max(1);
        Self::from_discovery_with_max_contexts(discovery, max_contexts)
    }

    pub fn from_discovery_with_max_contexts(
        discovery: DiscoveryResult,
        max_contexts: usize,
    ) -> Arc<Self> {
        let ctx = WorkspaceContext::from_discovery(discovery);
        let key = canonical_windows_key(&ctx.anchor.root);
        let mut map = HashMap::new();
        map.insert(
            key,
            ContextEntry {
                ctx: Arc::clone(&ctx),
                last_used: 1,
                last_used_at: Instant::now(),
            },
        );
        Arc::new(Self {
            primary: RwLock::new(ctx),
            contexts: RwLock::new(map),
            lru_seq: AtomicU64::new(2),
            max_contexts: max_contexts.max(1),
        })
    }

    /// Acquires an in-flight lease on a loaded context root (used by concurrency/eviction tests).
    #[doc(hidden)]
    pub fn pin_loaded_context(&self, root: &Path) -> Option<OwnedInFlightGuard> {
        let key = canonical_windows_key(root);
        let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&key)
            .map(|e| OwnedInFlightGuard::acquire(Arc::clone(&e.ctx)))
    }

    pub fn primary_context(&self) -> Arc<WorkspaceContext> {
        Arc::clone(&self.primary.read().unwrap_or_else(|e| e.into_inner()))
    }

    pub fn anchor(&self) -> AnchorInfo {
        self.primary_context().anchor.clone()
    }

    pub fn units(&self) -> Vec<WorkspaceUnit> {
        self.primary_context().units.clone()
    }

    pub fn start_prewarm(self: &Arc<Self>) {
        self.primary_context().start_prewarm();
    }

    /// Shuts down ALL loaded contexts in the registry (releasing every `rust-analyzer.exe` Job Object).
    pub async fn shutdown(&self) {
        let all: Vec<Arc<WorkspaceContext>> = {
            let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| Arc::clone(&e.ctx)).collect()
        };
        let mut set = JoinSet::new();
        for ctx in all {
            set.spawn(async move {
                ctx.shutdown().await;
            });
        }
        while set.join_next().await.is_some() {}
    }

    pub fn loaded_context_count(&self) -> usize {
        self.contexts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// True if any loaded context has initiated `rust-analyzer` warmup or spawned a Rust daemon.
    #[doc(hidden)]
    pub fn any_rust_lsp_started(&self) -> bool {
        let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
        guard.values().any(|entry| {
            entry
                .ctx
                .rust_backends
                .values()
                .any(|rb| rb.is_lsp_started())
        })
    }

    /// Evicts non-primary contexts idle longer than `idle_ttl` (skipping any context with active in-flight calls),
    /// and shuts down idle embedded `rust-analyzer` backends inside primary after `2 * idle_ttl`.
    pub async fn evict_idle_contexts(&self, idle_ttl: Duration) -> usize {
        let now = Instant::now();
        let primary_key = canonical_windows_key(&self.primary_context().anchor.root);
        let mut to_shutdown: Vec<Arc<WorkspaceContext>> = Vec::new();
        let mut primary_idle_rust: Option<Arc<WorkspaceContext>> = None;

        {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            let stale_keys: Vec<String> = guard
                .iter()
                .filter(|(k, e)| {
                    **k != primary_key
                        && e.ctx.in_flight_count() == 0
                        && now.duration_since(e.last_used_at) >= idle_ttl
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale_keys {
                if let Some(removed) = guard.remove(&k) {
                    to_shutdown.push(removed.ctx);
                }
            }
            if let Some(primary_entry) = guard.get(&primary_key) {
                if primary_entry.ctx.in_flight_count() == 0
                    && now.duration_since(primary_entry.last_used_at) >= idle_ttl.saturating_mul(2)
                {
                    primary_idle_rust = Some(Arc::clone(&primary_entry.ctx));
                }
            }
        }

        let evicted_count = to_shutdown.len();
        for ctx in to_shutdown {
            ctx.shutdown().await;
        }
        if let Some(ctx) = primary_idle_rust {
            ctx.shutdown().await;
        }
        evicted_count
    }

    /// Synchronous fast-path dispatch for CLI mode (skips Tokio/Winsock startup completely!).
    pub fn try_dispatch_sync(&self, tool: &str, params: &Value) -> Option<AgentResult> {
        if !params.is_object() {
            return None;
        }
        let mut normalized = params.clone();
        crate::normalize::normalize_tool_arguments(tool, &mut normalized);
        let params = &normalized;
        let tool_lower = tool.to_ascii_lowercase();
        match tool_lower.as_str() {
            "workspace" => {
                let has_feedback_payload = params
                    .get("arguments")
                    .and_then(|a| a.get("message"))
                    .or_else(|| params.get("message"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if str_param(params, "action").is_none() && has_feedback_payload {
                    return None;
                }
                let action = str_param(params, "action")
                    .unwrap_or("status")
                    .to_ascii_lowercase();
                let target = str_param(params, "target");
                if str_param(params, "workspace").is_some() || str_param(params, "root").is_some() {
                    return None;
                }
                let primary = self.primary_context();
                match action.as_str() {
                    "status" => {
                        // If a C# daemon is already warm, defer to async status so we can probe `degraded`!
                        if primary.has_any_warm_dotnet() {
                            return None;
                        }
                        Some(self.build_status_result(&primary, false))
                    }
                    "solutions" | "units" => Some(self.build_solutions_result(&primary)),
                    "worktrees" => Some(self.build_worktrees_result(&primary)),
                    "open" | "switch" => {
                        let (res, evicted) = self.handle_workspace_open_sync(target);
                        if !evicted.is_empty() {
                            // Need async runtime only if evicting a warm rust-analyzer; drop closes Job Object too.
                            drop(evicted);
                        }
                        Some(res)
                    }
                    "close" => None,
                    "select" => Some(primary.handle_workspace_select(target)),
                    "tree" => {
                        let depth = params
                            .get("depth")
                            .and_then(Value::as_u64)
                            .map(|d| (d as usize).clamp(1, 8))
                            .unwrap_or(2);
                        Some(primary.handle_workspace_tree(target, depth))
                    }
                    "capabilities" => Some(WorkspaceContext::handle_workspace_capabilities()),
                    _ => None,
                }
            }
            "search" => {
                if extract_batch_queries(params).is_some() {
                    return None;
                }
                if let Some(scope) = str_param(params, "scope") {
                    if parse_build_log_target(scope).is_some() {
                        return Some(dispatch_build_log_search(scope, params));
                    }
                }
                let has_project_arg = params
                    .get("arguments")
                    .and_then(|a| a.get("project"))
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !has_project_arg {
                    if let Some((fast_params, auto_note)) = search_kind::prepare_sync_fast_search(params) {
                        let resolved = match self.resolve_context_for_call("search", fast_params) {
                            Ok(v) => v,
                            Err(msg) => return Some(AgentResult::error(msg)),
                        };
                        drop(resolved.evicted);
                        let mut res = run_fast_search(
                            &resolved.ctx.anchor.root,
                            &resolved.ctx.units,
                            &resolved.params,
                        );
                        if let Some((ref line, ref kind_str)) = auto_note {
                            search_kind::annotate_auto_result(&mut res, line, kind_str);
                        }
                        if resolved.rebound {
                            tag_rebound_root(&mut res, &resolved.ctx.anchor.root);
                        }
                        return Some(res);
                    }
                }
                None
            }
            "read" => {
                let resolved = match self.resolve_context_for_call("read", params.clone()) {
                    Ok(v) => v,
                    Err(msg) => return Some(AgentResult::error(msg)),
                };
                drop(resolved.evicted);
                let mut res = resolved.ctx.try_handle_read_sync(&resolved.params)?;
                if resolved.rebound {
                    tag_rebound_root(&mut res, &resolved.ctx.anchor.root);
                }
                Some(res)
            }
            _ => None,
        }
    }

    /// Attaches any completed background cargo check or build report for `root` onto `res` (used on dedup cache hits).
    pub fn attach_completed_bg_verify(&self, root: &Path, res: &mut AgentResult) {
        let key = canonical_windows_key(root);
        let ctx_opt = {
            let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&key).map(|e| Arc::clone(&e.ctx))
        };
        if let Some(ctx) = ctx_opt {
            if let Some(report) = ctx.bg_verify.take_completed() {
                bg_verify_hook::attach_report(res, report);
            }
            let bg_builds = ctx.drain_completed_bg_builds();
            bg_verify_hook::attach_bg_builds(res, bg_builds);
        }
    }

    /// Waits for any in-flight background cargo check on `root` to finish (for deterministic tests).
    #[doc(hidden)]
    pub async fn wait_bg_verify_for_root(&self, root: &Path, timeout: Duration) -> bool {
        let key = canonical_windows_key(root);
        let ctx_opt = {
            let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&key).map(|e| Arc::clone(&e.ctx))
        };
        match ctx_opt {
            Some(ctx) => ctx.bg_verify.wait_until_ready(timeout).await,
            None => true,
        }
    }

    /// Dispatches one of the 8 public MCP/CLI tools with dynamic `HubRegistry` binding.
    pub async fn dispatch(&self, tool: &str, params: Value) -> AgentResult {
        self.dispatch_with_cache(tool, params, None).await
    }

    /// Dispatches a tool call with an optional shared `SessionWorkingSet` for batch read dedup.
    pub async fn dispatch_with_cache(
        &self,
        tool: &str,
        params: Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        let mut params = if params.is_object() {
            params
        } else {
            Value::Object(Map::new())
        };
        let tool_lower = tool.to_ascii_lowercase();

        if let Err(err_res) =
            crate::normalize::normalize_and_validate_tool_arguments(&tool_lower, &mut params)
        {
            return *err_res;
        }

        if tool_lower == "workspace" {
            return self.handle_workspace(params).await;
        }

        if !matches!(
            tool_lower.as_str(),
            "search" | "read" | "context" | "refactor" | "cleanup" | "verify" | "build"
        ) {
            return AgentResult::error(format!(
                "Unknown tool '{tool}'. Available tools: workspace, search, read, context, refactor, cleanup, verify, build."
            ));
        }

        let resolved = match self.resolve_context_for_call(&tool_lower, params) {
            Ok(v) => v,
            Err(msg) => return AgentResult::error(msg),
        };
        let ResolvedCall {
            ctx,
            params: effective_params,
            rebound,
            evicted,
        } = resolved;

        for old in evicted {
            tokio::spawn(async move {
                old.shutdown().await;
            });
        }

        if bg_verify_hook::should_cancel_before_dispatch(&tool_lower, &effective_params) {
            ctx.bg_verify.cancel();
        }

        let mut scheduled_bg = false;
        let mut res = match tool_lower.as_str() {
            "search" => ctx.handle_search(ctx.arc(), effective_params).await,
            "read" => ctx.handle_read(ctx.arc(), effective_params, session_cache).await,
            "context" => ctx.handle_context(ctx.arc(), effective_params).await,
            "refactor" => {
                let _mutation_guard = ctx.mutation_lock.lock().await;
                let mut r = ctx.handle_refactor(effective_params.clone()).await;
                if !r.is_error() {
                    invalidate_workspace_file_cache(&ctx.anchor.root);
                    scheduled_bg = bg_verify_hook::maybe_schedule_after_refactor(
                        &ctx.bg_verify,
                        &ctx.units,
                        &effective_params,
                        &mut r,
                    );
                }
                r
            }
            "cleanup" => {
                let _mutation_guard = ctx.mutation_lock.lock().await;
                let r = ctx.handle_cleanup(effective_params).await;
                if !r.is_error() {
                    invalidate_workspace_file_cache(&ctx.anchor.root);
                }
                r
            }
            "verify" => ctx.handle_verify(effective_params).await,
            "build" => ctx.handle_build(effective_params).await,
            _ => unreachable!(),
        };

        if !scheduled_bg {
            if let Some(report) = ctx.bg_verify.take_completed() {
                bg_verify_hook::attach_report(&mut res, report);
            }
        }
        let bg_builds = ctx.drain_completed_bg_builds();
        bg_verify_hook::attach_bg_builds(&mut res, bg_builds);
        let just_handed_off = res
            .data
            .as_ref()
            .and_then(|d| d.get("stillRunning"))
            .and_then(Value::as_bool)
            == Some(true);
        if !just_handed_off {
            let remote_bg_builds = ctx.drain_remote_bg_builds().await;
            bg_verify_hook::attach_bg_build_values(&mut res, remote_bg_builds);
        }

        if rebound {
            tag_rebound_root(&mut res, &ctx.anchor.root);
        }
        res
    }
}

use self::lifecycle::{tag_rebound_root, ResolvedCall};
use self::read_ops::first_batch_target;
use self::routing_ops::first_batch_edit_target;
use self::search_ops::{
    dispatch_build_log_search, extract_batch_queries, extract_search_path_hint, strip_glob_tail,
    symbol_match_rank,
};

pub(super) fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

