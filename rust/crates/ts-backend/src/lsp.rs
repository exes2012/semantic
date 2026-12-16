//! Async LSP client for `typescript-language-server --stdio` with project-local `tsserver.js` resolution.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rust_backend::job::WindowsJobObject;
use rust_backend::protocol::{
    parse_diagnostics, read_frame, write_frame, RustDiagnostic,
};
use rust_backend::uri::{normalize_path, path_key, path_to_uri, uri_to_path};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex, Notify};
use tokio::task::JoinHandle;

use crate::lsp_docs::OpenDocState;
pub use crate::lsp_resolve::find_local_tsserver_path;
use crate::lsp_resolve::{find_seed_ts_files, resolve_tsls_command};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub enum TsLspError {
    NotFound(String),
    Io(String),
    Timeout(String),
    Rpc(i64, String),
    Closed,
}

impl std::fmt::Display for TsLspError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::Io(m) | Self::Timeout(m) => write!(f, "{m}"),
            Self::Rpc(c, m) => write!(f, "TS LSP error {c}: {m}"),
            Self::Closed => write!(f, "typescript-language-server connection closed"),
        }
    }
}

type BoxedWriter = Box<dyn AsyncWrite + Send + Unpin>;

pub(crate) struct SharedState {
    pub(crate) stdin: Mutex<Option<BoxedWriter>>,
    pub(crate) next_id: AtomicI64,
    pub(crate) pending: StdMutex<HashMap<i64, oneshot::Sender<Result<Value, TsLspError>>>>,
    pub(crate) open_docs: Mutex<HashMap<String, OpenDocState>>,
    pub(crate) diagnostics: StdMutex<HashMap<String, Vec<RustDiagnostic>>>,
    pub(crate) raw_diagnostics: StdMutex<HashMap<String, Vec<Value>>>,
    pub(crate) diag_push_counts: StdMutex<HashMap<String, u32>>,
    pub(crate) diag_notify: Notify,
    pub(crate) warm: AtomicBool,
    pub(crate) dead: AtomicBool,
    pub(crate) warm_notify: Notify,
    pub(crate) workspace_root: PathBuf,
}

struct ProcessState {
    child: Option<Child>,
    job: Option<WindowsJobObject>,
    reader_task: Option<JoinHandle<()>>,
    init_task: Option<JoinHandle<()>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShutdownPhase {
    GracefulRpc,
    AbortTasks,
    CloseJob,
    KillChild,
}

#[cfg(test)]
type ShutdownObserver = Arc<dyn Fn(ShutdownPhase) + Send + Sync>;

/// Owned solely by `TsLspClient` (never captured by background reader/init tasks),
/// so dropping the last `TsLspClient` immediately aborts background tasks, closes the
/// Windows Job Object (`KILL_ON_JOB_CLOSE`), and kills the child process.
pub(crate) struct TsLspOwner {
    pub(crate) shared: Arc<SharedState>,
    process: StdMutex<ProcessState>,
    shutdown_lock: Mutex<()>,
    shut_down: AtomicBool,
    #[cfg(test)]
    shutdown_observer: StdMutex<Option<ShutdownObserver>>,
}

impl TsLspOwner {
    fn force_cleanup_process(&self) {
        mark_dead_and_drain(&self.shared);
        if let Ok(mut stdin_guard) = self.shared.stdin.try_lock() {
            *stdin_guard = None;
        }
        if let Ok(mut proc_state) = self.process.lock() {
            if let Some(h) = proc_state.init_task.take() {
                h.abort();
            }
            if let Some(h) = proc_state.reader_task.take() {
                h.abort();
            }
            // Close the Windows Job Object first to tear down the process tree, then kill direct child.
            let _job = proc_state.job.take();
            drop(_job);
            if let Some(mut child) = proc_state.child.take() {
                let _ = child.start_kill();
            }
        }
    }
}

impl Drop for TsLspOwner {
    fn drop(&mut self) {
        self.force_cleanup_process();
    }
}

#[derive(Clone)]
pub struct TsLspClient {
    pub(crate) owner: Arc<TsLspOwner>,
}

fn mark_dead_and_drain(shared: &Arc<SharedState>) {
    shared.dead.store(true, Ordering::Release);
    shared.warm_notify.notify_waiters();
    let waiters: Vec<_> = {
        let mut guard = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiters {
        let _ = tx.send(Err(TsLspError::Closed));
    }
}

impl TsLspClient {
    pub fn spawn(workspace_root: PathBuf) -> Result<Self, TsLspError> {
        let (prog, args) = resolve_tsls_command(&workspace_root)?;
        let mut cmd = Command::new(&prog);
        cmd.args(&args)
            .current_dir(&workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd.spawn().map_err(|e| {
            TsLspError::NotFound(format!(
                "Failed to spawn typescript-language-server ({prog}): {e}. Install via `npm i -g typescript-language-server typescript`."
            ))
        })?;

        // Bind to a dedicated Windows Job Object (`KILL_ON_JOB_CLOSE`) so Node,
        // `tsserver.js`, and `typingsInstaller` grandchildren terminate with the client.
        let job = WindowsJobObject::new();
        match job.as_ref() {
            Some(j) => {
                if !j.attach_child(&child) {
                    eprintln!(
                        "[ts-backend] warning: failed to attach TS LSP ({prog}, pid={:?}) to Windows Job Object",
                        child.id()
                    );
                }
            }
            None if cfg!(windows) => {
                eprintln!(
                    "[ts-backend] warning: Windows Job Object unavailable for TS LSP ({prog}, pid={:?})",
                    child.id()
                );
            }
            None => {}
        }

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TsLspError::Io("Failed to open TS LSP stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TsLspError::Io("Failed to open TS LSP stdout".to_string()))?;

        Ok(Self::start_with_streams_inner(
            workspace_root,
            stdout,
            stdin,
            Some(child),
            job,
            true,
        ))
    }

    #[cfg(test)]
    pub(crate) fn start_with_streams<R, W>(
        workspace_root: PathBuf,
        reader: R,
        writer: W,
        child: Option<Child>,
        job: Option<WindowsJobObject>,
        run_init: bool,
    ) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::start_with_streams_inner(workspace_root, reader, writer, child, job, run_init)
    }

    fn start_with_streams_inner<R, W>(
        workspace_root: PathBuf,
        reader: R,
        writer: W,
        child: Option<Child>,
        job: Option<WindowsJobObject>,
        run_init: bool,
    ) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let shared = Arc::new(SharedState {
            stdin: Mutex::new(Some(Box::new(writer))),
            next_id: AtomicI64::new(1),
            pending: StdMutex::new(HashMap::new()),
            open_docs: Mutex::new(HashMap::new()),
            diagnostics: StdMutex::new(HashMap::new()),
            raw_diagnostics: StdMutex::new(HashMap::new()),
            diag_push_counts: StdMutex::new(HashMap::new()),
            diag_notify: Notify::new(),
            warm: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            warm_notify: Notify::new(),
            workspace_root,
        });

        // Reader task captures ONLY `Arc<SharedState>`, never `TsLspOwner`.
        let reader_shared = Arc::clone(&shared);
        let reader_handle = tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            while let Ok(Some(msg)) = read_frame(&mut buf_reader).await {
                Self::handle_incoming(&reader_shared, msg).await;
            }
            mark_dead_and_drain(&reader_shared);
        });

        // Background handshake + project seeding also captures ONLY `Arc<SharedState>`.
        let init_handle = if run_init {
            let init_shared = Arc::clone(&shared);
            Some(tokio::spawn(async move {
                if Self::initialize_and_seed_shared(&init_shared).await.is_ok() {
                    init_shared.warm.store(true, Ordering::Release);
                } else {
                    mark_dead_and_drain(&init_shared);
                }
                init_shared.warm_notify.notify_waiters();
            }))
        } else {
            None
        };

        Self {
            owner: Arc::new(TsLspOwner {
                shared,
                process: StdMutex::new(ProcessState {
                    child,
                    job,
                    reader_task: Some(reader_handle),
                    init_task: init_handle,
                }),
                shutdown_lock: Mutex::new(()),
                shut_down: AtomicBool::new(false),
                #[cfg(test)]
                shutdown_observer: StdMutex::new(None),
            }),
        }
    }

    async fn initialize_and_seed_shared(shared: &Arc<SharedState>) -> Result<(), TsLspError> {
        let root_uri = path_to_uri(&normalize_path(&shared.workspace_root));
        let mut init_opts = json!({
            "preferences": {
                "includeCompletionsForModuleExports": true,
                "importModuleSpecifierPreference": "non-relative",
                "includePackageJsonAutoImports": "auto"
            }
        });
        if let Some(tsserver) = find_local_tsserver_path(&shared.workspace_root) {
            init_opts["tsserver"] = json!({ "path": tsserver.to_string_lossy() });
        }

        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": "workspace" }],
            "initializationOptions": init_opts,
            "capabilities": {
                "workspace": {
                    "applyEdit": true,
                    "workspaceEdit": { "documentChanges": true },
                    "symbol": { "symbolKind": { "valueSet": (1..=26).collect::<Vec<u32>>() } }
                },
                "textDocument": {
                    "synchronization": { "didSave": true },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "references": { "dynamicRegistration": false },
                    "implementation": { "linkSupport": true },
                    "definition": { "linkSupport": true },
                    "rename": { "prepareSupport": true },
                    "publishDiagnostics": { "relatedInformation": true },
                    "codeAction": {
                        "dataSupport": true,
                        "resolveSupport": { "properties": ["edit"] },
                        "codeActionLiteralSupport": {
                            "codeActionKind": {
                                "valueSet": ["quickfix", "refactor", "source", "source.organizeImports"]
                            }
                        }
                    }
                }
            }
        });

        let _ = Self::send_request_timeout_shared(
            shared,
            "initialize",
            Some(init_params),
            Duration::from_secs(20),
        )
        .await?;
        Self::send_notification_shared(shared, "initialized", Some(json!({}))).await?;

        // Seed entry TS files so tsserver loads tsconfig projects and path aliases immediately.
        let seeds = find_seed_ts_files(&shared.workspace_root);
        for seed in seeds {
            let _ = Self::sync_document_shared(shared, &seed).await;
        }
        // Trigger one fast workspace/symbol probe to wait for tsserver project graph init.
        let _ = Self::send_request_timeout_shared(
            shared,
            "workspace/symbol",
            Some(json!({ "query": "" })),
            Duration::from_secs(12),
        )
        .await;
        Ok(())
    }

    async fn handle_incoming(shared: &Arc<SharedState>, msg: Value) {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();

        // Response to our outgoing request
        if method.is_none() {
            if let Some(id_num) = id.as_ref().and_then(Value::as_i64) {
                let tx = {
                    let mut guard = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                    guard.remove(&id_num)
                };
                if let Some(tx) = tx {
                    if let Some(err) = msg.get("error") {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                        let message = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("LSP error")
                            .to_string();
                        let _ = tx.send(Err(TsLspError::Rpc(code, message)));
                    } else {
                        let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            return;
        }

        // Server-to-client request -> reply cleanly so server never stalls!
        if let Some(req_id) = id {
            let reply = match method {
                Some("workspace/configuration") => {
                    let count = msg
                        .get("params")
                        .and_then(|p| p.get("items"))
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(1);
                    json!({ "jsonrpc": "2.0", "id": req_id, "result": vec![json!({}); count] })
                }
                _ => json!({ "jsonrpc": "2.0", "id": req_id, "result": Value::Null }),
            };
            let mut stdin_guard = shared.stdin.lock().await;
            if let Some(ref mut stdin) = *stdin_guard {
                let _ = write_frame(stdin, &reply).await;
            }
            return;
        }

        // Notification from server
        if method == Some("textDocument/publishDiagnostics") {
            if let Some(params) = msg.get("params") {
                if let Some(uri) = params.get("uri").and_then(Value::as_str) {
                    if let Some(path) = uri_to_path(uri) {
                        let key = path_key(&path);
                        let raw_arr = params
                            .get("diagnostics")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let parsed = parse_diagnostics(&path, &raw_arr);
                        if let Ok(mut guard) = shared.diagnostics.lock() {
                            guard.insert(key.clone(), parsed);
                        }
                        if let Ok(mut guard) = shared.raw_diagnostics.lock() {
                            guard.insert(key.clone(), raw_arr);
                        }
                        if let Ok(mut counts) = shared.diag_push_counts.lock() {
                            *counts.entry(key).or_insert(0) += 1;
                        }
                        shared.diag_notify.notify_waiters();
                    }
                }
            }
        }
    }

    pub fn is_warm(&self) -> bool {
        self.owner.shared.warm.load(Ordering::Acquire) && !self.is_dead()
    }

    pub fn is_dead(&self) -> bool {
        self.owner.shared.dead.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn child_pid(&self) -> Option<u32> {
        self.owner
            .process
            .lock()
            .ok()
            .and_then(|p| p.child.as_ref().and_then(Child::id))
    }

    #[cfg(test)]
    pub(crate) fn weak_shared(&self) -> std::sync::Weak<SharedState> {
        Arc::downgrade(&self.owner.shared)
    }

    #[cfg(test)]
    pub(crate) fn mark_dead_for_test(&self) {
        mark_dead_and_drain(&self.owner.shared);
    }

    #[cfg(test)]
    pub(crate) fn set_shutdown_observer(&self, hook: ShutdownObserver) {
        if let Ok(mut guard) = self.owner.shutdown_observer.lock() {
            *guard = Some(hook);
        }
    }

    #[cfg(test)]
    fn notify_shutdown_phase(&self, phase: ShutdownPhase) {
        if let Ok(guard) = self.owner.shutdown_observer.lock() {
            if let Some(ref hook) = *guard {
                hook(phase);
            }
        }
    }

    pub async fn wait_for_warm(&self, timeout: Duration) -> bool {
        if self.is_warm() {
            return true;
        }
        if self.is_dead() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        while !self.is_warm() && !self.is_dead() {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let _ = tokio::time::timeout(rem, self.owner.shared.warm_notify.notified()).await;
        }
        self.is_warm()
    }

    pub async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, TsLspError> {
        self.send_request_timeout(method, params, Duration::from_secs(20))
            .await
    }

    pub async fn send_request_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, TsLspError> {
        Self::send_request_timeout_shared(&self.owner.shared, method, params, timeout).await
    }

    async fn send_request_timeout_shared(
        shared: &Arc<SharedState>,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, TsLspError> {
        if shared.dead.load(Ordering::Acquire) {
            return Err(TsLspError::Closed);
        }
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(id, tx);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params.unwrap_or(Value::Null),
        });
        {
            let mut stdin_guard = shared.stdin.lock().await;
            let Some(stdin) = stdin_guard.as_mut() else {
                let mut guard = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&id);
                return Err(TsLspError::Closed);
            };
            if let Err(e) = write_frame(stdin, &frame).await {
                let mut guard = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&id);
                return Err(TsLspError::Io(e.to_string()));
            }
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(TsLspError::Closed),
            Err(_) => {
                let mut guard = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&id);
                Err(TsLspError::Timeout(format!(
                    "TS LSP request '{method}' timed out after {}s",
                    timeout.as_secs()
                )))
            }
        }
    }

    pub async fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), TsLspError> {
        Self::send_notification_shared(&self.owner.shared, method, params).await
    }

    pub(crate) async fn send_notification_shared(
        shared: &Arc<SharedState>,
        method: &str,
        params: Option<Value>,
    ) -> Result<(), TsLspError> {
        if shared.dead.load(Ordering::Acquire) {
            return Err(TsLspError::Closed);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params.unwrap_or(Value::Null),
        });
        let mut stdin_guard = shared.stdin.lock().await;
        let Some(stdin) = stdin_guard.as_mut() else {
            return Err(TsLspError::Closed);
        };
        write_frame(stdin, &frame)
            .await
            .map_err(|e| TsLspError::Io(e.to_string()))
    }

    /// Gracefully stops the TS LSP (short `shutdown`/`exit` RPC), aborts reader/init tasks
    /// so `SharedState` is released, closes the Windows Job Object (killing `tsserver.js` /
    /// `typingsInstaller` / `node.exe` tree), and kills/reaps the direct child.
    pub async fn shutdown(&self) {
        let _guard = self.owner.shutdown_lock.lock().await;
        if self.owner.shut_down.load(Ordering::Acquire) {
            return;
        }

        let init_task = self
            .owner
            .process
            .lock()
            .ok()
            .and_then(|mut p| p.init_task.take());
        if let Some(h) = init_task {
            h.abort();
            let _ = tokio::time::timeout(Duration::from_millis(100), h).await;
        }

        if !self.is_dead() {
            #[cfg(test)]
            self.notify_shutdown_phase(ShutdownPhase::GracefulRpc);
            let _ = self
                .send_request_timeout("shutdown", None, Duration::from_millis(1000))
                .await;
            let _ = tokio::time::timeout(
                Duration::from_millis(300),
                self.send_notification("exit", None),
            )
            .await;
        }

        mark_dead_and_drain(&self.owner.shared);

        if let Ok(mut stdin_guard) =
            tokio::time::timeout(Duration::from_millis(200), self.owner.shared.stdin.lock()).await
        {
            *stdin_guard = None;
        }

        let (reader_task, job, child) = {
            if let Ok(mut p) = self.owner.process.lock() {
                (p.reader_task.take(), p.job.take(), p.child.take())
            } else {
                (None, None, None)
            }
        };

        #[cfg(test)]
        self.notify_shutdown_phase(ShutdownPhase::AbortTasks);
        if let Some(h) = reader_task {
            h.abort();
            let _ = tokio::time::timeout(Duration::from_millis(200), h).await;
        }

        #[cfg(test)]
        self.notify_shutdown_phase(ShutdownPhase::CloseJob);
        drop(job);

        #[cfg(test)]
        self.notify_shutdown_phase(ShutdownPhase::KillChild);
        if let Some(mut ch) = child {
            let _ = ch.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), ch.wait()).await;
        }

        self.owner.shut_down.store(true, Ordering::Release);
    }

    pub(crate) fn force_kill_sync(&self) {
        self.owner.force_cleanup_process();
        self.owner.shut_down.store(true, Ordering::Release);
    }
}

#[cfg(test)]
#[path = "lsp_tests.rs"]
mod tests;
