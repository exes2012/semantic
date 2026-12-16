//! Bounded-timeout LSP request and single-document diagnostic helpers for `RustLspClient`.
//!
//! Kept separate from `lsp.rs` (process lifecycle & protocol framing) so fast interactive
//! operations like `refactor(edit)` can enforce a strict wall-clock ceiling (~1.5s) instead of
//! waiting on the default 60s LSP request timeout.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::lsp::{LspError, RustLspClient};
use crate::protocol::{parse_diagnostics, RustDiagnostic};
use crate::uri::{normalize_path, path_key};

const CONTENT_MODIFIED_CODE: i64 = -32801;
const CONTENT_MODIFIED_MAX_RETRIES: usize = 3;
const CONTENT_MODIFIED_BACKOFF_MS: u64 = 150;

impl RustLspClient {
    /// Sends an LSP request bounded by a strict total `timeout`, retrying `-32801` (`ContentModified`)
    /// only while sufficient time remains within the deadline.
    pub async fn send_request_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        let deadline = Instant::now() + timeout;
        for attempt in 0..=CONTENT_MODIFIED_MAX_RETRIES {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(LspError::Timeout(method.to_string()));
            };
            if remaining.is_zero() {
                return Err(LspError::Timeout(method.to_string()));
            }
            match self
                .send_request_once_timeout(method, params.clone(), remaining)
                .await
            {
                Ok(val) => return Ok(val),
                Err(LspError::Rpc {
                    code: CONTENT_MODIFIED_CODE,
                    ..
                }) if attempt < CONTENT_MODIFIED_MAX_RETRIES => {
                    let backoff = Duration::from_millis(CONTENT_MODIFIED_BACKOFF_MS);
                    let Some(after) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(LspError::Timeout(method.to_string()));
                    };
                    if after <= backoff {
                        return Err(LspError::Timeout(method.to_string()));
                    }
                    tokio::time::sleep(backoff).await;
                }
                Err(err) => return Err(err),
            }
        }
        Err(LspError::Rpc {
            code: CONTENT_MODIFIED_CODE,
            message: "ContentModified after max retries".to_string(),
        })
    }

    pub(crate) async fn send_request_once_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, LspError> {
        if self.is_closed() {
            return Err(LspError::Closed);
        }
        if timeout.is_zero() {
            return Err(LspError::Timeout(method.to_string()));
        }

        let id = self.shared().next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.shared().pending.lock().map_err(|_| LspError::Closed)?;
            pending.insert(id, tx);
        }

        let mut payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }

        if let Err(err) = self.enqueue_message(payload) {
            if let Ok(mut pending) = self.shared().pending.lock() {
                pending.remove(&id);
            }
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(LspError::Closed),
            Err(_) => {
                if let Ok(mut pending) = self.shared().pending.lock() {
                    pending.remove(&id);
                }
                Err(LspError::Timeout(method.to_string()))
            }
        }
    }

    /// Pulls fresh parsed + raw diagnostics for a single file within `timeout` without scanning
    /// unrelated opened documents. Returns `Err(LspError::Timeout(_))` explicitly when RA is busy
    /// so callers never mistake a timeout for "0 errors".
    pub async fn get_diagnostics_and_raw_timeout(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<(Vec<RustDiagnostic>, Vec<Value>), LspError> {
        let deadline = Instant::now() + timeout;
        let canonical = normalize_path(path);
        let key = path_key(&canonical);

        let Some(rem_sync) = deadline.checked_duration_since(Instant::now()) else {
            return Err(LspError::Timeout("textDocument/diagnostic".to_string()));
        };
        let (uri, _) = match tokio::time::timeout(rem_sync, self.sync_document(&canonical)).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(LspError::Timeout("sync_document".to_string())),
        };

        let Some(rem_pull) = deadline.checked_duration_since(Instant::now()) else {
            return Err(LspError::Timeout("textDocument/diagnostic".to_string()));
        };
        match self
            .send_request_timeout(
                "textDocument/diagnostic",
                Some(json!({ "textDocument": { "uri": uri } })),
                rem_pull,
            )
            .await
        {
            Ok(resp) => {
                if let Some(items) = resp.get("items").and_then(Value::as_array) {
                    let parsed = parse_diagnostics(&canonical, items);
                    if let Ok(mut cache) = self.shared().published_diagnostics.lock() {
                        cache.insert(key.clone(), parsed.clone());
                    }
                    if let Ok(mut raw_cache) = self.shared().published_raw_diagnostics.lock() {
                        raw_cache.insert(key, items.clone());
                    }
                    return Ok((parsed, items.clone()));
                }
                Ok((Vec::new(), Vec::new()))
            }
            Err(LspError::Closed) => Err(LspError::Closed),
            Err(LspError::Timeout(m)) => Err(LspError::Timeout(m)),
            Err(_) => {
                // Non-timeout LSP error (e.g. server lacks pull diagnostics): fall back to cached push diagnostics.
                let parsed = self.get_cached_diagnostics_for(&canonical);
                let raw = self
                    .shared()
                    .published_raw_diagnostics
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&key).cloned())
                    .unwrap_or_default();
                Ok((parsed, raw))
            }
        }
    }

    /// Pulls fresh diagnostics for a single file bounded strictly by `timeout`.
    pub async fn get_diagnostics_timeout(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<Vec<RustDiagnostic>, LspError> {
        let (parsed, _) = self.get_diagnostics_and_raw_timeout(path, timeout).await?;
        Ok(parsed)
    }

    /// Returns cached push/pull diagnostics for a single file without blocking on LSP I/O.
    pub fn get_cached_diagnostics_for(&self, path: &Path) -> Vec<RustDiagnostic> {
        let key = path_key(&normalize_path(path));
        self.shared()
            .published_diagnostics
            .lock()
            .ok()
            .and_then(|map| map.get(&key).cloned())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame, write_frame};
    use tokio::io::BufReader;

    #[tokio::test]
    async fn send_request_and_diagnostics_respect_short_timeout_when_lsp_stalls() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("lib.rs");
        std::fs::write(&file, "pub fn demo() -> i32 { 1 }\n").unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);

        // Mock LSP server: answers `initialize` promptly, then intentionally stalls every
        // `textDocument/diagnostic` and `textDocument/codeAction` request.
        let server_task = tokio::spawn(async move {
            let mut reader = BufReader::new(server_r);
            while let Ok(Some(msg)) = read_frame(&mut reader).await {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "initialize" {
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    let _ = write_frame(
                        &mut server_w,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "capabilities": {} }
                        }),
                    )
                    .await;
                }
                // Deliberately ignore diagnostic/codeAction requests to simulate busy rust-analyzer.
            }
        });

        let client = RustLspClient::start_with_streams(
            dir.path().to_path_buf(),
            client_r,
            client_w,
            false,
        )
        .await
        .expect("start mock LSP");

        let t0 = Instant::now();
        let err = client
            .get_diagnostics_timeout(&file, Duration::from_millis(120))
            .await
            .expect_err("stalled diagnostic pull must time out");
        let elapsed = t0.elapsed();

        assert!(
            matches!(err, LspError::Timeout(_)),
            "expected LspError::Timeout, got: {err:?}"
        );
        // DERIVATION: 120ms budget must fail well under 2s (not the 60s default timeout).
        assert!(
            elapsed < Duration::from_secs(2),
            "bounded diagnostic pull stalled for {elapsed:?}"
        );

        server_task.abort();
    }
}
