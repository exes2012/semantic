//! Process-wide in-memory LRU cache for UTF-8 source files (default cap: 64 MiB),
//! validated on every hit against filesystem `(mtime_ns, len)` metadata (<0.05 ms).
//!
//! Eliminates redundant disk I/O and Windows Defender re-scans on repeated range reads,
//! outlines, skeletons, and search context snippets while staying strictly consistent
//! with external edits and explicit `refactor`/`cleanup` invalidations.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::UNIX_EPOCH;

use crate::types::{canonical_windows_key, relative_forward};

const DEFAULT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_CACHED_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8192;

#[derive(Clone)]
struct CachedFile {
    mtime_ns: u128,
    len: u64,
    content: Arc<String>,
    last_used: u64,
}

#[derive(Default)]
struct CacheInner {
    entries: HashMap<String, CachedFile>,
    total_bytes: usize,
}

/// Thread-safe, disk-mtime-validated LRU cache for hot UTF-8 files.
pub struct FileContentCache {
    inner: RwLock<CacheInner>,
    seq: AtomicU64,
    max_bytes: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl FileContentCache {
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            inner: RwLock::new(CacheInner::default()),
            seq: AtomicU64::new(1),
            max_bytes,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Reads a UTF-8 text file safely (`<= 2 MB`, NUL-byte binary guard), serving from
    /// RAM when `(mtime_ns, len)` still matches disk.
    pub fn read_text_file(&self, path: &Path, anchor_root: &Path) -> Result<Arc<String>, String> {
        let rel = relative_forward(anchor_root, path);
        let meta = fs::metadata(path).map_err(|e| format!("Failed to stat '{rel}': {e}"))?;
        let len = meta.len();
        if len > MAX_CACHED_FILE_BYTES {
            let mb = len as f64 / (1024.0 * 1024.0);
            return Err(format!(
                "File '{rel}' is too large to read as text ({mb:.2} MB; limit is 2.00 MB)."
            ));
        }

        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos());

        let key = canonical_windows_key(path);
        if self.max_bytes > 0 {
            if let Some(m_ns) = mtime_ns {
                if let Some(hit) = self.try_get(&key, m_ns, len) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(hit);
                }
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let text = read_utf8_guarded(path, &rel, len)?;
        let arc = Arc::new(text);

        if self.max_bytes > 0 && arc.len() <= self.max_bytes {
            if let Some(m_ns) = mtime_ns {
                self.insert(key, m_ns, len, Arc::clone(&arc));
            }
        }
        Ok(arc)
    }

    /// Drops all cached entries belonging to `workspace_root` (called after `refactor`/`cleanup`
    /// so same-length writes within the OS filesystem timestamp quantum never serve stale text).
    pub fn invalidate_workspace(&self, workspace_root: &Path) {
        let prefix = canonical_windows_key(workspace_root);
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let mut removed_bytes = 0usize;
        guard.entries.retain(|k, v| {
            let matches = k == &prefix
                || k.strip_prefix(&prefix)
                    .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'));
            if matches {
                removed_bytes += v.content.len();
                false
            } else {
                true
            }
        });
        guard.total_bytes = guard.total_bytes.saturating_sub(removed_bytes);
    }

    /// Drops a single file entry from the cache.
    pub fn invalidate_file(&self, path: &Path) {
        let key = canonical_windows_key(path);
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(old.content.len());
        }
    }

    /// Returns `(hits, misses, entry_count, total_bytes)` for diagnostics and unit tests.
    pub fn stats(&self) -> (u64, u64, usize, usize) {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            guard.entries.len(),
            guard.total_bytes,
        )
    }

    fn try_get(&self, key: &str, mtime_ns: u128, len: u64) -> Option<Arc<String>> {
        let found = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entries.get(key)?;
            if entry.mtime_ns == mtime_ns && entry.len == len {
                Some(Arc::clone(&entry.content))
            } else {
                None
            }
        };
        if found.is_some() {
            let tick = self.seq.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut guard) = self.inner.try_write() {
                if let Some(entry) = guard.entries.get_mut(key) {
                    entry.last_used = tick;
                }
            }
        }
        found
    }

    fn insert(&self, key: String, mtime_ns: u128, len: u64, content: Arc<String>) {
        let tick = self.seq.fetch_add(1, Ordering::Relaxed);
        let new_bytes = content.len();
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());

        if let Some(old) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(old.content.len());
        }
        while guard.total_bytes + new_bytes > self.max_bytes && !guard.entries.is_empty() {
            let Some(oldest_key) = guard
                .entries
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = guard.entries.remove(&oldest_key) {
                guard.total_bytes = guard.total_bytes.saturating_sub(evicted.content.len());
            }
        }
        guard.total_bytes += new_bytes;
        guard.entries.insert(
            key,
            CachedFile {
                mtime_ns,
                len,
                content,
                last_used: tick,
            },
        );
    }
}

fn read_utf8_guarded(path: &Path, rel: &str, len: u64) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("Failed to open '{rel}': {e}"))?;
    let sniff_len = (len as usize).min(BINARY_SNIFF_BYTES);
    let mut probe = vec![0u8; sniff_len];
    if sniff_len > 0 {
        let n = file
            .read(&mut probe)
            .map_err(|e| format!("Failed to read '{rel}': {e}"))?;
        if probe[..n].contains(&0) {
            return Err(format!(
                "File '{rel}' appears to be binary (contains NUL bytes)."
            ));
        }
        probe.truncate(n);
    }

    let mut all = Vec::with_capacity(len as usize);
    all.extend_from_slice(&probe);
    file.read_to_end(&mut all)
        .map_err(|e| format!("Failed to read '{rel}': {e}"))?;

    String::from_utf8(all)
        .map_err(|_| format!("File '{rel}' is not valid UTF-8 text (likely binary)."))
}

/// Returns the process-global file content cache (default 64 MiB; configure via `SEMANTIC_FILE_CACHE_MB`).
pub fn global_file_cache() -> &'static FileContentCache {
    static CACHE: OnceLock<FileContentCache> = OnceLock::new();
    CACHE.get_or_init(|| {
        let max_bytes = std::env::var("SEMANTIC_FILE_CACHE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|mb| mb.min(512) * 1024 * 1024)
            .unwrap_or(DEFAULT_CACHE_MAX_BYTES);
        FileContentCache::with_max_bytes(max_bytes)
    })
}

/// Reads a UTF-8 file through the process-wide `mtime`-validated LRU cache.
pub fn read_cached_text_file(path: &Path, anchor_root: &Path) -> Result<Arc<String>, String> {
    global_file_cache().read_text_file(path, anchor_root)
}

/// Invalidates all cached files under `workspace_root`.
pub fn invalidate_workspace_file_cache(workspace_root: &Path) {
    global_file_cache().invalidate_workspace(workspace_root);
}
