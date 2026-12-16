use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use serde_json::Value;

use crate::hub::WorkspaceContext;
use crate::types::{canonical_windows_key, AgentResult};

use super::graph::ConnectGraph;
use super::model::IndexStats;
use super::FactIndex;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct LoadTimings {
    pub index_ms: u64,
    pub graph_build_ms: u64,
    pub graph_cached: bool,
}

pub(super) struct LoadedWorkspaceGraph {
    pub graph: Arc<ConnectGraph>,
    pub stats: IndexStats,
    pub timings: LoadTimings,
}

struct CachedWorkspace {
    index: FactIndex,
    graph: Option<Arc<ConnectGraph>>,
    refreshed: bool,
    refresh_count: u64,
}

struct WorkspaceIndexEntry {
    state: Mutex<CachedWorkspace>,
    building: AtomicBool,
    ready: AtomicBool,
}

struct BuildingGuard<'a>(&'a AtomicBool);

impl Drop for BuildingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

static WORKSPACE_INDEX_CACHE: OnceLock<RwLock<HashMap<String, Arc<WorkspaceIndexEntry>>>> =
    OnceLock::new();

tokio::task_local! {
    static REUSED_INDEX_ROOT: String;
}

/// Returns `true` when `view` is one of the hub-synthesized investigation views.
pub fn is_investigation_view(view: &str) -> bool {
    matches!(view, "connect" | "shape" | "compare" | "timeline")
}

/// Performs one incremental `FactIndex` refresh for `root` before running a batch of views.
pub async fn refresh_workspace_index(root: &Path) -> Result<IndexStats, String> {
    let entry = get_or_create_workspace_entry(root);
    let root_buf = root.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let (stats, _) = ensure_workspace_refreshed(&mut guard, &root_buf, false)?;
        entry.ready.store(true, Ordering::Release);
        Ok(stats)
    })
    .await
    .map_err(|err| format!("Investigation worker task failed: {err}"))?
}

/// Starts a non-blocking single-flight background `FactIndex` build for `root` if none is cached
/// or in progress. Logs failures to stderr and never blocks the calling request.
pub(crate) fn schedule_background_fact_index_warmup(root: &Path) {
    let entry = get_or_create_workspace_entry(root);
    if entry.ready.load(Ordering::Acquire) || entry.state.try_lock().is_err() {
        return;
    }
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if entry
        .building
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let root_buf = root.to_path_buf();
    rt.spawn_blocking(move || {
        let _building_guard = BuildingGuard(&entry.building);
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.refreshed {
            entry.ready.store(true, Ordering::Release);
            return;
        }
        match ensure_workspace_refreshed(&mut guard, &root_buf, false) {
            Ok(_) => {
                entry.ready.store(true, Ordering::Release);
            }
            Err(err) => {
                eprintln!(
                    "[semantic] background fact index warm-up failed for '{}': {err}",
                    root_buf.display()
                );
            }
        }
    });
}

/// Runs `fut` in a task-local scope that reuses the already-refreshed `FactIndex` for `root`.
pub async fn with_reused_index<F>(root: &Path, fut: F) -> F::Output
where
    F: Future,
{
    let key = canonical_windows_key(root);
    REUSED_INDEX_ROOT.scope(key, fut).await
}

/// Dispatches an investigation `read` view against the per-workspace cached `FactIndex`.
pub async fn run(view: &str, params: &Value, ctx: &WorkspaceContext) -> AgentResult {
    match view {
        "connect" => super::connect::run_connect(params, ctx).await,
        "shape" => super::shape::run_shape(params, ctx).await,
        "compare" => super::compare::run_compare(params, ctx).await,
        "timeline" => super::timeline::run_timeline(params, ctx).await,
        other => AgentResult::error(format!("Unknown investigation view '{other}'.")),
    }
}

#[doc(hidden)]
pub fn index_refresh_count(root: &Path) -> u64 {
    let key = canonical_windows_key(root);
    let map_lock = WORKSPACE_INDEX_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    let read = map_lock.read().unwrap_or_else(|e| e.into_inner());
    read.get(&key)
        .map(|entry| entry.state.lock().unwrap_or_else(|e| e.into_inner()).refresh_count)
        .unwrap_or(0)
}

pub(super) async fn with_workspace_index<T, F>(
    root: &Path,
    f: F,
) -> Result<(T, IndexStats, u64), String>
where
    T: Send + 'static,
    F: FnOnce(&FactIndex) -> T + Send + 'static,
{
    let entry = get_or_create_workspace_entry(root);
    let root_buf = root.to_path_buf();
    let reuse_cached = is_reused_index_for(&root_buf);

    tokio::task::spawn_blocking(move || {
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let (stats, index_ms) = ensure_workspace_refreshed(&mut guard, &root_buf, reuse_cached)?;
        entry.ready.store(true, Ordering::Release);
        let out = f(&guard.index);
        Ok((out, stats, index_ms))
    })
    .await
    .map_err(|err| format!("Investigation worker task failed: {err}"))?
}

/// Reads from the cached workspace `FactIndex` without building or refreshing it if absent.
pub(crate) fn try_inspect_cached_index<T, F>(root: &Path, f: F) -> Option<T>
where
    F: FnOnce(&FactIndex) -> T,
{
    let key = canonical_windows_key(root);
    let map_lock = WORKSPACE_INDEX_CACHE.get()?;
    let entry = {
        let read = map_lock.read().unwrap_or_else(|e| e.into_inner());
        Arc::clone(read.get(&key)?)
    };
    if !entry.ready.load(Ordering::Acquire) {
        return None;
    }
    let guard = entry.state.try_lock().ok()?;
    if !guard.refreshed {
        return None;
    }
    Some(f(&guard.index))
}

pub(super) async fn inspect_cached_index<T, F>(root: &Path, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&FactIndex) -> T + Send + 'static,
{
    let entry = get_or_create_workspace_entry(root);
    let root_buf = root.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.refreshed {
            let _ = ensure_workspace_refreshed(&mut guard, &root_buf, false)?;
            entry.ready.store(true, Ordering::Release);
        }
        Ok(f(&guard.index))
    })
    .await
    .map_err(|err| format!("Investigation worker task failed: {err}"))?
}

pub(super) async fn load_workspace_graph(
    root: &Path,
) -> Result<LoadedWorkspaceGraph, String> {
    let entry = get_or_create_workspace_entry(root);
    let root_buf = root.to_path_buf();
    let reuse_cached = is_reused_index_for(&root_buf);

    tokio::task::spawn_blocking(move || {
        let mut guard = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        let (stats, index_ms) = ensure_workspace_refreshed(&mut guard, &root_buf, reuse_cached)?;
        entry.ready.store(true, Ordering::Release);

        let gen = guard.index.generation();
        let mut graph_cached = true;
        let mut graph_build_ms = 0u64;
        let graph = match guard.graph.as_ref() {
            Some(existing) if existing.generation == gen => Arc::clone(existing),
            _ => {
                graph_cached = false;
                let g_t0 = Instant::now();
                let built = Arc::new(ConnectGraph::build(&guard.index));
                graph_build_ms = g_t0.elapsed().as_millis() as u64;
                guard.graph = Some(Arc::clone(&built));
                built
            }
        };
        Ok(LoadedWorkspaceGraph {
            graph,
            stats,
            timings: LoadTimings {
                index_ms,
                graph_build_ms,
                graph_cached,
            },
        })
    })
    .await
    .map_err(|err| format!("Investigation worker task failed: {err}"))?
}

fn is_reused_index_for(root: &Path) -> bool {
    let key = canonical_windows_key(root);
    REUSED_INDEX_ROOT
        .try_with(|active| active == &key)
        .unwrap_or(false)
}

fn ensure_workspace_refreshed(
    guard: &mut CachedWorkspace,
    root: &Path,
    reuse_cached: bool,
) -> Result<(IndexStats, u64), String> {
    if reuse_cached && guard.refreshed {
        return Ok((guard.index.stats().clone(), 0));
    }
    let idx_t0 = Instant::now();
    let stats = guard.index.refresh_checked(root)?;
    guard.refreshed = true;
    guard.refresh_count = guard.refresh_count.saturating_add(1);
    Ok((stats, idx_t0.elapsed().as_millis() as u64))
}

fn get_or_create_workspace_entry(root: &Path) -> Arc<WorkspaceIndexEntry> {
    let key = canonical_windows_key(root);
    let map_lock = WORKSPACE_INDEX_CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    {
        let read = map_lock.read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = read.get(&key) {
            return Arc::clone(entry);
        }
    }
    let mut write = map_lock.write().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        write
            .entry(key)
            .or_insert_with(|| {
                Arc::new(WorkspaceIndexEntry {
                    state: Mutex::new(CachedWorkspace {
                        index: FactIndex::new(),
                        graph: None,
                        refreshed: false,
                        refresh_count: 0,
                    }),
                    building: AtomicBool::new(false),
                    ready: AtomicBool::new(false),
                })
            }),
    )
}
