use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use crate::types::{canonical_windows_key, AgentResult, AgentResultExt};

const MAX_CACHE_ENTRIES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    session_id: String,
    workspace_key: String,
    target: String,
    view: String,
    slice_sig: String,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    file_path: PathBuf,
    rel_file: String,
    mtime_ns: u128,
    file_len: u64,
    content_hash: u64,
    summary: String,
    ws_epoch: u64,
    last_used: u64,
}

/// Extracted per-call dedup controls removed before forwarding params to backends.
#[derive(Debug, Clone)]
pub struct DedupRequest {
    pub enabled: bool,
    pub session_id: String,
    pub force: bool,
    pub workspace_key: String,
    pub target: String,
    pub view: String,
    pub slice_sig: String,
}

/// Disk-mtime + mutation-epoch validated working-set deduplication cache for MCP `read` calls.
/// Enabled by default per MCP server process (opt out with `dedup: false`, `force: true`,
/// or `SEMANTIC_SESSION_DEDUP=0`), while `session` isolates parallel subagents cleanly.
#[derive(Clone)]
pub struct SessionWorkingSet {
    entries: Arc<RwLock<HashMap<CacheKey, CacheEntry>>>,
    workspace_epochs: Arc<RwLock<HashMap<String, u64>>>,
    seq: Arc<AtomicU64>,
}

impl Default for SessionWorkingSet {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionWorkingSet {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            workspace_epochs: Arc::new(RwLock::new(HashMap::new())),
            seq: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Extracts dedup flags (`session`, `dedup`, `force`) from `arguments` and builds a `DedupRequest`
    /// if the call is a cacheable single-target `read`.
    pub fn parse_read_request(
        tool: &str,
        arguments: &mut Value,
        default_workspace: &Path,
    ) -> Option<DedupRequest> {
        let map = arguments.as_object_mut()?;
        if !tool.eq_ignore_ascii_case("read") {
            return None;
        }
        // Batch reads (`targets: [...]`) perform per-target dedup inside `handle_read_batch`,
        // so leave `session`/`dedup`/`force` intact for the batch handler!
        if map.contains_key("targets") {
            return None;
        }

        let explicit_session = map
            .remove("session")
            .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
            .filter(|s| !s.is_empty());
        let explicit_dedup = map.remove("dedup").and_then(|v| v.as_bool());
        let force = map
            .remove("force")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let target = map
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();

        // Enabled by default for the MCP session; opt out with `dedup: false`, `force: true`,
        // or `SEMANTIC_SESSION_DEDUP=0|false|off`.
        let env_disabled = std::env::var("SEMANTIC_SESSION_DEDUP")
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
            .unwrap_or(false);
        let enabled = match explicit_dedup {
            Some(b) => b,
            None => !env_disabled || explicit_session.is_some(),
        };
        if !enabled {
            return None;
        }

        let view = map
            .get("view")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        if !is_cacheable_view(&view) {
            return None;
        }

        let ws_raw = map
            .get("workspace")
            .or_else(|| map.get("root"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let ws_key = match ws_raw {
            Some(ws) => canonical_windows_key(Path::new(ws)),
            None => canonical_windows_key(default_workspace),
        };

        let start = map
            .get("startLine")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let end = map
            .get("endLine")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let offset = map
            .get("offset")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let limit = map
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let budget = map
            .get("budget")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let slice_sig = format!("{start}:{end}:{offset}:{limit}:{budget}");

        Some(DedupRequest {
            enabled: true,
            session_id: explicit_session.unwrap_or_else(|| "default".to_string()),
            force,
            workspace_key: ws_key,
            target: target.to_ascii_lowercase(),
            view,
            slice_sig,
        })
    }

    /// Builds a `DedupRequest` for one target inside a batch `read(targets=[...])` call.
    pub fn build_batch_item_request(
        target: &str,
        base_params: &Value,
        default_workspace: &Path,
    ) -> Option<DedupRequest> {
        let mut synthetic = base_params.clone();
        if let Value::Object(ref mut map) = synthetic {
            map.remove("targets");
            map.insert("target".to_string(), Value::String(target.to_string()));
        }
        Self::parse_read_request("read", &mut synthetic, default_workspace)
    }

    /// Checks whether the requested read is already in the working set AND unchanged on disk.
    pub fn try_hit(&self, req: &DedupRequest) -> Option<AgentResult> {
        if !req.enabled || req.force {
            return None;
        }
        let key = CacheKey {
            session_id: req.session_id.clone(),
            workspace_key: req.workspace_key.clone(),
            target: req.target.clone(),
            view: req.view.clone(),
            slice_sig: req.slice_sig.clone(),
        };
        let current_epoch = self.workspace_epoch(&req.workspace_key);
        let entry = {
            let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&key)?.clone()
        };

        if entry.ws_epoch != current_epoch {
            return None;
        }

        // Fast disk metadata verification (<0.05ms): any modification invalidates immediately!
        let (mtime_ns, file_len) = file_stamp(&entry.file_path)?;
        if mtime_ns != entry.mtime_ns || file_len != entry.file_len {
            return None;
        }

        let tick = self.seq.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.entries.write() {
            if let Some(e) = guard.get_mut(&key) {
                e.last_used = tick;
            }
        }

        let hash_hex = format!("{:08x}", (entry.content_hash & 0xffff_ffff) as u32);
        Some(AgentResult::ok(
            format!(
                "Unchanged since earlier read ({}; hash={hash_hex}); pass force=true to re-read.",
                entry.summary
            ),
            json!({
                "dedup": true,
                "unchanged": true,
                "file": entry.rel_file,
                "hash": hash_hex,
                "session": req.session_id,
            }),
        ))
    }

    /// Records a successful read response in the working set if backed by a real disk file.
    pub fn record_read(&self, req: &DedupRequest, result: &AgentResult, default_workspace: &Path) {
        if !req.enabled || result.is_error() || result.degraded {
            return;
        }
        let Some(data) = result.data.as_ref() else {
            return;
        };
        if data.get("dedup").and_then(Value::as_bool) == Some(true) {
            return;
        }

        let Some(rel_file) = extract_result_file(data) else {
            return;
        };
        let ws_root = data
            .get("workspaceRoot")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_else(|| default_workspace.to_path_buf());
        let candidate = Path::new(&rel_file);
        let full_path = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            ws_root.join(rel_file.replace('\\', "/"))
        };
        let Some((mtime_ns, file_len)) = file_stamp(&full_path) else {
            return;
        };

        let content_hash = fnv1a64(result.summary.as_bytes(), data.to_string().as_bytes());
        let ws_epoch = self.workspace_epoch(&req.workspace_key);
        let tick = self.seq.fetch_add(1, Ordering::Relaxed);
        let key = CacheKey {
            session_id: req.session_id.clone(),
            workspace_key: req.workspace_key.clone(),
            target: req.target.clone(),
            view: req.view.clone(),
            slice_sig: req.slice_sig.clone(),
        };

        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            key,
            CacheEntry {
                file_path: full_path,
                rel_file,
                mtime_ns,
                file_len,
                content_hash,
                summary: result.summary.clone(),
                ws_epoch,
                last_used: tick,
            },
        );
        if guard.len() > MAX_CACHE_ENTRIES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
    }

    /// Bumps the invalidation epoch for a workspace after a mutating tool (`refactor`, `cleanup`).
    pub fn invalidate_workspace(&self, workspace_root: &Path) {
        let key = canonical_windows_key(workspace_root);
        let mut guard = self
            .workspace_epochs
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    fn workspace_epoch(&self, workspace_key: &str) -> u64 {
        self.workspace_epochs
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(workspace_key)
            .copied()
            .unwrap_or(0)
    }
}

fn is_cacheable_view(view: &str) -> bool {
    matches!(
        view,
        "auto" | "body" | "range" | "lines" | "content" | "raw" | "outline" | "skeleton" | "signature"
    )
}

fn extract_result_file(data: &Value) -> Option<String> {
    data.get("path")
        .or_else(|| data.get("file"))
        .or_else(|| data.get("filePath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((mtime_ns, meta.len()))
}

fn fnv1a64(a: &[u8], b: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in a.iter().chain(b.iter()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
