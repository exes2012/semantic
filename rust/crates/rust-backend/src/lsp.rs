use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;

use crate::job::WindowsJobObject;
use crate::protocol::{
    build_initialize_params, build_settings_object, parse_diagnostics, read_frame, write_frame,
    RustDiagnostic,
};
use crate::uri::{normalize_path, path_key, path_to_uri, uri_to_path};

const CONTENT_MODIFIED_CODE: i64 = -32801;
const CONTENT_MODIFIED_MAX_RETRIES: usize = 3;
const CONTENT_MODIFIED_BACKOFF_MS: u64 = 150;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 60;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Typed error returned by LSP operations.
#[derive(Debug, Clone)]
pub enum LspError {
    Rpc { code: i64, message: String },
    Io(String),
    Closed,
    Timeout(String),
}

impl fmt::Display for LspError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LspError::Rpc { code, message } => write!(f, "LSP error ({code}): {message}"),
            LspError::Io(msg) => write!(f, "LSP I/O error: {msg}"),
            LspError::Closed => write!(f, "rust-analyzer LSP connection closed"),
            LspError::Timeout(method) => write!(f, "LSP request '{method}' timed out"),
        }
    }
}

impl std::error::Error for LspError {}

struct OpenDocState {
    path: PathBuf,
    uri: String,
    mtime: SystemTime,
    len: u64,
    content_hash: u64,
    synced_at: Instant,
    version: i32,
}

struct ProgressState {
    started_at: Instant,
    last_event: Instant,
    saw_progress: bool,
    saw_cache_priming_begin: bool,
    saw_cache_priming_end: bool,
    active_tokens: HashSet<String>,
    status_detail: String,
}

impl ProgressState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started_at: now,
            last_event: now,
            saw_progress: false,
            saw_cache_priming_begin: false,
            saw_cache_priming_end: false,
            active_tokens: HashSet::new(),
            status_detail: "starting".to_string(),
        }
    }
}

struct ProcessState {
    child: Option<tokio::process::Child>,
    job: Option<WindowsJobObject>,
    tasks: Vec<JoinHandle<()>>,
}

pub(crate) struct LspShared {
    workspace_root: PathBuf,
    writer_tx: Mutex<Option<mpsc::UnboundedSender<Value>>>,
    pub(crate) next_id: AtomicU64,
    pub(crate) pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, LspError>>>>,
    initialized: AtomicBool,
    warm: AtomicBool,
    closed: AtomicBool,
    warm_notify: Notify,
    progress: Mutex<ProgressState>,
    pub(crate) published_diagnostics: Mutex<HashMap<String, Vec<RustDiagnostic>>>,
    pub(crate) published_raw_diagnostics: Mutex<HashMap<String, Vec<Value>>>,
    open_docs: tokio::sync::Mutex<HashMap<String, OpenDocState>>,
}

/// Owned solely by `RustLspClient` (NEVER captured by spawned background tasks),
/// so dropping the last `RustLspClient` immediately closes the Windows Job Object,
/// aborts tasks, and kills `rust-analyzer.exe` even if `shutdown().await` was not called.
struct LspOwner {
    shared: Arc<LspShared>,
    process: Mutex<ProcessState>,
}

impl Drop for LspOwner {
    fn drop(&mut self) {
        if let Ok(mut tx_slot) = self.shared.writer_tx.lock() {
            *tx_slot = None;
        }
        mark_closed(&self.shared);

        if let Ok(mut proc_state) = self.process.lock() {
            for handle in proc_state.tasks.drain(..) {
                handle.abort();
            }
            if let Some(ref mut child) = proc_state.child {
                let _ = child.start_kill();
            }
            proc_state.child = None;
            // Dropping WindowsJobObject closes the job handle -> terminates process tree.
            proc_state.job = None;
        }
    }
}

/// Long-lived async JSON-RPC 2.0 LSP client managing a `rust-analyzer` child process
/// with Windows Job Object lifetime binding, `cachePriming` warm-up gating, `-32801`
/// auto-retry, and external disk-to-LSP document synchronization.
#[derive(Clone)]
pub struct RustLspClient {
    owner: Arc<LspOwner>,
}

impl RustLspClient {
    /// Spawns `rust-analyzer` for `workspace_root`, attaches it to a Windows Job Object,
    /// and completes the LSP `initialize` + `initialized` handshake.
    pub async fn start(workspace_root: PathBuf) -> Result<Self, LspError> {
        let root = normalize_path(&workspace_root);
        let binary = resolve_rust_analyzer_binary_for(Some(&root)).await;
        Self::start_with_binary_inner(root, binary).await
    }

    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub async fn start_with_binary_for_test(
        workspace_root: PathBuf,
        binary: String,
    ) -> Result<Self, LspError> {
        let root = normalize_path(&workspace_root);
        Self::start_with_binary_inner(root, binary).await
    }

    async fn start_with_binary_inner(root: PathBuf, binary: String) -> Result<Self, LspError> {

        let mut cmd = Command::new(&binary);
        cmd.current_dir(&root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|e| LspError::Io(format!("Failed to start '{binary}': {e}")))?;

        // Minimize attach race on Windows: assign to Job Object immediately after spawn
        // (and rely on direct binary resolution above so there is no rustup proxy grandchild).
        let job = WindowsJobObject::new();
        match job.as_ref() {
            Some(j) => {
                if !j.attach_child(&child) {
                    eprintln!(
                        "[rust-backend] warning: failed to attach rust-analyzer (pid={:?}) to Windows Job Object",
                        child.id()
                    );
                }
            }
            None if cfg!(windows) => {
                eprintln!(
                    "[rust-backend] warning: Windows Job Object unavailable for rust-analyzer (pid={:?})",
                    child.id()
                );
            }
            None => {}
        }

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| LspError::Io("Failed to open rust-analyzer stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| LspError::Io("Failed to open rust-analyzer stdout".to_string()))?;
        let stderr = child.stderr.take();

        let stderr_task = stderr.map(|err_stream| {
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut reader = BufReader::new(err_stream);
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    line.clear();
                }
            })
        });

        Self::start_with_streams_inner(
            root,
            stdout,
            stdin,
            Some(child),
            job,
            stderr_task.into_iter().collect(),
            true,
        )
        .await
    }

    /// Starts an LSP client connected to arbitrary async streams (used by deterministic tests).
    pub async fn start_with_streams<R, W>(
        workspace_root: PathBuf,
        reader: R,
        writer: W,
        enable_fallback_timer: bool,
    ) -> Result<Self, LspError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::start_with_streams_inner(
            normalize_path(&workspace_root),
            reader,
            writer,
            None,
            None,
            Vec::new(),
            enable_fallback_timer,
        )
        .await
    }

    async fn start_with_streams_inner<R, W>(
        workspace_root: PathBuf,
        reader: R,
        mut writer: W,
        child: Option<tokio::process::Child>,
        job: Option<WindowsJobObject>,
        mut extra_tasks: Vec<JoinHandle<()>>,
        enable_fallback_timer: bool,
    ) -> Result<Self, LspError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
        let shared = Arc::new(LspShared {
            workspace_root: workspace_root.clone(),
            writer_tx: Mutex::new(Some(tx)),
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            initialized: AtomicBool::new(false),
            warm: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            warm_notify: Notify::new(),
            progress: Mutex::new(ProgressState::new()),
            published_diagnostics: Mutex::new(HashMap::new()),
            published_raw_diagnostics: Mutex::new(HashMap::new()),
            open_docs: tokio::sync::Mutex::new(HashMap::new()),
        });

        let writer_shared = Arc::clone(&shared);
        let writer_task = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write_frame(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
            mark_closed(&writer_shared);
        });

        let reader_shared = Arc::clone(&shared);
        let reader_task = tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            while let Ok(Some(msg)) = read_frame(&mut buf_reader).await {
                handle_incoming_message(&reader_shared, msg);
            }
            mark_closed(&reader_shared);
        });

        extra_tasks.push(writer_task);
        extra_tasks.push(reader_task);

        let owner = Arc::new(LspOwner {
            shared: Arc::clone(&shared),
            process: Mutex::new(ProcessState {
                child,
                job,
                tasks: extra_tasks,
            }),
        });

        let client = Self { owner };

        // Complete LSP initialize handshake.
        let init_params = build_initialize_params(&workspace_root);
        let _ = client.send_request("initialize", Some(init_params)).await?;
        client.send_notification("initialized", Some(json!({})))?;
        client.shared().initialized.store(true, Ordering::Release);
        if let Ok(mut prog) = client.shared().progress.lock() {
            if !client.shared().warm.load(Ordering::Acquire) && prog.status_detail == "starting" {
                prog.status_detail = "indexing".to_string();
            }
        }

        if enable_fallback_timer {
            let watcher_shared = Arc::clone(client.shared());
            let watcher_task = tokio::spawn(async move {
                warmup_fallback_loop(watcher_shared).await;
            });
            if let Ok(mut proc_guard) = client.owner.process.lock() {
                proc_guard.tasks.push(watcher_task);
            }
        }

        Ok(client)
    }

    pub(crate) fn shared(&self) -> &Arc<LspShared> {
        &self.owner.shared
    }

    pub fn is_initialized(&self) -> bool {
        self.shared().initialized.load(Ordering::Acquire)
    }

    pub fn is_warm(&self) -> bool {
        self.shared().warm.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.shared().closed.load(Ordering::Acquire)
    }

    pub fn status_detail(&self) -> String {
        if self.is_closed() {
            return "stopped".to_string();
        }
        if self.is_warm() {
            return "warm".to_string();
        }
        self.shared()
            .progress
            .lock()
            .map(|p| p.status_detail.clone())
            .unwrap_or_else(|_| "indexing".to_string())
    }

    pub fn child_pid(&self) -> Option<u32> {
        self.owner
            .process
            .lock()
            .ok()
            .and_then(|g| g.child.as_ref().and_then(|c| c.id()))
    }

    /// Waits up to `timeout` for `rust-analyzer` warm-up (`cachePriming` end or fallback idle).
    pub async fn wait_for_warm(&self, timeout: Duration) -> bool {
        if self.is_warm() {
            return true;
        }
        if self.is_closed() {
            return false;
        }

        let notified = self.shared().warm_notify.notified();
        if self.is_warm() {
            return true;
        }
        let _ = tokio::time::timeout(timeout, notified).await;
        self.is_warm()
    }

    /// Sends an LSP request with automatic retry on `-32801` (`ContentModified`),
    /// retrying up to 3 times with 150ms backoff.
    pub async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, LspError> {
        for attempt in 0..=CONTENT_MODIFIED_MAX_RETRIES {
            match self.send_request_once(method, params.clone()).await {
                Ok(val) => return Ok(val),
                Err(LspError::Rpc {
                    code: CONTENT_MODIFIED_CODE,
                    ..
                }) if attempt < CONTENT_MODIFIED_MAX_RETRIES => {
                    tokio::time::sleep(Duration::from_millis(CONTENT_MODIFIED_BACKOFF_MS)).await;
                }
                Err(err) => return Err(err),
            }
        }
        Err(LspError::Rpc {
            code: CONTENT_MODIFIED_CODE,
            message: "ContentModified after max retries".to_string(),
        })
    }

    async fn send_request_once(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, LspError> {
        self.send_request_once_timeout(
            method,
            params,
            Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS),
        )
        .await
    }

    /// Sends an LSP notification (no response expected).
    pub fn send_notification(&self, method: &str, params: Option<Value>) -> Result<(), LspError> {
        if self.is_closed() {
            return Err(LspError::Closed);
        }
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }
        self.enqueue_message(payload)
    }

    pub(crate) fn enqueue_message(&self, msg: Value) -> Result<(), LspError> {
        let guard = self
            .shared()
            .writer_tx
            .lock()
            .map_err(|_| LspError::Closed)?;
        match guard.as_ref() {
            Some(tx) => tx.send(msg).map_err(|_| LspError::Closed),
            None => Err(LspError::Closed),
        }
    }

    /// Ensures `path` on disk is synchronized with `rust-analyzer` via `textDocument/didOpen`,
    /// `textDocument/didChange`, `textDocument/didSave`, and `workspace/didChangeWatchedFiles`.
    /// Returns `(lowercase_drive_uri, changed_or_opened)`.
    pub async fn sync_document(&self, path: &Path) -> Result<(String, bool), LspError> {
        let canonical = normalize_path(path);
        let uri = path_to_uri(&canonical);
        let key = path_key(&canonical);

        let Ok(meta) = tokio::fs::metadata(&canonical).await else {
            return Ok((uri, false));
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let len = meta.len();

        let mut docs = self.shared().open_docs.lock().await;
        if let Some(existing) = docs.get_mut(&key) {
            let meta_same = existing.mtime == mtime && existing.len == len;
            if meta_same && existing.synced_at.elapsed() >= Duration::from_secs(2) {
                return Ok((existing.uri.clone(), false));
            }
            let text = tokio::fs::read_to_string(&canonical)
                .await
                .map_err(|e| LspError::Io(e.to_string()))?;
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
            let next_version = existing.version;
            let doc_uri = existing.uri.clone();
            drop(docs);

            self.send_document_update(&doc_uri, next_version, &text)?;
            return Ok((doc_uri, true));
        }

        let text = tokio::fs::read_to_string(&canonical)
            .await
            .map_err(|e| LspError::Io(e.to_string()))?;
        let hash = fnv1a64(text.as_bytes());
        docs.insert(
            key,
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

        self.send_notification(
            "textDocument/didOpen",
            Some(json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": "rust",
                    "version": 1,
                    "text": text,
                }
            })),
        )?;
        Ok((uri, true))
    }

    /// Scans all previously opened documents against disk and pushes `didChange`/`didClose`
    /// for any file modified or deleted externally (e.g. by native `edit_file`).
    pub async fn sync_all_opened_docs(&self) -> Result<usize, LspError> {
        let tracked: Vec<(String, PathBuf, String)> = {
            let docs = self.shared().open_docs.lock().await;
            docs.iter()
                .map(|(k, v)| (k.clone(), v.path.clone(), v.uri.clone()))
                .collect()
        };

        let mut updated_count = 0usize;
        for (key, path, uri) in tracked {
            if !path.is_file() {
                let mut docs = self.shared().open_docs.lock().await;
                if docs.remove(&key).is_some() {
                    drop(docs);
                    let _ = self.send_notification(
                        "textDocument/didClose",
                        Some(json!({ "textDocument": { "uri": uri } })),
                    );
                    let _ = self.send_notification(
                        "workspace/didChangeWatchedFiles",
                        Some(json!({ "changes": [{ "uri": uri, "type": 3 }] })),
                    );
                    updated_count += 1;
                }
                continue;
            }
            if let Ok((_, true)) = self.sync_document(&path).await {
                updated_count += 1;
            }
        }
        Ok(updated_count)
    }

    /// Returns all file paths currently tracked as opened in the LSP session.
    pub async fn opened_doc_paths(&self) -> Vec<PathBuf> {
        let docs = self.shared().open_docs.lock().await;
        docs.values().map(|d| d.path.clone()).collect()
    }

    /// Pulls fresh diagnostics for `path` via `textDocument/diagnostic` after syncing disk edits,
    /// falling back to cached `publishDiagnostics` if pull fails.
    pub async fn get_diagnostics(&self, path: &Path) -> Result<Vec<RustDiagnostic>, LspError> {
        let canonical = normalize_path(path);
        let key = path_key(&canonical);
        let _ = self.sync_all_opened_docs().await;
        let (uri, _) = self.sync_document(&canonical).await?;

        match self
            .send_request(
                "textDocument/diagnostic",
                Some(json!({ "textDocument": { "uri": uri } })),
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
                    return Ok(parsed);
                }
            }
            Err(LspError::Closed) => return Err(LspError::Closed),
            Err(_) => {
                // Fall back to push diagnostics cache if pull returned an LSP error.
            }
        }

        let cached = self
            .shared()
            .published_diagnostics
            .lock()
            .ok()
            .and_then(|map| map.get(&key).cloned())
            .unwrap_or_default();
        Ok(cached)
    }

    /// Pulls fresh raw LSP `Diagnostic` JSON objects for `path` (for `textDocument/codeAction` context).
    pub async fn get_raw_diagnostics(&self, path: &Path) -> Result<Vec<Value>, LspError> {
        let canonical = normalize_path(path);
        let key = path_key(&canonical);
        let _ = self.get_diagnostics(&canonical).await?;
        let raw = self
            .shared()
            .published_raw_diagnostics
            .lock()
            .ok()
            .and_then(|map| map.get(&key).cloned())
            .unwrap_or_default();
        Ok(raw)
    }

    /// Returns all cached push/pull diagnostics across the workspace.
    pub fn get_all_cached_diagnostics(&self) -> Vec<RustDiagnostic> {
        self.shared()
            .published_diagnostics
            .lock()
            .map(|map| map.values().flat_map(|v| v.iter().cloned()).collect())
            .unwrap_or_default()
    }

    /// Graceful LSP shutdown + forced termination + Job Object release.
    pub async fn shutdown(&self) {
        if !self.is_closed() {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                self.send_request_once("shutdown", None),
            )
            .await;
            let _ = self.send_notification("exit", None);
        }

        if let Ok(mut tx_slot) = self.shared().writer_tx.lock() {
            *tx_slot = None;
        }
        mark_closed(self.shared());

        let (child_opt, tasks, _job) = {
            if let Ok(mut proc_state) = self.owner.process.lock() {
                (
                    proc_state.child.take(),
                    std::mem::take(&mut proc_state.tasks),
                    proc_state.job.take(),
                )
            } else {
                (None, Vec::new(), None)
            }
        };

        if let Some(mut child) = child_opt {
            match tokio::time::timeout(Duration::from_millis(500), child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
                }
            }
        }
        // `_job` drops here, closing the Windows Job Object handle.

        for handle in tasks {
            handle.abort();
        }
    }

    fn send_document_update(&self, uri: &str, version: i32, text: &str) -> Result<(), LspError> {
        self.send_notification(
            "textDocument/didChange",
            Some(json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }],
            })),
        )?;
        self.send_notification(
            "textDocument/didSave",
            Some(json!({
                "textDocument": { "uri": uri },
                "text": text,
            })),
        )?;
        self.send_notification(
            "workspace/didChangeWatchedFiles",
            Some(json!({
                "changes": [{ "uri": uri, "type": 2 }],
            })),
        )?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn workspace_root(&self) -> &Path {
        &self.shared().workspace_root
    }
}

fn handle_incoming_message(shared: &Arc<LspShared>, msg: Value) {
    let Some(obj) = msg.as_object() else {
        return;
    };
    let has_id = obj.contains_key("id");
    let has_method = obj.contains_key("method");

    if has_id && !has_method {
        handle_response(shared, obj);
    } else if has_method && has_id {
        handle_server_request(shared, obj);
    } else if has_method {
        handle_notification(shared, obj);
    }
}

fn handle_response(shared: &Arc<LspShared>, obj: &serde_json::Map<String, Value>) {
    let Some(id) = obj.get("id").and_then(Value::as_u64) else {
        return;
    };
    let waiter = shared
        .pending
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&id));
    let Some(tx) = waiter else {
        return;
    };

    if let Some(err) = obj.get("error").and_then(Value::as_object) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("LSP request failed")
            .to_string();
        let _ = tx.send(Err(LspError::Rpc { code, message }));
    } else {
        let result = obj.get("result").cloned().unwrap_or(Value::Null);
        let _ = tx.send(Ok(result));
    }
}

fn handle_server_request(shared: &Arc<LspShared>, obj: &serde_json::Map<String, Value>) {
    let method = obj.get("method").and_then(Value::as_str).unwrap_or("");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);

    let result = if method == "workspace/configuration" {
        let count = obj
            .get("params")
            .and_then(|p| p.get("items"))
            .and_then(Value::as_array)
            .map(|a| a.len().max(1))
            .unwrap_or(1);
        let settings = build_settings_object();
        Value::Array(vec![settings; count])
    } else {
        Value::Null
    };

    let reply = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    });

    if let Ok(guard) = shared.writer_tx.lock() {
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(reply);
        }
    }
}

fn handle_notification(shared: &Arc<LspShared>, obj: &serde_json::Map<String, Value>) {
    let method = obj.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(params) = obj.get("params").and_then(Value::as_object) else {
        return;
    };

    if method == "$/progress" {
        handle_progress(shared, params);
    } else if method == "textDocument/publishDiagnostics" {
        handle_published_diagnostics(shared, params);
    }
}

fn handle_progress(shared: &Arc<LspShared>, params: &serde_json::Map<String, Value>) {
    let token = match params.get("token") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let Some(value) = params.get("value").and_then(Value::as_object) else {
        return;
    };
    let kind = value.get("kind").and_then(Value::as_str).unwrap_or("");
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(&token);
    let is_cache_priming = token.to_ascii_lowercase().contains("cachepriming");

    let mut became_warm = false;
    if let Ok(mut state) = shared.progress.lock() {
        state.last_event = Instant::now();
        match kind {
            "begin" => {
                state.saw_progress = true;
                state.active_tokens.insert(token.clone());
                if !title.is_empty() {
                    state.status_detail = title.to_string();
                }
                if is_cache_priming {
                    state.saw_cache_priming_begin = true;
                }
            }
            "report" => {
                state.saw_progress = true;
                if let Some(msg) = value.get("message").and_then(Value::as_str) {
                    if !msg.is_empty()
                        && !state.status_detail.is_empty()
                        && !shared.warm.load(Ordering::Acquire)
                    {
                        let base = state
                            .status_detail
                            .split(':')
                            .next()
                            .unwrap_or(&state.status_detail)
                            .to_string();
                        state.status_detail = format!("{base}: {msg}");
                    }
                }
            }
            "end" => {
                state.active_tokens.remove(&token);
                if is_cache_priming {
                    state.saw_cache_priming_end = true;
                }
                if state.saw_cache_priming_end && state.active_tokens.is_empty() {
                    state.status_detail = "warm".to_string();
                    became_warm = true;
                }
            }
            _ => {}
        }
    }

    if became_warm {
        shared.warm.store(true, Ordering::Release);
        shared.warm_notify.notify_waiters();
    }
}

fn handle_published_diagnostics(shared: &Arc<LspShared>, params: &serde_json::Map<String, Value>) {
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return;
    };
    let Some(arr) = params.get("diagnostics").and_then(Value::as_array) else {
        return;
    };
    let Some(path) = uri_to_path(uri) else {
        return;
    };
    let parsed = parse_diagnostics(&path, arr);
    let key = path_key(&path);
    if let Ok(mut cache) = shared.published_diagnostics.lock() {
        cache.insert(key.clone(), parsed);
    }
    if let Ok(mut raw_cache) = shared.published_raw_diagnostics.lock() {
        raw_cache.insert(key, arr.clone());
    }
}

async fn warmup_fallback_loop(shared: Arc<LspShared>) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if shared.warm.load(Ordering::Acquire) || shared.closed.load(Ordering::Acquire) {
            return;
        }
        let should_mark_warm = if let Ok(mut state) = shared.progress.lock() {
            let since_start = state.started_at.elapsed();
            let since_last = state.last_event.elapsed();
            let ready = (!state.saw_progress
                && state.active_tokens.is_empty()
                && since_start >= Duration::from_secs(5))
                || (state.saw_progress
                    && !state.saw_cache_priming_begin
                    && state.active_tokens.is_empty()
                    && since_last >= Duration::from_secs(6))
                || (state.saw_cache_priming_end
                    && (state.active_tokens.is_empty() || since_last >= Duration::from_secs(3)))
                || (state.active_tokens.is_empty() && since_start >= Duration::from_secs(90));
            if ready {
                state.status_detail = "warm".to_string();
            }
            ready
        } else {
            false
        };

        if should_mark_warm {
            shared.warm.store(true, Ordering::Release);
            shared.warm_notify.notify_waiters();
            return;
        }
    }
}

fn mark_closed(shared: &Arc<LspShared>) {
    shared.closed.store(true, Ordering::Release);
    if let Ok(mut pending) = shared.pending.lock() {
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(LspError::Closed));
        }
    }
    shared.warm_notify.notify_waiters();
}

static RUSTUP_RUST_ANALYZER_CACHE: tokio::sync::OnceCell<Option<PathBuf>> =
    tokio::sync::OnceCell::const_new();

fn default_rust_analyzer_fallback() -> String {
    if cfg!(windows) {
        "rust-analyzer.exe".to_string()
    } else {
        "rust-analyzer".to_string()
    }
}

async fn probe_rustup_rust_analyzer(cwd: Option<&Path>) -> Option<PathBuf> {
    let rustup_bin = if cfg!(windows) { "rustup.exe" } else { "rustup" };
    let mut cmd = Command::new(rustup_bin);
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    cmd.args(["which", "rust-analyzer"]);
    let fallback = default_rust_analyzer_fallback();
    match crate::process_exec::run_bounded_command(
        cmd,
        Duration::from_secs(5),
        crate::process_exec::resolve_pipe_grace(),
    )
    .await
    {
        Ok(out) if !out.timed_out && out.exit_code == 0 => {
            let candidate = out.stdout.lines().next().unwrap_or("").trim();
            if !candidate.is_empty() && Path::new(candidate).is_file() {
                return Some(PathBuf::from(candidate));
            }
            eprintln!(
                "[rust-backend] 'rustup which rust-analyzer' returned invalid path '{candidate}'; falling back to '{fallback}'"
            );
            None
        }
        Ok(out) if out.timed_out => {
            eprintln!(
                "[rust-backend] 'rustup which rust-analyzer' timed out after 5s; falling back to '{fallback}'"
            );
            None
        }
        Ok(out) => {
            let detail = out.stderr.trim();
            eprintln!(
                "[rust-backend] 'rustup which rust-analyzer' failed (exit {}): {}; falling back to '{fallback}'",
                out.exit_code,
                if detail.is_empty() { "no stderr" } else { detail }
            );
            None
        }
        Err(e) => {
            eprintln!(
                "[rust-backend] failed to execute 'rustup which rust-analyzer': {e}; falling back to '{fallback}'"
            );
            None
        }
    }
}

/// Resolves the direct `rust-analyzer` binary path (honoring `MCP_RUST_ANALYZER_BIN`, otherwise
/// running `rustup which rust-analyzer` once with a timeout and caching it so Windows Job Object
/// termination reaches the real language server rather than a `rustup` proxy).
pub async fn resolve_rust_analyzer_binary() -> String {
    resolve_rust_analyzer_binary_for(None).await
}

async fn resolve_rust_analyzer_binary_for(cwd: Option<&Path>) -> String {
    if let Ok(env_bin) = std::env::var("MCP_RUST_ANALYZER_BIN") {
        let trimmed = env_bin.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            return trimmed.to_string();
        }
    }
    let cached = RUSTUP_RUST_ANALYZER_CACHE
        .get_or_init(|| async move { probe_rustup_rust_analyzer(cwd).await })
        .await;
    if let Some(path) = cached {
        return path.to_string_lossy().into_owned();
    }
    default_rust_analyzer_fallback()
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
