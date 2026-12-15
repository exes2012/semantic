use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use rust_backend::build_log::{
    inspect_existing_log, parse_build_log_target, read_build_log, search_build_log,
};

use crate::changed_context::{build_changed_context, parse_changed_context_request};
use crate::discovery::{
    detect_anchor, discover_from_anchor, discover_workspace, has_git_marker, is_valid_code_root,
    list_git_worktrees, DiscoveryResult,
};
use crate::dotnet_client::DotnetDaemonClient;
use crate::fast_search::run_fast_search;
use crate::file_cache::{invalidate_workspace_file_cache, read_cached_text_file};
use crate::intent_context::build_intent_context;
use crate::session_cache::SessionWorkingSet;
use crate::routing::{
    extract_path_hint, looks_like_bare_symbol, looks_like_file_path, parse_line_range_checked,
    parse_rust_symbol_handle, parse_target_line_spec, parse_ts_symbol_handle,
    prefix_value_ids_in_place, resolve_target_path, route_unit, split_file_symbol,
    split_known_alias, strip_alias_in_params, strip_line_spec, LineSpecParse, RouteDecision,
};
use crate::rust_bridge::RustBackendHandle;
use ts_backend::TsWorkspaceBackend;
use crate::slicer::{has_slice_targets, slice_context};
use crate::syntax::{
    missing_file_error, read_file_content, read_file_range, syntax_outline, syntax_skeleton,
};
use crate::telemetry::{handle_telemetry_report, record_agent_feedback};
use crate::tree::render_tree;
use crate::types::{
    AgentResult, AgentResultExt, AnchorInfo, WorkspaceUnit, WorkspaceUnitKind, canonical_windows_key, is_path_within, lexical_normalize, relative_forward, strip_prefix_ascii_ci, strip_prefix_ci_path
};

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
            if let Some(backend) = self.rust_backends.get(&key) {
                backend.start_warmup();
                started += 1;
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
        let mut set = JoinSet::new();
        for backend in self.rust_backends.values() {
            let b = Arc::clone(backend);
            set.spawn(async move {
                b.shutdown_local().await;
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
        let tool_lower = tool.to_ascii_lowercase();
        match tool_lower.as_str() {
            "workspace" => {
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
                let kind = str_param(params, "kind")
                    .unwrap_or("symbol")
                    .to_ascii_lowercase();
                let has_project_arg = params
                    .get("arguments")
                    .and_then(|a| a.get("project"))
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if matches!(kind.as_str(), "text" | "regex" | "file") && !has_project_arg {
                    let resolved = match self.resolve_context_for_call("search", params.clone()) {
                        Ok(v) => v,
                        Err(msg) => return Some(AgentResult::error(msg)),
                    };
                    drop(resolved.evicted);
                    let mut res = run_fast_search(
                        &resolved.ctx.anchor.root,
                        &resolved.ctx.units,
                        &resolved.params,
                    );
                    if resolved.rebound {
                        tag_rebound_root(&mut res, &resolved.ctx.anchor.root);
                    }
                    Some(res)
                } else {
                    None
                }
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
        let params = if params.is_object() {
            params
        } else {
            Value::Object(Map::new())
        };
        let tool_lower = tool.to_ascii_lowercase();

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

        let mut res = match tool_lower.as_str() {
            "search" => ctx.handle_search(ctx.arc(), effective_params).await,
            "read" => ctx.handle_read(ctx.arc(), effective_params, session_cache).await,
            "context" => ctx.handle_context(ctx.arc(), effective_params).await,
            "refactor" => {
                let _mutation_guard = ctx.mutation_lock.lock().await;
                let r = ctx.handle_refactor(effective_params).await;
                if !r.is_error() {
                    invalidate_workspace_file_cache(&ctx.anchor.root);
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

        if rebound {
            tag_rebound_root(&mut res, &ctx.anchor.root);
        }
        res
    }

    // ---------------- HubRegistry Dynamic Binding ----------------

    /// Inspects stateless `workspace` param, cross-context `<alias>::` prefixes, and explicit path arguments
    /// to bind the right `WorkspaceContext` WITHOUT mutating global `primary` (multi-agent safe!).
    fn resolve_context_for_call(
        &self,
        tool: &str,
        mut params: Value,
    ) -> Result<ResolvedCall, String> {
        let primary = self.primary_context();
        let primary_key = canonical_windows_key(&primary.anchor.root);
        let mut evicted_all = Vec::new();

        // Step 0: Explicit stateless `workspace` / `root` parameter binds a context without touching `primary`!
        let base_ctx = if let Some((explicit_ctx, evicted)) =
            self.resolve_explicit_workspace_param(&primary, &mut params)?
        {
            evicted_all.extend(evicted);
            explicit_ctx
        } else if let Some(alias_ctx) = self.find_loaded_context_for_alias(&primary, tool, &params)
        {
            // Step 1: Route `<alias>::...` handles/scopes to whichever loaded context owns that alias!
            alias_ctx
        } else {
            self.touch_context_guarded(&primary)
        };

        let base_rebound = canonical_windows_key(&base_ctx.anchor.root) != primary_key;

        let path_hint = match tool {
            "search" => extract_search_path_hint(&base_ctx.units, &params),
            "read" | "verify" | "refactor" | "cleanup" | "build" => str_param(&params, "target")
                .or_else(|| first_batch_target(&params))
                .or_else(|| first_batch_edit_target(&params))
                .and_then(|t| extract_path_hint(&base_ctx.units, t))
                .map(ToOwned::to_owned),
            "context" => {
                if parse_changed_context_request(&params).is_some() {
                    None
                } else {
                    str_param(&params, "target")
                        .or_else(|| first_batch_target(&params))
                        .or_else(|| str_param(&params, "scope"))
                        .and_then(|s| extract_path_hint(&base_ctx.units, s))
                        .map(ToOwned::to_owned)
                }
            }
            _ => None,
        };

        let Some(hint) = path_hint else {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        };

        // Stored build log handles (`artifact://build/<id>`, `build-log:<id>`) resolve against
        // the shared artifacts directory rather than workspace files.
        if parse_build_log_target(&hint).is_some() {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        }

        // Strip trailing wildcards from globs like `.worktrees/fix-1/**` to locate the target directory.
        let base_hint = strip_glob_tail(&hint);
        if base_hint.is_empty() {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        }

        let slash = base_hint.replace('\\', "/");
        let p = Path::new(&slash);
        let abs = if p.is_absolute() {
            lexical_normalize(p)
        } else {
            // If it matches `<alias>/...` without parent traversal, stay in base_ctx!
            if !slash.split('/').any(|seg| seg == "..")
                && base_ctx.units.iter().any(|u| {
                    slash.eq_ignore_ascii_case(&u.alias)
                        || crate::types::strip_prefix_ascii_ci(&slash, &u.alias)
                            .is_some_and(|r| r.starts_with('/'))
                })
            {
                return Ok(ResolvedCall {
                    ctx: base_ctx,
                    params,
                    rebound: base_rebound,
                    evicted: evicted_all,
                });
            }
            lexical_normalize(&base_ctx.anchor.root.join(p))
        };

        let inside_base = is_path_within(&base_ctx.anchor.root, &abs);
        let nested_git = if inside_base {
            find_nested_git_boundary(&base_ctx.anchor.root, &abs)
                .filter(|g| !base_ctx.owns_git_root(g))
        } else {
            None
        };

        // Fast path: inside base_ctx workspace and does NOT cross an unowned `.git` worktree boundary!
        if inside_base && nested_git.is_none() {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        }

        // Dynamic rebinding needed: either crossed into `.worktrees/<name>` OR points outside base root.
        let target_anchor = if let Some(wt_root) = nested_git {
            detect_anchor(&wt_root)
        } else {
            let probe_dir = nearest_existing_dir(&abs).ok_or_else(|| {
                format!(
                    "Access denied: path '{hint}' is outside workspace '{}' and does not exist.",
                    base_ctx.anchor.root.display()
                )
            })?;
            let detected = detect_anchor(&probe_dir);
            if !is_valid_code_root(&detected) {
                return Err(format!(
                    "Access denied: path '{hint}' is outside workspace '{}' and not inside a recognized project/git root.",
                    base_ctx.anchor.root.display()
                ));
            }
            detected
        };

        let (bound_ctx, evicted) = self.get_or_load_context(target_anchor);
        evicted_all.extend(evicted);
        rebase_params_for_context(tool, &base_ctx.anchor.root, &bound_ctx.anchor.root, &mut params);
        let rebound = canonical_windows_key(&bound_ctx.anchor.root) != primary_key;
        Ok(ResolvedCall {
            ctx: bound_ctx,
            params,
            rebound,
            evicted: evicted_all,
        })
    }

    fn resolve_explicit_workspace_param(
        &self,
        primary: &WorkspaceContext,
        params: &mut Value,
    ) -> Result<Option<LoadedContext>, String> {
        let raw = {
            let Some(map) = params.as_object_mut() else {
                return Ok(None);
            };
            let ws = map
                .remove("workspace")
                .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                .filter(|s| !s.is_empty());
            let root = map
                .remove("root")
                .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                .filter(|s| !s.is_empty());
            ws.or(root)
        };
        let Some(raw) = raw else {
            return Ok(None);
        };

        let resolved_target = self.resolve_workspace_target_path(primary, &raw);
        if !resolved_target.exists() {
            return Err(format!(
                "Workspace target does not exist: '{raw}' (resolved '{}').",
                resolved_target.display()
            ));
        }

        let anchor = if resolved_target.is_file() {
            discover_workspace(None, Some(&resolved_target))?.anchor
        } else {
            detect_anchor(&resolved_target)
        };
        Ok(Some(self.get_or_load_context(anchor)))
    }

    fn resolve_workspace_target_path(&self, primary: &WorkspaceContext, raw: &str) -> PathBuf {
        let worktrees = list_git_worktrees(&primary.anchor);
        if let Some(wt) = worktrees.iter().find(|wt| {
            wt.name.eq_ignore_ascii_case(raw)
                || (raw.eq_ignore_ascii_case("main") && wt.is_main)
        }) {
            return PathBuf::from(&wt.root);
        }
        let raw_slash = raw.replace('\\', "/");
        let p = Path::new(&raw_slash);
        if p.is_absolute() {
            lexical_normalize(p)
        } else {
            let under_primary = lexical_normalize(&primary.anchor.root.join(p));
            if under_primary.exists() {
                under_primary
            } else {
                let wt_candidate = primary.anchor.root.join(".worktrees").join(raw);
                if wt_candidate.is_dir() {
                    lexical_normalize(&wt_candidate)
                } else {
                    under_primary
                }
            }
        }
    }

    /// Scans all loaded contexts in `HubRegistry` when a handle/target/scope names an alias not present
    /// in `primary` (e.g., `ab-cs-mcp::sym:...` while another concurrent agent opened `rust-dxf`).
    fn find_loaded_context_for_alias(
        &self,
        primary: &WorkspaceContext,
        tool: &str,
        params: &Value,
    ) -> Option<OwnedInFlightGuard> {
        let candidate_alias = extract_candidate_alias(tool, params)?;
        if primary
            .units
            .iter()
            .any(|u| u.alias.eq_ignore_ascii_case(&candidate_alias))
        {
            return None;
        }

        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
        let best_key = guard
            .iter()
            .filter(|(_, entry)| {
                entry
                    .ctx
                    .units
                    .iter()
                    .any(|u| u.alias.eq_ignore_ascii_case(&candidate_alias))
            })
            .max_by_key(|(_, entry)| entry.last_used)
            .map(|(k, _)| k.clone())?;
        let entry = guard.get_mut(&best_key)?;
        entry.last_used = tick;
        entry.last_used_at = now;
        Some(OwnedInFlightGuard::acquire(Arc::clone(&entry.ctx)))
    }

    fn touch_context_guarded(&self, ctx: &Arc<WorkspaceContext>) -> OwnedInFlightGuard {
        let key = canonical_windows_key(&ctx.anchor.root);
        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&key) {
            entry.last_used = tick;
            entry.last_used_at = Instant::now();
        }
        OwnedInFlightGuard::acquire(Arc::clone(ctx))
    }

    fn get_or_load_context(
        &self,
        anchor: AnchorInfo,
    ) -> (OwnedInFlightGuard, Vec<Arc<WorkspaceContext>>) {
        let key = canonical_windows_key(&anchor.root);
        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();

        {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&key) {
                entry.last_used = tick;
                entry.last_used_at = now;
                return (
                    OwnedInFlightGuard::acquire(Arc::clone(&entry.ctx)),
                    Vec::new(),
                );
            }
        }

        let discovery = discover_from_anchor(anchor);
        let new_ctx = WorkspaceContext::from_discovery(discovery);
        let primary_key = canonical_windows_key(&self.primary_context().anchor.root);

        let mut evicted = Vec::new();
        {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get_mut(&key) {
                existing.last_used = tick;
                existing.last_used_at = now;
                return (
                    OwnedInFlightGuard::acquire(Arc::clone(&existing.ctx)),
                    Vec::new(),
                );
            }
            let leased = OwnedInFlightGuard::acquire(Arc::clone(&new_ctx));
            guard.insert(
                key.clone(),
                ContextEntry {
                    ctx: new_ctx,
                    last_used: tick,
                    last_used_at: now,
                },
            );
            // Soft LRU eviction: NEVER evict primary, the newly loaded context, OR any context with active in-flight calls!
            while guard.len() > self.max_contexts {
                let victim = guard
                    .iter()
                    .filter(|(k, e)| {
                        **k != primary_key && **k != key && e.ctx.in_flight_count() == 0
                    })
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone());
                let Some(vkey) = victim else { break };
                if let Some(removed) = guard.remove(&vkey) {
                    evicted.push(removed.ctx);
                }
            }
            (leased, evicted)
        }
    }

    // ---------------- Hub-Level Workspace Tool ----------------

    async fn handle_workspace(&self, mut params: Value) -> AgentResult {
        let action = str_param(&params, "action")
            .unwrap_or("status")
            .to_ascii_lowercase();
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        let primary = self.primary_context();

        // Stateless per-call `workspace` parameter binds the inspected context without touching `primary`.
        let ctx = if !matches!(action.as_str(), "open" | "switch" | "close") {
            match self.resolve_explicit_workspace_param(&primary, &mut params) {
                Ok(Some((bound, evicted))) => {
                    for old in evicted {
                        tokio::spawn(async move {
                            old.shutdown().await;
                        });
                    }
                    bound
                }
                Ok(None) => self.touch_context_guarded(&primary),
                Err(msg) => return AgentResult::error(msg),
            }
        } else {
            self.touch_context_guarded(&primary)
        };

        match action.as_str() {
            "status" => {
                // Probe warm C# daemons asynchronously so `degraded: true` is accurately surfaced!
                let mut any_degraded = false;
                for unit in &ctx.units {
                    if unit.kind.is_dotnet() && ctx.is_unit_warm_fast(unit) {
                        let _ = ctx.is_unit_warm(unit).await;
                        any_degraded |= ctx.is_unit_degraded_fast(unit);
                    }
                }
                self.build_status_result(&ctx, any_degraded)
            }
            "solutions" | "units" => self.build_solutions_result(&ctx),
            "worktrees" => self.build_worktrees_result(&ctx),
            "open" | "switch" => {
                let (res, evicted) = self.handle_workspace_open_sync(target.as_deref());
                for old in evicted {
                    old.shutdown().await;
                }
                res
            }
            "close" => self.handle_workspace_close(target.as_deref()).await,
            "select" => ctx.handle_workspace_select(target.as_deref()),
            "tree" => {
                let depth = params
                    .get("depth")
                    .and_then(Value::as_u64)
                    .map(|d| (d as usize).clamp(1, 8))
                    .unwrap_or(2);
                ctx.handle_workspace_tree(target.as_deref(), depth)
            }
            "capabilities" => WorkspaceContext::handle_workspace_capabilities(),
            "feedback" | "report_friction" => record_agent_feedback(&params, &ctx.anchor.root),
            "telemetry" | "friction" => handle_telemetry_report(&params),
            "shutdown" => self.handle_workspace_shutdown(target.as_deref()).await,
            _ => {
                ctx.forward_single_tool("workspace", params, target.as_deref())
                    .await
            }
        }
    }

    async fn handle_workspace_close(&self, target: Option<&str>) -> AgentResult {
        let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            return AgentResult::error(
                "workspace(action=\"close\") requires a workspace path or unit alias in 'target'.",
            );
        };
        let primary = self.primary_context();
        let primary_key = canonical_windows_key(&primary.anchor.root);
        let resolved_path = self.resolve_workspace_target_path(&primary, raw);
        let path_key = canonical_windows_key(&resolved_path);

        let removed_ctx = {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            let matched_key = if guard.contains_key(&path_key) {
                Some(path_key)
            } else {
                guard
                    .iter()
                    .find(|(_, e)| {
                        e.ctx
                            .units
                            .iter()
                            .any(|u| u.alias.eq_ignore_ascii_case(raw))
                    })
                    .map(|(k, _)| k.clone())
            };
            let Some(key) = matched_key else {
                return AgentResult::error(format!("No loaded workspace context matches '{raw}'."));
            };
            if key == primary_key {
                // Keep primary entry in map, just shut down its semantic backends.
                guard.get(&key).map(|e| (Arc::clone(&e.ctx), false))
            } else {
                guard.remove(&key).map(|e| (e.ctx, true))
            }
        };

        let Some((ctx, evicted)) = removed_ctx else {
            return AgentResult::error(format!("No loaded workspace context matches '{raw}'."));
        };
        ctx.shutdown_explicit().await;
        for unit in &ctx.units {
            let key = unit.alias.to_ascii_lowercase();
            if let Some(dc) = ctx.dotnet_clients.get(&key) {
                if dc.is_warm_fast() {
                    let _ = dc.call_tool("shutdown", json!({})).await;
                }
            }
        }
        AgentResult::ok(
            format!(
                "Closed workspace '{}' (evicted={evicted}).",
                ctx.anchor.root.display()
            ),
            json!({
                "root": ctx.anchor.root.to_string_lossy(),
                "evicted": evicted
            }),
        )
    }

    fn build_status_result(&self, primary: &WorkspaceContext, probed_degraded: bool) -> AgentResult {
        let active = primary.active_alias();
        let warm = primary.warm_aliases_fast();
        let worktrees = list_git_worktrees(&primary.anchor);
        let loaded_contexts = self
            .contexts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();

        let mut any_degraded = probed_degraded;
        let unit_summaries: Vec<Value> = primary
            .units
            .iter()
            .map(|u| {
                let deg = primary.is_unit_degraded_fast(u);
                any_degraded |= deg;
                let mut obj = json!({
                    "alias": u.alias,
                    "kind": u.kind.as_str(),
                    "entryPoint": relative_forward(&primary.anchor.root, &u.entry_point),
                    "warm": primary.is_unit_warm_fast(u),
                });
                if let Some(ref cfg) = u.configuration {
                    obj["configuration"] = json!(cfg);
                }
                if deg {
                    obj["degraded"] = json!(true);
                }
                obj
            })
            .collect();

        let mut anchor_obj = json!({
            "source": primary.anchor.source,
            "root": primary.anchor.root.to_string_lossy(),
            "isWorktree": primary.anchor.is_worktree,
        });
        if let Some(ref common) = primary.anchor.git_common_root {
            anchor_obj["gitCommonRoot"] = json!(common.to_string_lossy());
        }

        let mut res = AgentResult::ok(
            format!(
                "Hub workspace at {}:{} with {} unit(s).",
                primary.anchor.source,
                primary.anchor.root.display(),
                primary.units.len()
            ),
            json!({
                "status": "hub",
                "anchor": anchor_obj,
                "active": active,
                "warm": warm,
                "units": unit_summaries,
                "worktreesCount": worktrees.len(),
                "loadedContexts": loaded_contexts,
                "warnings": primary.warnings,
                "degraded": any_degraded
            }),
        );
        res.degraded = any_degraded;
        res
    }

    fn build_solutions_result(&self, primary: &WorkspaceContext) -> AgentResult {
        let active = primary.active_alias();
        let warm = primary.warm_aliases_fast();
        let worktrees = list_git_worktrees(&primary.anchor);
        let units: Vec<Value> = primary
            .units
            .iter()
            .map(|u| {
                let mut obj = json!({
                    "alias": u.alias,
                    "kind": u.kind.as_str(),
                    "entryPoint": relative_forward(&primary.anchor.root, &u.entry_point),
                    "rootDir": relative_forward(&primary.anchor.root, &u.root_dir),
                    "warm": primary.is_unit_warm_fast(u),
                });
                if let Some(ref cfg) = u.configuration {
                    obj["configuration"] = json!(cfg);
                }
                obj
            })
            .collect();

        let mut anchor_obj = json!({
            "source": primary.anchor.source,
            "root": primary.anchor.root.to_string_lossy(),
            "isWorktree": primary.anchor.is_worktree,
        });
        if let Some(ref common) = primary.anchor.git_common_root {
            anchor_obj["gitCommonRoot"] = json!(common.to_string_lossy());
        }

        AgentResult::ok(
            format!("Discovered {} workspace unit(s).", primary.units.len()),
            json!({
                "anchor": anchor_obj,
                "active": active,
                "warm": warm,
                "units": units,
                "worktrees": worktrees,
                "warnings": primary.warnings,
            }),
        )
    }

    fn build_worktrees_result(&self, primary: &WorkspaceContext) -> AgentResult {
        let worktrees = list_git_worktrees(&primary.anchor);
        let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
        let items: Vec<Value> = worktrees
            .iter()
            .map(|wt| {
                let key = canonical_windows_key(Path::new(&wt.root));
                let entry = guard.get(&key);
                let loaded = entry.is_some();
                let warm = entry.is_some_and(|e| e.ctx.is_any_unit_warm_fast());
                json!({
                    "name": wt.name,
                    "root": wt.root,
                    "isMain": wt.is_main,
                    "isCurrent": wt.is_current,
                    "loaded": loaded,
                    "warm": warm,
                })
            })
            .collect();
        AgentResult::ok(
            format!("Discovered {} git worktree(s).", items.len()),
            json!({
                "anchorRoot": primary.anchor.root.to_string_lossy(),
                "isWorktree": primary.anchor.is_worktree,
                "worktrees": items,
            }),
        )
    }

    fn handle_workspace_open_sync(
        &self,
        target: Option<&str>,
    ) -> (AgentResult, Vec<Arc<WorkspaceContext>>) {
        let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            return (
                AgentResult::error("workspace(action=\"open\") requires a worktree name or path in 'target'."),
                Vec::new(),
            );
        };
        let primary = self.primary_context();

        // 1. Match a known git worktree by name (e.g. "fix-1" or "main").
        let worktrees = list_git_worktrees(&primary.anchor);
        let matched_wt = worktrees.iter().find(|wt| {
            wt.name.eq_ignore_ascii_case(raw)
                || (raw.eq_ignore_ascii_case("main") && wt.is_main)
        });

        let resolved_target: PathBuf = if let Some(wt) = matched_wt {
            PathBuf::from(&wt.root)
        } else {
            let raw_slash = raw.replace('\\', "/");
            let p = Path::new(&raw_slash);
            if p.is_absolute() {
                lexical_normalize(p)
            } else {
                let under_primary = lexical_normalize(&primary.anchor.root.join(p));
                if under_primary.exists() {
                    under_primary
                } else {
                    let wt_candidate = primary.anchor.root.join(".worktrees").join(raw);
                    if wt_candidate.is_dir() {
                        lexical_normalize(&wt_candidate)
                    } else {
                        under_primary
                    }
                }
            }
        };

        if !resolved_target.exists() {
            return (
                AgentResult::error(format!(
                    "Workspace target does not exist: '{raw}' (resolved '{}').",
                    resolved_target.display()
                )),
                Vec::new(),
            );
        }

        let discovery = if resolved_target.is_file() {
            match discover_workspace(None, Some(&resolved_target)) {
                Ok(d) => d,
                Err(e) => return (AgentResult::error(e), Vec::new()),
            }
        } else {
            let anchor = detect_anchor(&resolved_target);
            discover_from_anchor(anchor)
        };

        let (new_ctx, evicted) = self.get_or_load_context(discovery.anchor);
        *self.primary.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(new_ctx.arc());

        let res = self.build_solutions_result(&new_ctx);
        (
            AgentResult::ok(
                format!(
                    "Switched active workspace to '{}' ({} unit(s)).",
                    new_ctx.anchor.root.display(),
                    new_ctx.units.len()
                ),
                res.data.unwrap_or_else(|| json!({})),
            ),
            evicted,
        )
    }

    async fn handle_workspace_shutdown(&self, target: Option<&str>) -> AgentResult {
        let all: Vec<Arc<WorkspaceContext>> = {
            let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| Arc::clone(&e.ctx)).collect()
        };
        let mut stopped = Vec::new();
        for ctx in all {
            for unit in &ctx.units {
                if let Some(t) = target {
                    if !unit.alias.eq_ignore_ascii_case(t.trim()) {
                        continue;
                    }
                }
                let key = unit.alias.to_ascii_lowercase();
                if let Some(rb) = ctx.rust_backends.get(&key) {
                    rb.shutdown_explicit().await;
                    stopped.push(unit.alias.clone());
                } else if let Some(dc) = ctx.dotnet_clients.get(&key) {
                    if dc.is_warm_fast() {
                        let _ = dc.call_tool("shutdown", json!({})).await;
                        stopped.push(unit.alias.clone());
                    }
                }
            }
        }
        AgentResult::ok(
            format!("Shutdown sent to {} unit(s).", stopped.len()),
            json!({ "stopped": stopped }),
        )
    }
}

// ---------------- WorkspaceContext Tool Handlers ----------------

impl WorkspaceContext {
    fn handle_workspace_select(&self, target: Option<&str>) -> AgentResult {
        let Some(req) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            *self.active_alias.write().unwrap_or_else(|e| e.into_inner()) = None;
            return AgentResult::ok(
                "Cleared active workspace unit selection (federation active).",
                json!({ "active": null }),
            );
        };

        let Some(found) = self
            .units
            .iter()
            .find(|u| u.alias.eq_ignore_ascii_case(req))
        else {
            let known: Vec<&str> = self.units.iter().map(|u| u.alias.as_str()).collect();
            return AgentResult::error_with_data(
                format!(
                    "Unknown alias '{req}'. Known aliases: {}.",
                    known.join(", ")
                ),
                json!({ "known": known }),
                vec!["workspace(action=\"solutions\")".to_string()],
            );
        };

        *self.active_alias.write().unwrap_or_else(|e| e.into_inner()) = Some(found.alias.clone());
        AgentResult::ok(
            format!("Active workspace unit set to '{}'.", found.alias),
            json!({ "active": found.alias, "kind": found.kind.as_str() }),
        )
    }

    fn handle_workspace_tree(&self, target: Option<&str>, depth: usize) -> AgentResult {
        let resolved = target.and_then(|t| {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(unit) = self
                .units
                .iter()
                .find(|u| u.alias.eq_ignore_ascii_case(trimmed))
            {
                return Some(unit.root_dir.clone());
            }
            let p = Path::new(trimmed);
            let candidate = if p.is_absolute() {
                lexical_normalize(p)
            } else {
                lexical_normalize(&self.anchor.root.join(trimmed.replace('\\', "/")))
            };
            if candidate.is_dir() && is_path_within(&self.anchor.root, &candidate) {
                Some(candidate)
            } else {
                None
            }
        });

        let rendered = render_tree(&self.anchor.root, resolved.as_deref(), depth);
        AgentResult::ok("Workspace tree.", Value::String(rendered))
    }

    fn handle_workspace_capabilities() -> AgentResult {
        AgentResult::ok(
            "Available operations behind the 8-tool unified C#/.NET, Rust, and TypeScript/Angular hub.",
            json!({
                "tools": ["workspace", "search", "read", "context", "refactor", "cleanup", "verify", "build"],
                "workspace": ["status", "solutions", "select", "tree", "worktrees", "open", "switch", "close", "projects", "crates", "capabilities", "reload", "feedback", "telemetry", "shutdown"],
                "search": ["symbol", "text", "regex", "file"],
                "read": ["outline", "skeleton", "range", "content", "signature", "body", "callers", "callees", "references", "implementations", "diagnostics"],
                "refactor": ["edit", "rename", "change_signature", "safe_delete", "split_to_dir_mod", "delete_file", "move_file", "rewrite_use_path", "auto_import", "code_action", "commit", "undo"],
                "cleanup": ["auto_import", "format", "code-actions", "safe"],
                "verify": ["syntax", "semantic", "analyzers", "cargo", "ngc", "tsc"],
                "build": ["check", "typecheck", "build", "rebuild", "restore", "lint", "test", "clippy", "build_test", "clippy_test", "check_test"],
            }),
        )
    }

    fn try_handle_read_sync(&self, params: &Value) -> Option<AgentResult> {
        if has_batch_targets(params) {
            return None;
        }
        let raw_target = str_param(params, "target").unwrap_or("").trim();
        if raw_target.is_empty() {
            return Some(AgentResult::error("target is required for read."));
        }
        if parse_build_log_target(raw_target).is_some() {
            return Some(dispatch_build_log_read(raw_target, params));
        }
        let raw_view = str_param(params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        let budget = params.get("budget").and_then(Value::as_u64).map(|v| v as usize);
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);

        let explicit_range = match parse_read_explicit_range(params, &self.units, raw_target, &raw_view) {
            Ok(r) => r,
            Err(msg) => return Some(AgentResult::error(msg)),
        };

        let unaliased = match split_known_alias(&self.units, raw_target) {
            Some((_, rest)) => rest,
            None => raw_target,
        };
        let (_, target_line_spec) = strip_line_spec(unaliased);
        let resolved_path = resolve_target_path(&self.units, &self.anchor.root, raw_target);

        if let Some(ref p) = resolved_path {
            if !is_path_within(&self.anchor.root, p) {
                return Some(AgentResult::error(format!(
                    "Access denied: path '{raw_target}' is outside workspace '{}'.",
                    self.anchor.root.display()
                )));
            }
        }

        if let Some((start, end)) = explicit_range {
            let path = match resolved_path {
                Some(p) => p,
                None => return Some(AgentResult::error(format!("File not found: '{raw_target}'."))),
            };
            if !path.is_file() {
                return Some(missing_file_error(&path, &self.anchor.root, raw_target));
            }
            return Some(read_file_range(&path, &self.anchor.root, start, end, budget));
        }

        if matches!(raw_view.as_str(), "content" | "raw") {
            let path = match resolved_path {
                Some(p) => p,
                None => return Some(AgentResult::error(format!("File not found: '{raw_target}'."))),
            };
            if !path.is_file() {
                return Some(missing_file_error(&path, &self.anchor.root, raw_target));
            }
            return Some(read_file_content(&path, &self.anchor.root, offset, limit, budget));
        }

        if raw_view == "skeleton" {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return Some(syntax_skeleton(path, &self.anchor.root, budget));
                }
                if looks_like_file_path(unaliased) {
                    return Some(missing_file_error(path, &self.anchor.root, raw_target));
                }
            }
        }

        if matches!(raw_view.as_str(), "outline" | "auto") && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if !path.is_file() {
                    if looks_like_file_path(unaliased) {
                        return Some(missing_file_error(path, &self.anchor.root, raw_target));
                    }
                } else {
                    let ext = path
                        .extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    let route = route_unit(
                        &self.units,
                        &self.anchor.root,
                        Some(raw_target),
                        self.active_alias().as_deref(),
                    );
                    if let RouteDecision::Unit(unit) = route {
                        let backend_matches_ext =
                            (unit.kind.is_rust() && ext == "rs") || (unit.kind.is_dotnet() && ext == "cs");
                        if backend_matches_ext && self.is_unit_warm_fast(unit) {
                            return None;
                        }
                    }
                    return Some(syntax_outline(path, &self.anchor.root, offset, limit));
                }
            }
        }

        None
    }

    async fn handle_search(&self, ctx_arc: &Arc<WorkspaceContext>, params: Value) -> AgentResult {
        if let Some(queries) = extract_batch_queries(&params) {
            return self.handle_search_batch(ctx_arc, queries, &params).await;
        }
        self.handle_search_single(ctx_arc, params).await
    }

    async fn handle_search_batch(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        queries: Vec<String>,
        base_params: &Value,
    ) -> AgentResult {
        if queries.is_empty() {
            return AgentResult::error("search(queries=[...]) requires at least one query.");
        }
        let mut seen = HashSet::new();
        let deduped: Vec<String> = queries
            .into_iter()
            .filter(|q| seen.insert(q.to_ascii_lowercase()))
            .take(12)
            .collect();

        let total_budget = base_params
            .get("budget")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1_000, 32_000))
            .unwrap_or(8_800);
        let default_per_query_limit = (24 / deduped.len().max(1)).clamp(5, 15);
        let sem = Arc::new(Semaphore::new(8));
        let mut set: JoinSet<(usize, String, AgentResult)> = JoinSet::new();

        for (idx, q) in deduped.into_iter().enumerate() {
            let ctx = Arc::clone(ctx_arc);
            let permit_sem = Arc::clone(&sem);
            let mut single = base_params.clone();
            if let Value::Object(ref mut map) = single {
                map.remove("queries");
                map.insert("query".to_string(), Value::String(q.clone()));
                map.entry("limit".to_string())
                    .or_insert_with(|| json!(default_per_query_limit));
            }
            set.spawn(async move {
                let _permit = permit_sem.acquire_owned().await.ok();
                let res = ctx.handle_search_single(&ctx, single).await;
                (idx, q, res)
            });
        }

        let mut ordered: Vec<(usize, String, AgentResult)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                ordered.push(item);
            }
        }
        ordered.sort_by_key(|(idx, _, _)| *idx);

        let mut ok_count = 0usize;
        let mut used_chars = 0usize;
        let mut truncated = false;
        let mut items: Vec<Value> = Vec::with_capacity(ordered.len());

        for (_, q, res) in ordered {
            if !res.is_error() {
                ok_count += 1;
            }
            let approx_len = crate::format::render_compact("search", &res).len();
            if !items.is_empty() && used_chars + approx_len > total_budget {
                truncated = true;
                items.push(json!({
                    "query": q,
                    "status": "ok",
                    "summary": "Skipped payload due to shared batch search budget; query directly if needed.",
                    "data": { "budgetSkipped": true },
                }));
                continue;
            }
            used_chars += approx_len;
            items.push(json!({
                "query": q,
                "status": res.status,
                "summary": res.summary,
                "data": res.data,
            }));
        }

        let total = items.len();
        AgentResult::ok(
            format!("Batch search: {ok_count}/{total} query(s) succeeded."),
            json!({
                "batch": true,
                "total": total,
                "succeeded": ok_count,
                "truncated": truncated,
                "items": items,
            }),
        )
    }

    async fn handle_search_single(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        params: Value,
    ) -> AgentResult {
        if let Some(scope) = str_param(&params, "scope") {
            if parse_build_log_target(scope).is_some() {
                return dispatch_build_log_search(scope, &params);
            }
        }
        let kind = str_param(&params, "kind")
            .unwrap_or("symbol")
            .to_ascii_lowercase();

        let has_project_arg = params
            .get("arguments")
            .and_then(|a| a.get("project"))
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

        if matches!(kind.as_str(), "text" | "regex" | "file") && !has_project_arg {
            let anchor = self.anchor.root.clone();
            let units = self.units.clone();
            return tokio::task::spawn_blocking(move || run_fast_search(&anchor, &units, &params))
                .await
                .unwrap_or_else(|e| AgentResult::error(format!("Search worker failed: {e}")));
        }

        let exclude_tests = params
            .get("excludeTests")
            .or_else(|| params.get("arguments").and_then(|a| a.get("excludeTests")))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let include_spec = params
            .get("include")
            .or_else(|| params.get("arguments").and_then(|a| a.get("include")))
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let want_body = include_spec.split(',').any(|s| s.trim() == "body");
        let want_context = include_spec.split(',').any(|s| s.trim() == "context");
        let context_lines = params
            .get("contextLines")
            .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, 5))
            .unwrap_or(2);
        let max_lines = params
            .get("maxLines")
            .or_else(|| params.get("arguments").and_then(|a| a.get("maxLines")))
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(5, 80))
            .unwrap_or(25);

        let mut res = self.handle_symbol_search(params).await;
        if exclude_tests && !res.is_error() {
            res = self.filter_symbol_search_exclude_tests(res);
        }
        if (want_body || want_context) && !res.is_error() {
            self.enrich_symbol_search_snippets(ctx_arc, &mut res, want_body, context_lines, max_lines)
                .await;
        }
        res
    }

    async fn enrich_symbol_search_snippets(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        res: &mut AgentResult,
        want_body: bool,
        context_lines: usize,
        max_lines: usize,
    ) {
        let Some(Value::Object(ref mut data)) = res.data else {
            return;
        };
        let Some(items) = data.get_mut("items").and_then(Value::as_array_mut) else {
            return;
        };
        if items.is_empty() {
            return;
        }

        let max_enrich = items.len().min(5);
        let mut set: JoinSet<(usize, Option<String>)> = JoinSet::new();
        for (idx, item) in items.iter().take(max_enrich).enumerate() {
            let file = item
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
            let handle = item
                .get("handle")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let ctx = Arc::clone(ctx_arc);

            set.spawn(async move {
                let snippet = if want_body {
                    let target = handle
                        .filter(|h| !h.is_empty())
                        .unwrap_or_else(|| format!("{file}:{line}"));
                    let body_res = ctx
                        .handle_read_single(json!({
                            "target": target,
                            "view": "body",
                            "budget": 1_800,
                        }))
                        .await;
                    body_res
                        .data
                        .as_ref()
                        .and_then(|d| {
                            d.get("body")
                                .or_else(|| d.get("content"))
                                .and_then(Value::as_str)
                        })
                        .map(|s| clip_lines(s, max_lines))
                } else if !file.is_empty() && line > 0 {
                    let start = line.saturating_sub(context_lines).max(1);
                    let end = line + context_lines;
                    let range_res = ctx
                        .handle_read_single(json!({
                            "target": format!("{file}:{start}-{end}"),
                            "budget": 1_200,
                        }))
                        .await;
                    range_res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("content").and_then(Value::as_str))
                        .map(ToString::to_string)
                } else {
                    None
                };
                (idx, snippet)
            });
        }

        let mut collected: Vec<(usize, String)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((idx, Some(snip))) = joined {
                if !snip.trim().is_empty() {
                    collected.push((idx, snip));
                }
            }
        }
        collected.sort_by_key(|(idx, _)| *idx);

        let mut used_chars = 0usize;
        const MAX_ENRICH_CHARS: usize = 5_500;
        for (idx, snip) in collected {
            if used_chars > 0 && used_chars + snip.len() > MAX_ENRICH_CHARS {
                break;
            }
            used_chars += snip.len();
            if let Some(Value::Object(ref mut obj)) = items.get_mut(idx) {
                obj.insert("snippet".to_string(), Value::String(snip));
            }
        }
    }

    fn filter_symbol_search_exclude_tests(&self, mut res: AgentResult) -> AgentResult {
        let Some(Value::Object(ref mut data)) = res.data else {
            return res;
        };
        let Some(Value::Array(items)) = data.get_mut("items") else {
            return res;
        };
        let before = items.len();
        let mut cfg_cache: HashMap<PathBuf, Vec<(usize, usize)>> = HashMap::new();
        items.retain(|item| {
            let file = item
                .get("file")
                .or_else(|| item.get("path"))
                .or_else(|| item.get("filePath"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if file.is_empty() {
                return true;
            }
            if crate::fast_search::is_strict_test_path(file) {
                return false;
            }
            if file.to_ascii_lowercase().ends_with(".rs") {
                if let Some(line) = item.get("line").and_then(Value::as_u64) {
                    if let Some(full) = resolve_target_path(&self.units, &self.anchor.root, file) {
                        let ranges = cfg_cache.entry(full.clone()).or_insert_with(|| {
                            std::fs::read_to_string(&full)
                                .map(|s| rust_backend::reads::rust_cfg_test_ranges(&s))
                                .unwrap_or_default()
                        });
                        let l = line as usize;
                        if ranges.iter().any(|&(s, e)| l >= s && l <= e) {
                            return false;
                        }
                    }
                }
            }
            true
        });
        let after = items.len();
        if after != before {
            let removed = before - after;
            data.insert("returned".to_string(), json!(after));
            if let Some(prev_total) = data.get("total").and_then(Value::as_u64) {
                data.insert(
                    "total".to_string(),
                    json!((prev_total as usize).saturating_sub(removed)),
                );
            }
            res.summary = format!(
                "{} (excludeTests filtered {} test match(es); {} shown).",
                res.summary.trim_end_matches('.'),
                removed,
                after
            );
        }
        res
    }

    async fn handle_symbol_search(&self, mut params: Value) -> AgentResult {

        if str_param(&params, "scope").is_none() {
            if let Some(q) = str_param(&params, "query").map(ToOwned::to_owned) {
                if let Some((unit, rest)) = split_known_alias(&self.units, &q) {
                    if let Value::Object(ref mut map) = params {
                        map.insert("scope".to_string(), json!(unit.alias));
                        map.insert("query".to_string(), json!(rest));
                    }
                }
            }
        }

        let scope = str_param(&params, "scope").map(ToOwned::to_owned);
        let semantic_units: Vec<&WorkspaceUnit> = self
            .units
            .iter()
            .filter(|u| u.kind.is_semantic())
            .collect();

        if semantic_units.is_empty() {
            return AgentResult::error(
                "No Rust or .NET semantic units discovered for symbol search. Use kind=\"text\" or kind=\"file\".",
            );
        }

        if let Some(ref sc) = scope {
            let unit_target = if let Some((u, rest)) = split_known_alias(&self.units, sc) {
                if !rest.trim().is_empty() {
                    if let Value::Object(ref mut map) = params {
                        let args = map
                            .entry("arguments".to_string())
                            .or_insert_with(|| json!({}));
                        if let Value::Object(ref mut amap) = args {
                            amap.entry("path".to_string())
                                .or_insert_with(|| json!(rest.trim()));
                        }
                        map.insert("scope".to_string(), json!(u.alias));
                    }
                }
                Some(u)
            } else {
                semantic_units
                    .iter()
                    .copied()
                    .find(|u| u.alias.eq_ignore_ascii_case(sc))
            };

            if let Some(unit) = unit_target {
                return self.call_unit(unit, "search", params).await;
            }
        }

        if semantic_units.len() == 1 {
            return self.call_unit(semantic_units[0], "search", params).await;
        }

        // Avoid spawning extra daemons for auxiliary standalone `.csproj` units on bare fanout
        // when at least one `.sln` or `Cargo.toml` unit already exists in this workspace.
        let has_primary_unit = semantic_units
            .iter()
            .any(|u| matches!(u.kind, WorkspaceUnitKind::Solution | WorkspaceUnitKind::RustWorkspace));
        let fanout_targets: Vec<&WorkspaceUnit> = if has_primary_unit {
            semantic_units
                .iter()
                .copied()
                .filter(|u| u.kind != WorkspaceUnitKind::Project)
                .collect()
        } else {
            semantic_units.clone()
        };
        if fanout_targets.len() == 1 {
            return self.call_unit(fanout_targets[0], "search", params).await;
        }

        let query = str_param(&params, "query").unwrap_or("").to_string();
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = (params.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize)
            .clamp(1, 2000);

        let mut fanout_params = params.clone();
        if let Value::Object(ref mut map) = fanout_params {
            map.remove("offset");
            map.insert("limit".to_string(), json!(offset + limit));
        }

        let outcomes = self
            .fanout_units(&fanout_targets, "search", fanout_params)
            .await;

        let mut all_items: Vec<Value> = Vec::new();
        let mut total_count = 0usize;
        let mut any_truncated = false;
        let mut failures = Map::new();
        let mut searched_aliases = Vec::new();

        for (alias, res) in outcomes {
            searched_aliases.push(alias.clone());
            if res.is_error() {
                failures.insert(alias, json!(res.summary));
                continue;
            }
            if let Some(Value::Object(mut data)) = res.data {
                let unit_items = match data.remove("items") {
                    Some(Value::Array(arr)) => arr,
                    _ => Vec::new(),
                };
                let unit_total = data
                    .get("total")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(unit_items.len());
                let unit_trunc = data
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                total_count += unit_total;
                any_truncated |= unit_trunc;
                all_items.extend(unit_items);
            }
        }

        let q_lower = query.to_ascii_lowercase();
        all_items.sort_by(|a, b| {
            let sa = symbol_match_rank(a, &q_lower);
            let sb = symbol_match_rank(b, &q_lower);
            sb.cmp(&sa)
        });

        let start = offset.min(all_items.len());
        let end = (start + limit).min(all_items.len());
        let page: Vec<Value> = all_items.drain(start..end).collect();
        let more = all_items.len() > start || (any_truncated && total_count > offset + page.len());

        let mut data = Map::new();
        data.insert("returned".to_string(), json!(page.len()));
        data.insert("total".to_string(), json!(total_count));
        data.insert("truncated".to_string(), json!(more));
        if more {
            data.insert("nextOffset".to_string(), json!(offset + page.len()));
        }
        if !failures.is_empty() {
            data.insert("failures".to_string(), Value::Object(failures.clone()));
        }
        data.insert("items".to_string(), Value::Array(page));

        if failures.len() == searched_aliases.len() {
            return AgentResult {
                status: "error".to_string(),
                summary: format!(
                    "Symbol search failed across all units ({}).",
                    searched_aliases.join(", ")
                ),
                data: Some(Value::Object(data)),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }

        let summary = format!(
            "{} match(es) across {}.",
            data["returned"],
            searched_aliases.join(", ")
        );
        AgentResult::ok(summary, Value::Object(data))
    }

    async fn handle_read(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        params: Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        if let Some(batch) = extract_batch_targets(&params) {
            return self
                .handle_read_batch(ctx_arc, batch, &params, session_cache)
                .await;
        }
        self.handle_read_single(params).await
    }

    async fn handle_read_batch(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        targets: Vec<String>,
        base_params: &Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        if targets.is_empty() {
            return AgentResult::error("read(targets=[...]) requires at least one target.");
        }
        // Within-batch deduplication: avoid reading identical targets twice in the same call.
        let mut seen = HashSet::new();
        let deduped_targets: Vec<String> = targets
            .into_iter()
            .filter(|t| seen.insert(t.to_ascii_lowercase()))
            .collect();

        let total_budget = base_params
            .get("budget")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1_000, 40_000))
            .unwrap_or(9_000);
        // Allow 1.5x proportional share per item (clamped within total_budget) so short items
        // let medium items in the same batch finish without premature truncation while preserving the <10KB anti-spill cap.
        let per_item_budget = (total_budget.saturating_mul(3)
            / (deduped_targets.len().max(1) * 2))
            .clamp(1_200, 6_000.min(total_budget));

        // Execute batch targets concurrently (bounded to 8 in-flight workers) while preserving order
        // and applying per-item disk-mtime-validated session deduplication when available.
        let sem = Arc::new(Semaphore::new(8));
        let mut set: JoinSet<(usize, String, AgentResult)> = JoinSet::new();
        for (idx, target) in deduped_targets.into_iter().enumerate() {
            let ctx = Arc::clone(ctx_arc);
            let permit_sem = Arc::clone(&sem);
            let cache_opt = session_cache.cloned();
            let dedup_req = cache_opt.as_ref().and_then(|_| {
                SessionWorkingSet::build_batch_item_request(&target, base_params, &self.anchor.root)
            });
            let mut single = base_params.clone();
            if let Value::Object(ref mut map) = single {
                map.remove("targets");
                map.remove("session");
                map.remove("dedup");
                map.remove("force");
                map.insert("target".to_string(), Value::String(target.clone()));
                map.entry("budget".to_string())
                    .or_insert_with(|| json!(per_item_budget));
            }
            set.spawn(async move {
                if let (Some(ref cache), Some(ref req)) = (&cache_opt, &dedup_req) {
                    if let Some(hit) = cache.try_hit(req) {
                        return (idx, target, hit);
                    }
                }
                let _permit = permit_sem.acquire_owned().await.ok();
                let res = ctx.handle_read_single(single).await;
                if let (Some(ref cache), Some(ref req)) = (&cache_opt, &dedup_req) {
                    cache.record_read(req, &res, &ctx.anchor.root);
                }
                (idx, target, res)
            });
        }

        let mut ordered: Vec<(usize, String, AgentResult)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(entry) = joined {
                ordered.push(entry);
            }
        }
        ordered.sort_by_key(|(idx, _, _)| *idx);

        let mut results: Vec<(String, AgentResult)> = Vec::with_capacity(ordered.len());
        let mut ok_count = 0usize;
        let mut used_chars = 0usize;
        let mut truncated = false;

        for (_, target, res) in ordered {
            if !res.is_error() {
                ok_count += 1;
            }
            let approx_len = crate::format::render_compact("read", &res).len();
            if !results.is_empty() && used_chars + approx_len > total_budget {
                truncated = true;
                results.push((
                    target,
                    AgentResult::ok(
                        "Skipped payload due to shared batch budget; read directly if needed.",
                        json!({ "budgetSkipped": true }),
                    ),
                ));
                continue;
            }
            used_chars += approx_len;
            results.push((target, res));
        }

        let total = results.len();
        let items: Vec<Value> = results
            .into_iter()
            .map(|(t, r)| {
                json!({
                    "target": t,
                    "status": r.status,
                    "summary": r.summary,
                    "data": r.data,
                })
            })
            .collect();

        AgentResult::ok(
            format!("Batch read: {ok_count}/{total} target(s) succeeded."),
            json!({
                "batch": true,
                "total": total,
                "succeeded": ok_count,
                "truncated": truncated,
                "items": items,
            }),
        )
    }

    async fn handle_read_single(&self, params: Value) -> AgentResult {
        let raw_target = str_param(&params, "target")
            .unwrap_or("")
            .trim()
            .to_string();
        if raw_target.is_empty() {
            return AgentResult::error("target (or targets array) is required for read.");
        }
        if parse_build_log_target(&raw_target).is_some() {
            return dispatch_build_log_read(&raw_target, &params);
        }

        let raw_view = str_param(&params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        let budget = params.get("budget").and_then(Value::as_u64).map(|v| v as usize);
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);

        let explicit_range = match parse_read_explicit_range(&params, &self.units, &raw_target, &raw_view) {
            Ok(r) => r,
            Err(msg) => return AgentResult::error(msg),
        };

        let (unaliased_target, _) = match split_known_alias(&self.units, &raw_target) {
            Some((u, rest)) => (rest.to_string(), Some(u)),
            None => (raw_target.clone(), None),
        };
        let (_, target_line_spec) = strip_line_spec(&unaliased_target);
        let resolved_path = resolve_target_path(&self.units, &self.anchor.root, &raw_target);

        if let Some(ref p) = resolved_path {
            if !is_path_within(&self.anchor.root, p) {
                return AgentResult::error(format!(
                    "Access denied: path '{raw_target}' is outside workspace '{}'.",
                    self.anchor.root.display()
                ));
            }
        }

        if let Some((start, end)) = explicit_range {
            let Some(path) = resolved_path else {
                return AgentResult::error(format!("File not found: '{raw_target}'."));
            };
            if !path.is_file() {
                return missing_file_error(&path, &self.anchor.root, &raw_target);
            }
            return read_file_range(&path, &self.anchor.root, start, end, budget);
        }

        if matches!(raw_view.as_str(), "content" | "raw") {
            let Some(path) = resolved_path else {
                return AgentResult::error(format!("File not found: '{raw_target}'."));
            };
            if !path.is_file() {
                return missing_file_error(&path, &self.anchor.root, &raw_target);
            }
            return read_file_content(&path, &self.anchor.root, offset, limit, budget);
        }

        if raw_view == "body" && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return read_file_content(path, &self.anchor.root, offset, limit, budget);
                }
                if looks_like_file_path(&unaliased_target) {
                    return missing_file_error(path, &self.anchor.root, &raw_target);
                }
            }
        }

        if raw_view == "skeleton" {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return syntax_skeleton(path, &self.anchor.root, budget);
                }
                if looks_like_file_path(&unaliased_target) {
                    return missing_file_error(path, &self.anchor.root, &raw_target);
                }
            }
        }

        if matches!(raw_view.as_str(), "outline" | "auto") && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if !path.is_file() {
                    if looks_like_file_path(&unaliased_target) {
                        return missing_file_error(path, &self.anchor.root, &raw_target);
                    }
                } else {
                    // For `view="auto"` on short files (<=90 lines & <=4 KB), return full numbered source in 1 shot
                    // instead of forcing a follow-up range read. Explicit `view="outline"` preserves outline semantics.
                    if raw_view == "auto" {
                        if let Ok(meta) = std::fs::metadata(path) {
                            if meta.len() <= 4_096 {
                                if let Ok(txt) = read_cached_text_file(path, &self.anchor.root) {
                                    if txt.lines().count() <= 90 {
                                        return read_file_content(path, &self.anchor.root, offset, limit, budget);
                                    }
                                }
                            }
                        }
                    }
                    let ext = path
                        .extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    let route = route_unit(
                        &self.units,
                        &self.anchor.root,
                        Some(&raw_target),
                        self.active_alias().as_deref(),
                    );
                    if let RouteDecision::Unit(unit) = route {
                        let backend_matches_ext = (unit.kind.is_rust() && ext == "rs")
                            || (unit.kind.is_dotnet() && ext == "cs")
                            || (unit.kind.is_frontend()
                                && matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts" | "html"));
                        if backend_matches_ext
                            && (unit.kind.is_frontend() || self.is_unit_warm(unit).await)
                        {
                            let mut fwd = params.clone();
                            if let Value::Object(ref mut m) = fwd {
                                m.insert("view".to_string(), json!("outline"));
                            }
                            let res = self.call_unit(unit, "read", fwd).await;
                            if !res.is_error() {
                                return res;
                            }
                        }
                    }
                    return syntax_outline(path, &self.anchor.root, offset, limit);
                }
            }
        }

        if let Some(ref path) = resolved_path {
            if !path.is_file() && looks_like_file_path(&unaliased_target) {
                return missing_file_error(path, &self.anchor.root, &raw_target);
            }
        }

        self.forward_with_bare_symbol_fallback("read", params, Some(&raw_target))
            .await
    }

    pub(crate) async fn read_single_for_slice(&self, params: Value) -> AgentResult {
        self.handle_read_single(params).await
    }

    async fn handle_context(&self, ctx_arc: &Arc<WorkspaceContext>, params: Value) -> AgentResult {
        if let Some(base_ref) = parse_changed_context_request(&params) {
            return build_changed_context(ctx_arc, base_ref.as_deref()).await;
        }
        if has_slice_targets(&params) {
            return slice_context(ctx_arc, &params).await;
        }
        build_intent_context(ctx_arc, &params).await
    }

    async fn handle_refactor(&self, params: Value) -> AgentResult {
        let op = str_param(&params, "operation")
            .unwrap_or("")
            .to_ascii_lowercase();
        let target = str_param(&params, "target")
            .or_else(|| first_batch_edit_target(&params))
            .map(ToOwned::to_owned);
        if matches!(
            op.as_str(),
            "rewrite_use_path" | "split_to_dir_mod" | "delete_file" | "move_file"
        ) && target.is_none()
        {
            let rust_units: Vec<&WorkspaceUnit> =
                self.units.iter().filter(|u| u.kind.is_rust()).collect();
            if rust_units.len() == 1 {
                return self.call_unit(rust_units[0], "refactor", params).await;
            }
        }
        let mut res = self
            .forward_with_bare_symbol_fallback("refactor", params, target.as_deref())
            .await;

        // After applying/committing a rename, run a ~5ms ripgrep residual scan for the old identifier
        // so agents immediately know whether comments/strings/uncompiled files still mention it.
        if matches!(op.as_str(), "rename" | "commit") && !res.is_error() {
            let applied = res.status.eq_ignore_ascii_case("applied")
                || res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("mode"))
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.eq_ignore_ascii_case("applied"));
            let old_name = res
                .data
                .as_ref()
                .and_then(|d| d.get("oldName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if applied {
                if let Some(old) = old_name {
                    let anchor = self.anchor.root.clone();
                    let units = self.units.clone();
                    let scan_params = json!({
                        "query": old,
                        "kind": "text",
                        "limit": 15,
                        "arguments": { "wholeWord": true, "ignoreCase": false }
                    });
                    if let Ok(scan_res) = tokio::task::spawn_blocking(move || {
                        run_fast_search(&anchor, &units, &scan_params)
                    })
                    .await
                    {
                        if let Some(Value::Object(ref mut data)) = res.data {
                            let total = scan_res
                                .data
                                .as_ref()
                                .and_then(|d| d.get("total"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            if total == 0 {
                                data.insert(
                                    "residualTextMatches".to_string(),
                                    json!({ "oldName": old, "total": 0 }),
                                );
                            } else {
                                let items = scan_res
                                    .data
                                    .as_ref()
                                    .and_then(|d| d.get("items"))
                                    .cloned()
                                    .unwrap_or_else(|| json!([]));
                                data.insert(
                                    "residualTextMatches".to_string(),
                                    json!({ "oldName": old, "total": total, "items": items }),
                                );
                            }
                        }
                    }
                }
            }
        }
        res
    }

    async fn handle_cleanup(&self, params: Value) -> AgentResult {
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        self.forward_single_tool("cleanup", params, target.as_deref())
            .await
    }

    async fn handle_verify(&self, params: Value) -> AgentResult {
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        let scope = str_param(&params, "scope").map(ToOwned::to_owned);
        let level = str_param(&params, "level").map(str::to_ascii_lowercase);

        if level.as_deref() == Some("cargo") && target.is_none() {
            let rust_units: Vec<&WorkspaceUnit> =
                self.units.iter().filter(|u| u.kind.is_rust()).collect();
            if rust_units.len() == 1 {
                return self.call_unit(rust_units[0], "verify", params).await;
            }
        }
        if matches!(
            level.as_deref(),
            Some("ngc" | "tsc" | "typecheck" | "compiler")
        ) && target.is_none()
        {
            let fe_units: Vec<&WorkspaceUnit> =
                self.units.iter().filter(|u| u.kind.is_frontend()).collect();
            if fe_units.len() == 1 {
                return self.call_unit(fe_units[0], "verify", params).await;
            }
        }

        let batch_first = first_batch_target(&params).map(ToOwned::to_owned);
        let route_hint = target
            .as_deref()
            .or(batch_first.as_deref())
            .or_else(|| {
                scope.as_deref().filter(|s| {
                    !matches!(
                        s.to_ascii_lowercase().as_str(),
                        "file" | "project" | "solution" | "workspace" | "changed" | "files"
                    )
                })
            });

        let semantic_units: Vec<&WorkspaceUnit> = self
            .units
            .iter()
            .filter(|u| u.kind.is_semantic())
            .collect();

        if route_hint.is_none() && self.active_alias().is_none() && semantic_units.len() > 1 {
            let warm_units: Vec<&WorkspaceUnit> = semantic_units
                .iter()
                .copied()
                .filter(|u| self.is_unit_warm_fast(u))
                .collect();
            let targets = if !warm_units.is_empty() {
                warm_units
            } else {
                semantic_units
            };
            let outcomes = self.fanout_units(&targets, "verify", params).await;
            let mut items = Vec::new();
            let mut any_error = false;
            for (alias, res) in outcomes {
                any_error |= res.is_error();
                items.push(json!({
                    "alias": alias,
                    "status": res.status,
                    "summary": res.summary,
                    "result": res.data,
                }));
            }
            let status = if any_error { "error" } else { "ok" };
            return AgentResult {
                status: status.to_string(),
                summary: format!("Verification across {} unit(s).", items.len()),
                data: Some(json!({ "items": items })),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }

        self.forward_single_tool("verify", params, route_hint).await
    }

    async fn handle_build(&self, mut params: Value) -> AgentResult {
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        let action = str_param(&params, "action").map(str::to_ascii_lowercase);

        let mut res = if let Some(unit) =
            self.infer_build_unit(action.as_deref(), target.as_deref(), &params)
        {
            // When `target` is purely the unit alias (e.g. `target="rust"` or `target="mcp-roslyn-server"`)
            // or the workspace Cargo.toml path, strip it before forwarding so backends run the full unit
            // instead of treating the alias or manifest filename as a test filter.
            if let Some(ref raw_t) = target {
                let is_manifest_root = unit.kind.is_rust()
                    && raw_t.to_ascii_lowercase().ends_with("cargo.toml");
                if is_manifest_root
                    || (raw_t.eq_ignore_ascii_case(&unit.alias)
                        && !Self::unit_has_named_subtarget(unit, raw_t))
                {
                    if let Value::Object(ref mut map) = params {
                        map.remove("target");
                    }
                }
            }
            self.call_unit(unit, "build", params).await
        } else {
            self.forward_single_tool("build", params, target.as_deref())
                .await
        };

        // Enrich any persisted artifact (e.g. from C# DotnetRunner) with totalLines + structural TOC.
        if let Some(ref handle) = res.artifact {
            let needs_toc = res
                .data
                .as_ref()
                .map(|d| d.get("logToc").is_none() && d.get("totalLines").is_none())
                .unwrap_or(true);
            if needs_toc {
                if let Some((total_lines, toc)) = inspect_existing_log(handle) {
                    let data = res.data.get_or_insert_with(|| json!({}));
                    if let Value::Object(ref mut map) = data {
                        map.insert("totalLines".to_string(), json!(total_lines));
                        if !toc.is_empty() {
                            map.insert("logToc".to_string(), json!(toc));
                        }
                    }
                }
            }
        }
        res
    }

    /// Infers the intended workspace unit for `build` across multi-unit repos using:
    /// 1. Explicit `<alias>` / `<alias>::...` or target file extension (`.csproj`/`.sln`/`.toml`)
    /// 2. Action-specific ecosystems (`clippy`/`check` -> Rust, `restore`/`build_test` -> .NET, `typecheck`/`ngc`/`lint` -> Frontend)
    /// 3. Crate/project/package name matching (`dxf-service` -> Rust crate, `Semantic.Core` -> .NET project)
    /// 4. Ecosystem-specific build arguments (`lib`, `testTarget`, `filters`, `allTargets` -> Rust; `noRestore`/`noBuild` -> .NET; `tsconfig` -> Frontend)
    fn infer_build_unit(
        &self,
        action: Option<&str>,
        target: Option<&str>,
        params: &Value,
    ) -> Option<&WorkspaceUnit> {
        let rust_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_rust()).collect();
        let dotnet_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_dotnet()).collect();
        let fe_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_frontend()).collect();

        // 1. Explicit alias prefix or target path already handled cleanly by route_unit when unambiguous.
        if let Some(t) = target {
            if let Some((u, _)) = split_known_alias(&self.units, t) {
                return Some(u);
            }
            if let Some(u) = self.units.iter().find(|u| u.alias.eq_ignore_ascii_case(t)) {
                return Some(u);
            }
            let lower = t.to_ascii_lowercase();
            if lower.ends_with(".sln") || lower.ends_with(".slnx") || lower.ends_with(".csproj") {
                if let RouteDecision::Unit(u) = route_unit(&self.units, &self.anchor.root, Some(t), None) {
                    return Some(u);
                }
                if dotnet_units.len() == 1 {
                    return Some(dotnet_units[0]);
                }
            }
            if lower.ends_with("cargo.toml") || lower.ends_with(".rs") {
                if let RouteDecision::Unit(u) = route_unit(&self.units, &self.anchor.root, Some(t), None) {
                    return Some(u);
                }
                if rust_units.len() == 1 {
                    return Some(rust_units[0]);
                }
            }
        }

        // 2. Ecosystem-specific action names.
        if matches!(
            action,
            Some("check" | "clippy" | "clippy_test" | "clippy+test" | "check_test")
        ) && rust_units.len() == 1
        {
            return Some(rust_units[0]);
        }
        if matches!(
            action,
            Some("restore" | "rebuild" | "build_test" | "build+test")
        ) && dotnet_units.len() == 1
        {
            return Some(dotnet_units[0]);
        }
        if matches!(action, Some("typecheck" | "ngc" | "tsc" | "lint")) && fe_units.len() == 1 {
            return Some(fe_units[0]);
        }

        // 3. Bare target matching a Rust crate name or .NET project name.
        if let Some(t) = target {
            if !t.contains('/') && !t.contains('\\') {
                for ru in &rust_units {
                    let crates = rust_backend::cargo::discover_crates_fallback(&ru.root_dir);
                    if crates.iter().any(|c| c.name.eq_ignore_ascii_case(t)) {
                        return Some(ru);
                    }
                }
                for du in &dotnet_units {
                    if du.entry_point
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case(t))
                        || du.referenced_project_dirs.iter().any(|dir| {
                            Path::new(dir)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .is_some_and(|n| n.eq_ignore_ascii_case(t))
                        })
                    {
                        return Some(du);
                    }
                }
            }
        }

        // 4. Ecosystem-specific build arguments (resolves `build(action="test", arguments={lib:true})` etc.).
        let has_arg = |k: &str| {
            params.get(k).is_some()
                || params.get("arguments").and_then(|a| a.get(k)).is_some()
        };
        let has_rust_arg = [
            "lib",
            "testTarget",
            "integrationTest",
            "bin",
            "binTarget",
            "doc",
            "filters",
            "testArgs",
            "extraArgs",
            "targetTriple",
            "triple",
            "exclude",
            "excludes",
            "noFailFast",
            "allTargets",
            "denyWarnings",
            "lintProfile",
            "strict",
        ]
        .iter()
        .any(|k| has_arg(k));
        if has_rust_arg && rust_units.len() == 1 {
            return Some(rust_units[0]);
        }

        let has_dotnet_arg = ["noRestore", "noBuild"].iter().any(|k| has_arg(k));
        if has_dotnet_arg && dotnet_units.len() == 1 {
            return Some(dotnet_units[0]);
        }

        if has_arg("tsconfig") && fe_units.len() == 1 {
            return Some(fe_units[0]);
        }

        // 5. Fallback for generic `test`/`build` in mixed repos with a single primary backend
        //    (e.g. 1 RustWorkspace + 1 Frontend like `rust-dxf` + `cloud`): route to the primary backend
        //    unless the target clearly refers to a frontend file/package.
        if matches!(action, Some("test" | "build")) {
            let looks_frontend_target = target.is_some_and(|t| {
                let lower = t.to_ascii_lowercase();
                lower.ends_with(".ts")
                    || lower.ends_with(".tsx")
                    || lower.ends_with(".html")
                    || lower.ends_with(".json")
                    || lower.contains("package.json")
                    || lower.contains("angular.json")
                    || lower.contains("tsconfig")
            });
            if !looks_frontend_target {
                if rust_units.len() == 1 && dotnet_units.is_empty() {
                    return Some(rust_units[0]);
                }
                if dotnet_units.len() == 1 && rust_units.is_empty() {
                    return Some(dotnet_units[0]);
                }
            }
        }

        None
    }

    fn unit_has_named_subtarget(unit: &WorkspaceUnit, name: &str) -> bool {
        if unit.kind.is_rust() {
            return rust_backend::cargo::discover_crates_fallback(&unit.root_dir)
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(name));
        }
        if unit.kind.is_dotnet() {
            return unit.referenced_project_dirs.iter().any(|dir| {
                Path::new(dir)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(name))
            });
        }
        false
    }

    // ---------------- Routing & Backend Execution ----------------

    async fn forward_with_bare_symbol_fallback(
        &self,
        tool: &str,
        params: Value,
        target: Option<&str>,
    ) -> AgentResult {
        let decision = route_unit(
            &self.units,
            &self.anchor.root,
            target,
            self.active_alias().as_deref(),
        );
        match decision {
            RouteDecision::Unit(unit) => self.call_unit(unit, tool, params).await,
            RouteDecision::OutsideWorkspace(err) => AgentResult::error(err),
            RouteDecision::Ambiguous(err) => {
                if let Some(sym) = target.filter(|t| looks_like_bare_symbol(&self.units, t)) {
                    return self.route_bare_symbol(tool, params, sym).await;
                }
                AgentResult::error(err)
            }
        }
    }

    async fn route_bare_symbol(&self, tool: &str, params: Value, symbol: &str) -> AgentResult {
        let all_semantic: Vec<&WorkspaceUnit> = self
            .units
            .iter()
            .filter(|u| u.kind.is_semantic())
            .collect();
        let has_primary = all_semantic
            .iter()
            .any(|u| matches!(u.kind, WorkspaceUnitKind::Solution | WorkspaceUnitKind::RustWorkspace));
        let semantic_units: Vec<&WorkspaceUnit> = if has_primary {
            all_semantic
                .iter()
                .copied()
                .filter(|u| u.kind != WorkspaceUnitKind::Project)
                .collect()
        } else {
            all_semantic
        };
        if semantic_units.is_empty() {
            return AgentResult::error("No semantic units available.");
        }
        if semantic_units.len() == 1 {
            return self.call_unit(semantic_units[0], tool, params).await;
        }

        let search_params = json!({ "query": symbol, "kind": "symbol", "limit": 20 });
        let outcomes = self
            .fanout_units(&semantic_units, "search", search_params)
            .await;

        let mut matching_units: Vec<(&WorkspaceUnit, Vec<Value>)> = Vec::new();
        let mut near_matches: Vec<(String, Value)> = Vec::new();
        let sym_lower = symbol.to_ascii_lowercase();
        for (alias, res) in outcomes {
            if res.is_error() {
                continue;
            }
            let Some(unit) = semantic_units
                .iter()
                .copied()
                .find(|u| u.alias.eq_ignore_ascii_case(&alias))
            else {
                continue;
            };
            let items_arr = res
                .data
                .as_ref()
                .and_then(|d| d.get("items"))
                .and_then(Value::as_array);
            let mut exact: Vec<Value> = Vec::new();
            if let Some(arr) = items_arr {
                for item in arr {
                    let rank = symbol_match_rank(item, &sym_lower);
                    if rank >= 2 {
                        exact.push(item.clone());
                    } else if near_matches.len() < 8 {
                        near_matches.push((unit.alias.clone(), item.clone()));
                    }
                }
            }
            if !exact.is_empty() {
                matching_units.push((unit, exact));
            }
        }

        if matching_units.len() == 1 {
            return self.call_unit(matching_units[0].0, tool, params).await;
        }
        if matching_units.is_empty() {
            // Dogfooding fix: if exact symbol missed (e.g. `syntax_outline_file` vs `syntax_outline`),
            // try 1 fast prefix/sub-token lookup so the error immediately suggests real candidates!
            if near_matches.is_empty() {
                if let Some(stem) = derive_fuzzy_symbol_stem(symbol) {
                    let stem_outcomes = self
                        .fanout_units(
                            &semantic_units,
                            "search",
                            json!({ "query": stem, "kind": "symbol", "limit": 8 }),
                        )
                        .await;
                    for (alias, res) in stem_outcomes {
                        if res.is_error() {
                            continue;
                        }
                        if let Some(arr) = res
                            .data
                            .as_ref()
                            .and_then(|d| d.get("items"))
                            .and_then(Value::as_array)
                        {
                            for item in arr.iter().take(4) {
                                near_matches.push((alias.clone(), item.clone()));
                                if near_matches.len() >= 6 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let aliases: Vec<&str> = semantic_units.iter().map(|u| u.alias.as_str()).collect();
            if !near_matches.is_empty() {
                let suggestions: Vec<String> = near_matches
                    .iter()
                    .take(5)
                    .map(|(u, it)| {
                        let n = it.get("name").and_then(Value::as_str).unwrap_or("?");
                        let f = it.get("file").and_then(Value::as_str).unwrap_or("");
                        let l = it.get("line").and_then(Value::as_u64).unwrap_or(0);
                        if f.is_empty() {
                            format!("{u}::{n}")
                        } else {
                            format!("{n} ({f}:{l})")
                        }
                    })
                    .collect();
                return AgentResult::error_with_next(
                    format!(
                        "Symbol '{symbol}' was not found across ({}). Did you mean: {}?",
                        aliases.join(", "),
                        suggestions.join(", ")
                    ),
                    vec![format!("search(\"{symbol}\", kind=\"symbol\")")],
                );
            }
            return AgentResult::error_with_next(
                format!(
                    "Symbol '{symbol}' was not found in any semantic unit ({}).",
                    aliases.join(", ")
                ),
                vec![format!("search(\"{symbol}\", kind=\"symbol\")")],
            );
        }

        let candidates: Vec<Value> = matching_units
            .iter()
            .flat_map(|(u, items)| {
                items.iter().take(5).map(|item| {
                    json!({
                        "unit": u.alias,
                        "name": item.get("name"),
                        "id": item.get("id").or_else(|| item.get("handle")),
                        "file": item.get("file"),
                        "line": item.get("line"),
                    })
                })
            })
            .collect();
        AgentResult::error_with_data(
            format!("Symbol '{symbol}' is defined in multiple units; prefix with '<alias>::'."),
            json!({ "candidates": candidates }),
            vec![format!(
                "Pass '<alias>::{symbol}' or a specific symbol handle."
            )],
        )
    }

    async fn forward_single_tool(
        &self,
        tool: &str,
        params: Value,
        route_hint: Option<&str>,
    ) -> AgentResult {
        match route_unit(
            &self.units,
            &self.anchor.root,
            route_hint,
            self.active_alias().as_deref(),
        ) {
            RouteDecision::Unit(unit) => self.call_unit(unit, tool, params).await,
            RouteDecision::OutsideWorkspace(err) | RouteDecision::Ambiguous(err) => {
                AgentResult::error(err)
            }
        }
    }

    async fn call_unit(&self, unit: &WorkspaceUnit, tool: &str, mut params: Value) -> AgentResult {
        strip_alias_in_params(&mut params, &unit.alias);
        self.rebase_target_for_unit(unit, &mut params);

        let key = unit.alias.to_ascii_lowercase();
        let mut res = if let Some(rust_backend) = self.rust_backends.get(&key) {
            rust_backend.handle_tool(tool, params).await
        } else if let Some(dotnet_client) = self.dotnet_clients.get(&key) {
            dotnet_client.call_tool(tool, params).await
        } else if let Some(ts_backend) = self.ts_backends.get(&key) {
            ts_backend.handle_tool(tool, params).await
        } else {
            AgentResult::error(format!(
                "Unit '{}' ({}) has no semantic backend; use fast text/file search or direct file read.",
                unit.alias,
                unit.kind.as_str()
            ))
        };

        if self.semantic_unit_count() > 1 && !res.is_error() {
            if let Some(ref mut data) = res.data {
                prefix_value_ids_in_place(data, &unit.alias);
            }
        }
        res
    }

    async fn fanout_units(
        &self,
        targets: &[&WorkspaceUnit],
        tool: &str,
        params: Value,
    ) -> Vec<(String, AgentResult)> {
        let mut set = JoinSet::new();
        let multi = self.semantic_unit_count() > 1;

        for &unit in targets {
            let alias = unit.alias.clone();
            let key = alias.to_ascii_lowercase();
            let tool_name = tool.to_string();
            let mut unit_params = params.clone();
            strip_alias_in_params(&mut unit_params, &alias);
            self.rebase_target_for_unit(unit, &mut unit_params);

            if let Some(rb) = self.rust_backends.get(&key).cloned() {
                set.spawn(async move {
                    let mut res = rb.handle_tool(&tool_name, unit_params).await;
                    if multi && !res.is_error() {
                        if let Some(ref mut data) = res.data {
                            prefix_value_ids_in_place(data, &alias);
                        }
                    }
                    (alias, res)
                });
            } else if let Some(dc) = self.dotnet_clients.get(&key).cloned() {
                set.spawn(async move {
                    let mut res = dc.call_tool(&tool_name, unit_params).await;
                    if multi && !res.is_error() {
                        if let Some(ref mut data) = res.data {
                            prefix_value_ids_in_place(data, &alias);
                        }
                    }
                    (alias, res)
                });
            } else if let Some(ts) = self.ts_backends.get(&key).cloned() {
                set.spawn(async move {
                    let mut res = ts.handle_tool(&tool_name, unit_params).await;
                    if multi && !res.is_error() {
                        if let Some(ref mut data) = res.data {
                            prefix_value_ids_in_place(data, &alias);
                        }
                    }
                    (alias, res)
                });
            }
        }

        let mut results = Vec::with_capacity(targets.len());
        while let Some(joined) = set.join_next().await {
            if let Ok(pair) = joined {
                results.push(pair);
            }
        }
        let order: HashMap<String, usize> = targets
            .iter()
            .enumerate()
            .map(|(i, u)| (u.alias.to_ascii_lowercase(), i))
            .collect();
        results.sort_by_key(|(alias, _)| {
            order
                .get(&alias.to_ascii_lowercase())
                .copied()
                .unwrap_or(usize::MAX)
        });
        results
    }

    /// Windows case-insensitive rebasing of container-relative targets (`rust/src/main.rs:42`,
    /// `rust/src/main.rs::Foo`, `rs:rust/src/main.rs:42:7:Foo`) to unit-relative paths.
    fn rebase_single_target_str(&self, unit: &WorkspaceUnit, raw: &str) -> Option<String> {
        let alias_prefix = format!("{}::", unit.alias);
        let unaliased = strip_prefix_ascii_ci(raw, &alias_prefix)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw);

        if let Some((rel_path, tail)) = parse_rust_symbol_handle(unaliased) {
            let resolved = resolve_target_path(&self.units, &self.anchor.root, rel_path)?;
            let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
            return Some(format!(
                "rs:{}{tail}",
                rel_to_unit.to_string_lossy().replace('\\', "/")
            ));
        }

        if let Some((rel_path, tail)) = parse_ts_symbol_handle(unaliased) {
            let resolved = resolve_target_path(&self.units, &self.anchor.root, rel_path)?;
            let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
            return Some(format!(
                "ts:{}{tail}",
                rel_to_unit.to_string_lossy().replace('\\', "/")
            ));
        }

        if let Some((file_part, sym_part)) = split_file_symbol(unaliased) {
            let resolved = resolve_target_path(&self.units, &self.anchor.root, file_part)?;
            let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
            return Some(format!(
                "{}::{sym_part}",
                rel_to_unit.to_string_lossy().replace('\\', "/")
            ));
        }

        let (path_part, line_spec) = strip_line_spec(unaliased);
        if !looks_like_file_path(path_part) {
            return (unaliased != raw).then(|| unaliased.to_string());
        }
        let resolved = resolve_target_path(&self.units, &self.anchor.root, path_part)?;
        let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
        let mut rebased = rel_to_unit.to_string_lossy().replace('\\', "/");
        if let Some((start, end)) = line_spec {
            match end {
                Some(e) => rebased.push_str(&format!(":{start}-{e}")),
                None => rebased.push_str(&format!(":{start}")),
            }
        }
        Some(rebased)
    }

    fn rebase_edits_array(&self, unit: &WorkspaceUnit, arr: &mut [Value]) {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if let Some(raw) = obj.get("target").and_then(Value::as_str).map(ToOwned::to_owned) {
                    if let Some(rebased) = self.rebase_single_target_str(unit, &raw) {
                        obj.insert("target".to_string(), Value::String(rebased));
                    }
                }
            }
        }
    }

    fn rebase_target_for_unit(&self, unit: &WorkspaceUnit, params: &mut Value) {
        let Some(map) = params.as_object_mut() else {
            return;
        };
        if let Some(Value::Array(ref mut arr)) = map.get_mut("targets") {
            for item in arr.iter_mut() {
                if let Value::String(s) = item {
                    if let Some(rebased) = self.rebase_single_target_str(unit, s) {
                        *s = rebased;
                    }
                }
            }
        }
        if let Some(Value::Array(ref mut arr)) = map.get_mut("edits") {
            self.rebase_edits_array(unit, arr);
        }
        if let Some(Value::Object(ref mut args_map)) = map.get_mut("arguments") {
            if let Some(Value::Array(ref mut arr)) = args_map.get_mut("edits") {
                self.rebase_edits_array(unit, arr);
            }
            for path_key_name in ["to", "destination", "newPath"] {
                if let Some(raw_to) = args_map
                    .get(path_key_name)
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                {
                    if let Some(rebased) = self.rebase_single_target_str(unit, &raw_to) {
                        args_map.insert(path_key_name.to_string(), Value::String(rebased));
                    }
                }
            }
        }
        let Some(raw) = map.get("target").and_then(Value::as_str).map(ToOwned::to_owned) else {
            return;
        };
        if let Some(rebased) = self.rebase_single_target_str(unit, &raw) {
            map.insert("target".to_string(), Value::String(rebased));
        }
    }
}

// ---------------- Helpers ----------------

struct ResolvedCall {
    ctx: OwnedInFlightGuard,
    params: Value,
    rebound: bool,
    evicted: Vec<Arc<WorkspaceContext>>,
}

fn parse_read_explicit_range(
    params: &Value,
    units: &[WorkspaceUnit],
    raw_target: &str,
    raw_view: &str,
) -> Result<Option<(usize, Option<usize>)>, String> {
    let top_start = params
        .get("startLine")
        .or_else(|| params.get("arguments").and_then(|a| a.get("startLine")))
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let top_end = params
        .get("endLine")
        .or_else(|| params.get("arguments").and_then(|a| a.get("endLine")))
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    if let Some(s) = top_start {
        if s == 0 {
            return Err("Invalid startLine '0': line numbers are 1-based (>= 1).".to_string());
        }
        if let Some(e) = top_end {
            if e == 0 || e < s {
                return Err(format!(
                    "Invalid line range {s}-{e}: endLine must be >= startLine and >= 1."
                ));
            }
        }
        return Ok(Some((s, top_end)));
    }

    match parse_line_range_checked(raw_view) {
        LineSpecParse::Invalid(msg) => return Err(msg),
        LineSpecParse::Valid(s, e) => return Ok(Some((s, e))),
        LineSpecParse::None => {}
    }

    let unaliased = match split_known_alias(units, raw_target) {
        Some((_, rest)) => rest,
        None => raw_target,
    };
    if !crate::routing::is_symbol_target(unaliased) {
        match parse_target_line_spec(unaliased) {
            (_, LineSpecParse::Invalid(msg)) => return Err(msg),
            (_, LineSpecParse::Valid(s, Some(e))) => return Ok(Some((s, Some(e)))),
            (_, LineSpecParse::Valid(s, None)) if matches!(raw_view, "range" | "lines") => {
                return Ok(Some((s, None)));
            }
            _ => {}
        }
    }

    if matches!(raw_view, "range" | "lines") {
        return Ok(Some((1, None)));
    }

    Ok(None)
}

fn extract_search_path_hint(units: &[WorkspaceUnit], params: &Value) -> Option<String> {
    if let Some(scope) = str_param(params, "scope") {
        if !units.iter().any(|u| u.alias.eq_ignore_ascii_case(scope))
            && split_known_alias(units, scope).is_none()
            && (scope.contains('/') || scope.contains('\\') || Path::new(scope).is_absolute())
        {
            return Some(scope.to_string());
        }
    }
    if let Some(p) = params
        .get("arguments")
        .and_then(|a| a.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if p.contains('/') || p.contains('\\') || Path::new(p).is_absolute() {
            return Some(p.to_string());
        }
    }
    None
}

fn strip_glob_tail(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.contains('*') || seg.contains('?') {
            break;
        }
        parts.push(seg);
    }
    parts.join("/")
}

/// Walks parents of `abs_path` up toward `primary_root` (exclusive) looking for a nested `.git` boundary.
fn find_nested_git_boundary(primary_root: &Path, abs_path: &Path) -> Option<PathBuf> {
    let primary_key = canonical_windows_key(primary_root);
    let mut cur = if abs_path.is_dir() {
        abs_path.to_path_buf()
    } else {
        abs_path.parent()?.to_path_buf()
    };

    loop {
        let cur_key = canonical_windows_key(&cur);
        if cur_key == primary_key || !is_path_within(primary_root, &cur) {
            return None;
        }
        if has_git_marker(&cur) {
            return Some(cur);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
}

fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..16 {
        if cur.is_dir() {
            return Some(cur);
        }
        if cur.is_file() {
            return cur.parent().map(Path::to_path_buf);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
    None
}

/// Rebases `target`, `scope`, and `arguments.path` from `old_root` into `new_root` after dynamic context rebinding.
fn rebase_params_for_context(tool: &str, old_root: &Path, new_root: &Path, params: &mut Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };

    if tool == "search" {
        if let Some(scope) = map.get("scope").and_then(Value::as_str).map(ToOwned::to_owned) {
            if let Some(rebased) = rebase_dir_or_glob(old_root, new_root, &scope) {
                if rebased.is_empty() || rebased == "**" {
                    map.remove("scope");
                } else {
                    map.insert("scope".to_string(), Value::String(rebased));
                }
            }
        }
        if let Some(Value::Object(ref mut args)) = map.get_mut("arguments") {
            if let Some(p) = args.get("path").and_then(Value::as_str).map(ToOwned::to_owned) {
                if let Some(rebased) = rebase_dir_or_glob(old_root, new_root, &p) {
                    if rebased.is_empty() || rebased == "**" {
                        args.remove("path");
                    } else {
                        args.insert("path".to_string(), Value::String(rebased));
                    }
                }
            }
        }
        return;
    }

    if let Some(Value::Array(ref mut arr)) = map.get_mut("targets") {
        for item in arr.iter_mut() {
            if let Value::String(raw) = item {
                if let Some((rel, tail)) = parse_rust_symbol_handle(raw) {
                    if let Some(rebased) = rebase_plain_path(old_root, new_root, rel) {
                        *raw = format!("rs:{rebased}{tail}");
                    }
                    continue;
                }
                if let Some((file_part, sym_part)) = split_file_symbol(raw) {
                    if let Some(rebased) = rebase_plain_path(old_root, new_root, file_part) {
                        *raw = format!("{rebased}::{sym_part}");
                    }
                    continue;
                }
                let (path_part, line_spec) = strip_line_spec(raw);
                if let Some(mut rebased) = rebase_plain_path(old_root, new_root, path_part) {
                    if let Some((s, e)) = line_spec {
                        match e {
                            Some(end) => rebased.push_str(&format!(":{s}-{end}")),
                            None => rebased.push_str(&format!(":{s}")),
                        }
                    }
                    *raw = rebased;
                }
            }
        }
    }

    if let Some(raw) = map.get("target").and_then(Value::as_str).map(ToOwned::to_owned) {
        if let Some((rel, tail)) = parse_rust_symbol_handle(&raw) {
            if let Some(rebased) = rebase_plain_path(old_root, new_root, rel) {
                map.insert("target".to_string(), Value::String(format!("rs:{rebased}{tail}")));
            }
            return;
        }
        if let Some((file_part, sym_part)) = split_file_symbol(&raw) {
            if let Some(rebased) = rebase_plain_path(old_root, new_root, file_part) {
                map.insert("target".to_string(), Value::String(format!("{rebased}::{sym_part}")));
            }
            return;
        }
        let (path_part, line_spec) = strip_line_spec(&raw);
        if let Some(mut rebased) = rebase_plain_path(old_root, new_root, path_part) {
            if let Some((s, e)) = line_spec {
                match e {
                    Some(end) => rebased.push_str(&format!(":{s}-{end}")),
                    None => rebased.push_str(&format!(":{s}")),
                }
            }
            map.insert("target".to_string(), Value::String(rebased));
        }
    }
}

fn rebase_plain_path(old_root: &Path, new_root: &Path, raw: &str) -> Option<String> {
    let norm_slashes = raw.replace('\\', "/");
    let p = Path::new(&norm_slashes);
    let abs = if p.is_absolute() {
        lexical_normalize(p)
    } else {
        lexical_normalize(&old_root.join(p))
    };
    let rel = strip_prefix_ci_path(new_root, &abs)?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn rebase_dir_or_glob(old_root: &Path, new_root: &Path, raw: &str) -> Option<String> {
    let norm = raw.replace('\\', "/");
    let base = strip_glob_tail(&norm);
    let tail = norm
        .strip_prefix(&base)
        .unwrap_or("")
        .trim_start_matches('/');
    let rebased_base = rebase_plain_path(old_root, new_root, &base)?;
    if rebased_base.is_empty() {
        Some(tail.to_string())
    } else if tail.is_empty() {
        Some(rebased_base)
    } else {
        Some(format!("{rebased_base}/{tail}"))
    }
}

fn tag_rebound_root(res: &mut AgentResult, root: &Path) {
    let root_str = root.to_string_lossy().to_string();
    match res.data {
        Some(Value::Object(ref mut map)) => {
            map.entry("workspaceRoot".to_string())
                .or_insert_with(|| Value::String(root_str));
        }
        None if !res.is_error() => {
            res.data = Some(json!({ "workspaceRoot": root_str }));
        }
        _ => {}
    }
}

fn extract_candidate_alias(tool: &str, params: &Value) -> Option<String> {
    let probe = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        let cut = trimmed.find("::")?;
        let prefix = trimmed[..cut].trim();
        if prefix.is_empty()
            || prefix.contains('/')
            || prefix.contains('\\')
            || prefix.contains('.')
            || prefix.eq_ignore_ascii_case("crate")
            || prefix.eq_ignore_ascii_case("self")
            || prefix.eq_ignore_ascii_case("super")
            || prefix.eq_ignore_ascii_case("std")
            || prefix.eq_ignore_ascii_case("core")
            || prefix.eq_ignore_ascii_case("alloc")
        {
            return None;
        }
        Some(prefix.to_string())
    };

    if tool == "search" {
        if let Some(scope) = str_param(params, "scope") {
            if let Some(alias) = probe(scope) {
                return Some(alias);
            }
            if !scope.contains('/') && !scope.contains('\\') && !scope.contains('.') {
                return Some(scope.to_string());
            }
        }
        if let Some(q) = str_param(params, "query") {
            return probe(q);
        }
        return None;
    }

    if let Some(target) = str_param(params, "target") {
        if let Some(alias) = probe(target) {
            return Some(alias);
        }
    }
    if let Some(scope) = str_param(params, "scope") {
        if let Some(alias) = probe(scope) {
            return Some(alias);
        }
        if !scope.contains('/') && !scope.contains('\\') && !scope.contains('.') {
            return Some(scope.to_string());
        }
    }
    None
}

fn has_batch_targets(params: &Value) -> bool {
    params.get("targets").is_some_and(Value::is_array)
        || params.get("target").is_some_and(Value::is_array)
}

fn first_batch_target(params: &Value) -> Option<&str> {
    params
        .get("targets")
        .or_else(|| params.get("target"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find_map(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_batch_edit_target(params: &Value) -> Option<&str> {
    params
        .get("edits")
        .or_else(|| params.get("arguments").and_then(|a| a.get("edits")))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| item.get("target").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_batch_targets(params: &Value) -> Option<Vec<String>> {
    let arr = params
        .get("targets")
        .and_then(Value::as_array)
        .or_else(|| params.get("target").and_then(Value::as_array))?;
    let list: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    Some(list)
}

fn extract_batch_queries(params: &Value) -> Option<Vec<String>> {
    let arr = params
        .get("queries")
        .or_else(|| params.get("arguments").and_then(|a| a.get("queries")))
        .and_then(Value::as_array)?;
    let list: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

fn dispatch_build_log_read(raw_target: &str, params: &Value) -> AgentResult {
    let start_line = params
        .get("startLine")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let end_line = params
        .get("endLine")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let query = params
        .get("query")
        .or_else(|| params.get("arguments").and_then(|a| a.get("query")))
        .and_then(Value::as_str);
    let context_lines = params
        .get("contextLines")
        .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(10))
        .unwrap_or(3);
    let budget = params.get("budget").and_then(Value::as_u64).map(|n| n as usize);
    read_build_log(raw_target, start_line, end_line, query, context_lines, budget)
}

fn dispatch_build_log_search(scope: &str, params: &Value) -> AgentResult {
    let query = str_param(params, "query").unwrap_or("");
    let kind = str_param(params, "kind")
        .unwrap_or("text")
        .to_ascii_lowercase();
    let is_regex = kind == "regex";
    let context_lines = params
        .get("contextLines")
        .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(10))
        .unwrap_or(2);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(30);
    let offset = params
        .get("offset")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    search_build_log(scope, query, is_regex, context_lines, limit, offset)
}

fn clip_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        text.to_string()
    } else {
        let mut out = lines[..max_lines].join("\n");
        out.push_str(&format!("\n... (+{} lines)", lines.len() - max_lines));
        out
    }
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn symbol_match_rank(item: &Value, query_lower: &str) -> u8 {
    let Some(name) = item.get("name").and_then(Value::as_str) else {
        return 0;
    };
    let lower = name.to_ascii_lowercase();
    let no_params = lower.split('(').next().unwrap_or(&lower).trim();
    let short = no_params
        .rsplit("::")
        .next()
        .and_then(|s| s.rsplit('.').next())
        .unwrap_or(no_params);
    if lower == query_lower
        || no_params == query_lower
        || short == query_lower
        || no_params.ends_with(&format!(".{query_lower}"))
        || no_params.ends_with(&format!("::{query_lower}"))
    {
        3
    } else if short.starts_with(query_lower) || no_params.starts_with(query_lower) {
        2
    } else if lower.contains(query_lower) {
        1
    } else {
        0
    }
}

/// Derives a shorter stem for fuzzy "Did you mean" recovery when an exact bare symbol misses
/// (e.g. `syntax_outline_file` -> `syntax_outline`, `OrderCardServiceImpl` -> `OrderCardService`).
fn derive_fuzzy_symbol_stem(symbol: &str) -> Option<String> {
    let clean = symbol.trim();
    if let Some((prefix, _)) = clean.rsplit_once('_') {
        if prefix.len() >= 4 {
            return Some(prefix.to_string());
        }
    }
    if let Some((prefix, _)) = clean.rsplit_once('.') {
        if prefix.len() >= 4 {
            return Some(prefix.to_string());
        }
    }
    // CamelCase drop last word (e.g. `OrderCardServiceImpl` -> `OrderCardService`)
    let mut last_upper: Option<usize> = None;
    for (idx, ch) in clean.char_indices().skip(1) {
        if ch.is_uppercase() {
            last_upper = Some(idx);
        }
    }
    if let Some(pos) = last_upper {
        if pos >= 4 {
            return Some(clean[..pos].to_string());
        }
    }
    None
}
