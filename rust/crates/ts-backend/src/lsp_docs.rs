//! Document synchronization (`didOpen` / `didChange`) and push diagnostics waiting for `TsLspClient`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use rust_backend::protocol::RustDiagnostic;
use rust_backend::uri::{normalize_path, path_key, path_to_uri};
use serde_json::{json, Value};

use crate::lsp::{SharedState, TsLspClient, TsLspError};

pub(crate) struct OpenDocState {
    path: PathBuf,
    uri: String,
    mtime: SystemTime,
    len: u64,
    content_hash: u64,
    synced_at: Instant,
    version: i32,
}

impl TsLspClient {
    pub async fn sync_document(&self, path: &Path) -> Result<(String, bool), TsLspError> {
        Self::sync_document_shared(&self.owner.shared, path).await
    }

    pub(crate) async fn sync_document_shared(
        shared: &Arc<SharedState>,
        path: &Path,
    ) -> Result<(String, bool), TsLspError> {
        let canonical = normalize_path(path);
        let uri = path_to_uri(&canonical);
        let key = path_key(&canonical);

        let Ok(meta) = tokio::fs::metadata(&canonical).await else {
            return Ok((uri, false));
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let len = meta.len();

        let mut docs = shared.open_docs.lock().await;
        if let Some(existing) = docs.get_mut(&key) {
            let meta_same = existing.mtime == mtime && existing.len == len;
            if meta_same && existing.synced_at.elapsed() >= Duration::from_secs(2) {
                return Ok((existing.uri.clone(), false));
            }
            let text = tokio::fs::read_to_string(&canonical)
                .await
                .map_err(|e| TsLspError::Io(e.to_string()))?;
            let hash = fnv1a64(text.as_bytes());
            if meta_same && hash == existing.content_hash {
                existing.synced_at = Instant::now();
                return Ok((existing.uri.clone(), false));
            }
            existing.version += 1;
            existing.mtime = mtime;
            existing.len = len;
            existing.content_hash = hash;
            existing.synced_at = Instant::now();
            let next_ver = existing.version;
            let doc_uri = existing.uri.clone();
            drop(docs);

            if let Ok(mut counts) = shared.diag_push_counts.lock() {
                counts.insert(key, 0);
            }
            Self::send_notification_shared(
                shared,
                "textDocument/didChange",
                Some(json!({
                    "textDocument": { "uri": doc_uri, "version": next_ver },
                    "contentChanges": [{ "text": text }],
                })),
            )
            .await?;
            return Ok((doc_uri, true));
        }

        let text = tokio::fs::read_to_string(&canonical)
            .await
            .map_err(|e| TsLspError::Io(e.to_string()))?;
        let hash = fnv1a64(text.as_bytes());
        let lang_id = language_id_for_path(&canonical);
        docs.insert(
            key.clone(),
            OpenDocState {
                path: canonical,
                uri: uri.clone(),
                mtime,
                len,
                content_hash: hash,
                synced_at: Instant::now(),
                version: 1,
            },
        );
        drop(docs);

        if let Ok(mut counts) = shared.diag_push_counts.lock() {
            counts.insert(key, 0);
        }
        Self::send_notification_shared(
            shared,
            "textDocument/didOpen",
            Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": lang_id,
                    "version": 1,
                    "text": text,
                }
            })),
        )
        .await?;
        Ok((uri, true))
    }

    pub async fn sync_all_opened_docs(&self) {
        let paths: Vec<PathBuf> = {
            let docs = self.owner.shared.open_docs.lock().await;
            docs.values().map(|d| d.path.clone()).collect()
        };
        for p in paths {
            let _ = self.sync_document(&p).await;
        }
    }

    pub async fn opened_doc_paths(&self) -> Vec<PathBuf> {
        let docs = self.owner.shared.open_docs.lock().await;
        docs.values().map(|d| d.path.clone()).collect()
    }

    /// Syncs `path` and waits cleanly for fresh semantic `publishDiagnostics` from `tsserver`
    /// whenever the document was opened/edited since the last diagnostic push.
    pub async fn get_diagnostics(&self, path: &Path) -> Result<Vec<RustDiagnostic>, TsLspError> {
        let _ = self.sync_document(path).await?;
        let key = path_key(&normalize_path(path));
        let push_count = || -> u32 {
            self.owner
                .shared
                .diag_push_counts
                .lock()
                .ok()
                .and_then(|m| m.get(&key).copied())
                .unwrap_or(0)
        };
        // Wait up to 1.5s for the first diagnostic push after didOpen/didChange.
        if push_count() == 0 {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while push_count() == 0 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let _ = tokio::time::timeout(rem, self.owner.shared.diag_notify.notified()).await;
            }
        }
        // tsserver pushes syntax diagnostics first (often empty), then semantic diagnostics (TS2304/TS2339) ~150-400ms later.
        if push_count() < 2 {
            let deadline = Instant::now() + Duration::from_millis(450);
            while push_count() < 2 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let _ = tokio::time::timeout(rem, self.owner.shared.diag_notify.notified()).await;
            }
        }
        let guard = self
            .owner
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(&key).cloned().unwrap_or_default())
    }

    pub async fn get_raw_diagnostics(&self, path: &Path) -> Result<Vec<Value>, TsLspError> {
        let _ = self.get_diagnostics(path).await?;
        let key = path_key(&normalize_path(path));
        let guard = self
            .owner
            .shared
            .raw_diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(&key).cloned().unwrap_or_default())
    }

    pub fn get_all_cached_diagnostics(&self) -> Vec<RustDiagnostic> {
        let guard = self
            .owner
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.values().flatten().cloned().collect()
    }
}

fn language_id_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("tsx") => "typescriptreact",
        Some("jsx") => "javascriptreact",
        Some("js" | "mjs" | "cjs") => "javascript",
        _ => "typescript",
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
