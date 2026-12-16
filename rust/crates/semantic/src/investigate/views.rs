use std::collections::HashMap;
use std::path::Path;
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
}

static WORKSPACE_INDEX_CACHE: OnceLock<RwLock<HashMap<String, Arc<Mutex<CachedWorkspace>>>>> =
    OnceLock::new();

/// Returns `true` when `view` is one of the hub-synthesized investigation views.
pub fn is_investigation_view(view: &str) -> bool {
    matches!(view, "connect" | "shape" | "compare" | "timeline")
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

    tokio::task::spawn_blocking(move || {
        let mut guard = entry.lock().unwrap_or_else(|e| e.into_inner());
        let idx_t0 = Instant::now();
        let stats = guard.index.refresh_checked(&root_buf)?;
        let index_ms = idx_t0.elapsed().as_millis() as u64;
        let out = f(&guard.index);
        Ok((out, stats, index_ms))
    })
    .await
    .map_err(|err| format!("Investigation worker task failed: {err}"))?
}

pub(super) async fn load_workspace_graph(
    root: &Path,
) -> Result<LoadedWorkspaceGraph, String> {
    let entry = get_or_create_workspace_entry(root);
    let root_buf = root.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let mut guard = entry.lock().unwrap_or_else(|e| e.into_inner());
        let idx_t0 = Instant::now();
        let stats = guard.index.refresh_checked(&root_buf)?;
        let index_ms = idx_t0.elapsed().as_millis() as u64;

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

fn get_or_create_workspace_entry(root: &Path) -> Arc<Mutex<CachedWorkspace>> {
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
                Arc::new(Mutex::new(CachedWorkspace {
                    index: FactIndex::new(),
                    graph: None,
                }))
            }),
    )
}
