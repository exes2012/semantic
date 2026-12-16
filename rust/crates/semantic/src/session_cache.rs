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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileGuidanceKey {
    session_id: String,
    workspace_key: String,
    rel_file: String,
}

#[derive(Debug, Clone, Copy)]
struct FileGuidanceEntry {
    raw_reads: u32,
    seen: bool,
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
    guidance_files: Arc<RwLock<HashMap<FileGuidanceKey, FileGuidanceEntry>>>,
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
            guidance_files: Arc::new(RwLock::new(HashMap::new())),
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
        if !tool.eq_ignore_ascii_case("read") {
            return None;
        }
        let exclude_tests = crate::compact_read::parse_exclude_tests_flag(arguments);
        let map = arguments.as_object_mut()?;
        // Batch reads (`targets: [...]` or array `target: [...]`) perform per-target dedup
        // inside `handle_read_batch`, so leave `session`/`dedup`/`force` intact for the batch handler!
        if map.contains_key("targets") || map.get("target").is_some_and(Value::is_array) {
            return None;
        }

        let target = map
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();

        if crate::investigate::artifact::is_investigation_artifact_target(&target) {
            return None;
        }

        let explicit_session = map
            .remove("session")
            .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
            .filter(|s| !s.is_empty());
        let explicit_dedup = map.remove("dedup").and_then(|v| value_as_bool(&v));
        let force = map
            .remove("force")
            .is_some_and(|v| value_as_bool(&v) == Some(true));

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

        // Precedence mirrors `hub/read_ops.rs::handle_read_single` (`str_param`) and backends
        // (`rust-backend/src/reads.rs::handle_read`, `ts-backend/src/reads.rs::handle_read`,
        // `RpcDispatcher.cs::BuildReadRequest`): `view` is top-level only (`normalize_tool_arguments`
        // does not hoist `arguments` fields for `read`).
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

        // `startLine`/`endLine`: top-level first, then `arguments` (`hub/read_ops.rs::parse_read_explicit_range`).
        let start = param_u64_top_or_args(map, "startLine")
            .map(|n| n.to_string())
            .unwrap_or_default();
        let end = param_u64_top_or_args(map, "endLine")
            .map(|n| n.to_string())
            .unwrap_or_default();
        // `offset`/`limit`: top-level wins everywhere; `arguments` fallback matches `ts-backend::backend::get_usize`.
        let offset = param_u64_top_or_args(map, "offset")
            .map(|n| n.to_string())
            .unwrap_or_default();
        let limit = param_u64_top_or_args(map, "limit")
            .map(|n| n.to_string())
            .unwrap_or_default();
        // `budget`: top-level only (`hub/read_ops.rs::handle_read_single` / `try_handle_read_sync` /
        // `handle_read_batch`, `rust-backend/src/reads.rs::handle_read`, `RpcDispatcher.cs::BuildReadRequest`).
        let budget = map
            .get("budget")
            .and_then(value_as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        // `include`/`maxLines`/`contextLines`/`depth`: `arguments` first, then top-level
        // (`rust-backend/src/reads.rs::ReadIncludeOptions::from_params` and C#
        // `RpcDispatcher.cs::MergeArguments` / `WorkspaceHost.Facade.cs` / `ReadIncludeOptions::Parse`).
        let include = param_str_args_or_top(map, "include")
            .map(|s| {
                if matches!(s.as_str(), "none" | "false") {
                    String::new()
                } else {
                    s
                }
            })
            .unwrap_or_default();
        let max_lines = param_u64_args_or_top(map, "maxLines")
            .map(|n| n.to_string())
            .unwrap_or_default();
        let context_lines = param_u64_args_or_top(map, "contextLines")
            .map(|n| n.to_string())
            .unwrap_or_default();
        let depth = param_u64_args_or_top(map, "depth")
            .map(|n| n.to_string())
            .unwrap_or_default();
        let slice_sig = format!(
            "{start}:{end}:{offset}:{limit}:{budget}:{}:{include}:{max_lines}:{context_lines}:{depth}",
            u8::from(exclude_tests)
        );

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

    /// Extracts the effective session identifier from tool arguments (`session` or `"default"`).
    pub fn extract_session_id(arguments: &Value) -> String {
        arguments
            .get("session")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("default")
            .to_string()
    }

    /// Reads `(already_seen, raw_read_count)` for `(session_id, workspace_key, rel_file)` without mutating state.
    pub fn peek_file_guidance(
        &self,
        session_id: &str,
        workspace_key: &str,
        rel_file: &str,
    ) -> (bool, u32) {
        let key = FileGuidanceKey {
            session_id: session_id.to_string(),
            workspace_key: workspace_key.to_string(),
            rel_file: normalize_rel_file_key(rel_file),
        };
        let guard = self.guidance_files.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&key)
            .map(|e| (e.seen, e.raw_reads))
            .unwrap_or((false, 0))
    }

    /// Records a file read in the bounded LRU (512 files) and returns `(was_passport_new, raw_read_count)`.
    pub fn record_file_guidance(
        &self,
        session_id: &str,
        workspace_key: &str,
        rel_file: &str,
        is_raw_read: bool,
        mark_passport_shown: bool,
    ) -> (bool, u32) {
        let key = FileGuidanceKey {
            session_id: session_id.to_string(),
            workspace_key: workspace_key.to_string(),
            rel_file: normalize_rel_file_key(rel_file),
        };
        let tick = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.guidance_files.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard.entry(key).or_insert(FileGuidanceEntry {
            raw_reads: 0,
            seen: false,
            last_used: tick,
        });
        let was_first = !entry.seen;
        if mark_passport_shown {
            entry.seen = true;
        }
        if is_raw_read {
            entry.raw_reads = entry.raw_reads.saturating_add(1);
        }
        entry.last_used = tick;
        let raw_reads = entry.raw_reads;
        if guard.len() > MAX_CACHE_ENTRIES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        (was_first, raw_reads)
    }

    /// Marks the file's PASSPORT as having been emitted in this session.
    pub fn mark_passport_shown(&self, session_id: &str, workspace_key: &str, rel_file: &str) {
        let key = FileGuidanceKey {
            session_id: session_id.to_string(),
            workspace_key: workspace_key.to_string(),
            rel_file: normalize_rel_file_key(rel_file),
        };
        let tick = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.guidance_files.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&key) {
            entry.seen = true;
            entry.last_used = tick;
        } else {
            guard.insert(
                key,
                FileGuidanceEntry {
                    raw_reads: 0,
                    seen: true,
                    last_used: tick,
                },
            );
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

fn normalize_rel_file_key(rel_file: &str) -> String {
    let slash = rel_file.trim().replace('\\', "/");
    #[cfg(windows)]
    {
        slash.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        slash
    }
}

fn is_cacheable_view(view: &str) -> bool {
    if crate::investigate::views::is_investigation_view(view) {
        return false;
    }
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

fn value_as_u64(val: &Value) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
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

fn param_u64_top_or_args(map: &serde_json::Map<String, Value>, key: &str) -> Option<u64> {
    map.get(key)
        .or_else(|| map.get("arguments").and_then(|a| a.get(key)))
        .and_then(value_as_u64)
}

fn param_u64_args_or_top(map: &serde_json::Map<String, Value>, key: &str) -> Option<u64> {
    map.get("arguments")
        .and_then(|a| a.get(key))
        .and_then(value_as_u64)
        .or_else(|| map.get(key).and_then(value_as_u64))
}

fn param_str_args_or_top(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get("arguments")
        .and_then(|a| a.get(key))
        .and_then(Value::as_str)
        .or_else(|| map.get(key).and_then(Value::as_str))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn fnv1a64(a: &[u8], b: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in a.iter().chain(b.iter()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_target_does_not_produce_dedup_request_or_strip_controls() {
        let ws = Path::new(".");
        let mut params = json!({
            "target": ["src/a.rs", "src/b.rs"],
            "force": true,
            "dedup": false,
            "session": "agent-x"
        });
        assert!(SessionWorkingSet::parse_read_request("read", &mut params, ws).is_none());
        assert_eq!(params["force"], true);
        assert_eq!(params["dedup"], false);
        assert_eq!(params["session"], "agent-x");
    }

    #[test]
    fn slice_sig_normalizes_content_shaping_params_for_single_and_batch() {
        let ws = Path::new(".");

        let mut single_excl = json!({
            "target": "src/lib.rs",
            "excludeTests": true
        });
        let mut single_excl_args = json!({
            "target": "src/lib.rs",
            "arguments": { "excludeTests": "true" }
        });
        let mut single_plain = json!({
            "target": "src/lib.rs"
        });
        let mut single_excl_false = json!({
            "target": "src/lib.rs",
            "excludeTests": false
        });

        let r_excl = SessionWorkingSet::parse_read_request("read", &mut single_excl, ws).unwrap();
        let r_excl_args =
            SessionWorkingSet::parse_read_request("read", &mut single_excl_args, ws).unwrap();
        let r_plain = SessionWorkingSet::parse_read_request("read", &mut single_plain, ws).unwrap();
        let r_false =
            SessionWorkingSet::parse_read_request("read", &mut single_excl_false, ws).unwrap();

        assert_eq!(r_excl.slice_sig, r_excl_args.slice_sig);
        assert_eq!(r_plain.slice_sig, r_false.slice_sig);
        assert_ne!(r_excl.slice_sig, r_plain.slice_sig);

        let batch_base = json!({
            "targets": ["src/lib.rs"],
            "arguments": {
                "excludeTests": true,
                "startLine": 10,
                "endLine": 40,
                "include": "BODY",
                "maxLines": 50,
                "contextLines": 4,
                "depth": 2
            }
        });
        let r_batch =
            SessionWorkingSet::build_batch_item_request("src/lib.rs", &batch_base, ws).unwrap();

        let mut single_equiv = json!({
            "target": "src/lib.rs",
            "excludeTests": true,
            "startLine": 10,
            "endLine": 40,
            "include": "body",
            "maxLines": 50,
            "contextLines": 4,
            "depth": 2
        });
        let r_single_equiv =
            SessionWorkingSet::parse_read_request("read", &mut single_equiv, ws).unwrap();
        assert_eq!(r_batch.slice_sig, r_single_equiv.slice_sig);

        let mut diff_include = json!({
            "target": "src/lib.rs",
            "excludeTests": true,
            "startLine": 10,
            "endLine": 40,
            "include": "context",
            "maxLines": 50,
            "contextLines": 4,
            "depth": 2
        });
        let r_diff = SessionWorkingSet::parse_read_request("read", &mut diff_include, ws).unwrap();
        assert_ne!(r_batch.slice_sig, r_diff.slice_sig);
    }

    #[test]
    fn batch_item_request_preserves_session_dedup_and_force() {
        let ws = Path::new(".");
        let base_force = json!({
            "targets": ["src/a.rs"],
            "session": "agent-1",
            "force": true
        });
        let req = SessionWorkingSet::build_batch_item_request("src/a.rs", &base_force, ws).unwrap();
        assert!(req.force);
        assert_eq!(req.session_id, "agent-1");

        let base_disabled = json!({
            "targets": ["src/a.rs"],
            "dedup": false
        });
        assert!(SessionWorkingSet::build_batch_item_request("src/a.rs", &base_disabled, ws).is_none());
    }

    #[test]
    fn param_precedence_matches_reader_when_both_top_level_and_arguments_given() {
        let ws = Path::new(".");

        // `startLine`/`endLine`/`excludeTests`: top-level wins (`parse_read_explicit_range`, `parse_exclude_tests_flag`);
        // `budget`/`view`: top-level only (`read_ops::handle_read_single`);
        // `include`/`maxLines`/`contextLines`/`depth`: `arguments` wins (`rust-backend` & C# `MergeArguments`).
        let mut both = json!({
            "target": "src/lib.rs",
            "view": "range",
            "startLine": 1,
            "endLine": 10,
            "budget": 1500,
            "excludeTests": false,
            "include": "context",
            "maxLines": 10,
            "contextLines": 1,
            "depth": 1,
            "arguments": {
                "view": "outline",
                "startLine": 50,
                "endLine": 60,
                "budget": 9999,
                "excludeTests": true,
                "include": "body",
                "maxLines": 80,
                "contextLines": 5,
                "depth": 3
            }
        });
        let mut canonical = json!({
            "target": "src/lib.rs",
            "view": "range",
            "startLine": 1,
            "endLine": 10,
            "budget": 1500,
            "excludeTests": false,
            "include": "body",
            "maxLines": 80,
            "contextLines": 5,
            "depth": 3
        });

        let r_both = SessionWorkingSet::parse_read_request("read", &mut both, ws).unwrap();
        let r_canon = SessionWorkingSet::parse_read_request("read", &mut canonical, ws).unwrap();
        assert_eq!(r_both.view, "range");
        assert_eq!(r_both.slice_sig, r_canon.slice_sig);

        // `arguments.budget` alone is ignored by all cacheable readers, so it matches omitted `budget`.
        let mut args_budget_only = json!({
            "target": "src/lib.rs",
            "view": "content",
            "arguments": { "budget": 500 }
        });
        let mut no_budget = json!({
            "target": "src/lib.rs",
            "view": "content"
        });
        assert_eq!(
            SessionWorkingSet::parse_read_request("read", &mut args_budget_only, ws)
                .unwrap()
                .slice_sig,
            SessionWorkingSet::parse_read_request("read", &mut no_budget, ws)
                .unwrap()
                .slice_sig
        );
    }

    #[test]
    fn investigation_views_and_artifacts_are_never_cached() {
        let ws = Path::new(".");
        for view in ["connect", "shape", "compare", "timeline"] {
            assert!(!is_cacheable_view(view));
            let mut single = json!({
                "target": "src/lib.rs",
                "view": view
            });
            assert!(SessionWorkingSet::parse_read_request("read", &mut single, ws).is_none());
        }
        let mut art = json!({
            "target": "artifact://investigation/abcdef123456"
        });
        assert!(SessionWorkingSet::parse_read_request("read", &mut art, ws).is_none());
    }
}
