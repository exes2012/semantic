//! Async LSP client for `typescript-language-server --stdio` with project-local `tsserver.js` resolution.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use rust_backend::protocol::{
    parse_diagnostics, read_frame, write_frame, RustDiagnostic,
};
use rust_backend::uri::{normalize_path, path_key, path_to_uri, uri_to_path};
use serde_json::{json, Value};
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex, Notify};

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

struct OpenDocState {
    path: PathBuf,
    uri: String,
    mtime: SystemTime,
    len: u64,
    content_hash: u64,
    synced_at: Instant,
    version: i32,
}

struct SharedState {
    stdin: Mutex<ChildStdin>,
    child: Mutex<Option<Child>>,
    next_id: AtomicI64,
    pending: StdMutex<HashMap<i64, oneshot::Sender<Result<Value, TsLspError>>>>,
    open_docs: Mutex<HashMap<String, OpenDocState>>,
    diagnostics: StdMutex<HashMap<String, Vec<RustDiagnostic>>>,
    raw_diagnostics: StdMutex<HashMap<String, Vec<Value>>>,
    diag_push_counts: StdMutex<HashMap<String, u32>>,
    diag_notify: Notify,
    warm: AtomicBool,
    dead: AtomicBool,
    warm_notify: Notify,
    workspace_root: PathBuf,
}

#[derive(Clone)]
pub struct TsLspClient {
    shared: Arc<SharedState>,
}

/// Locates project-local `node_modules/typescript/lib/tsserver.js` (checking workspace root + up to 2 parents).
pub fn find_local_tsserver_path(workspace_root: &Path) -> Option<PathBuf> {
    let mut cur = Some(workspace_root);
    for _ in 0..3 {
        let Some(dir) = cur else { break };
        let candidate = dir
            .join("node_modules")
            .join("typescript")
            .join("lib")
            .join("tsserver.js");
        if candidate.is_file() {
            return Some(candidate);
        }
        cur = dir.parent();
    }
    None
}

/// Resolves `typescript-language-server` CLI JS entrypoint (so we spawn `node.exe` directly with clean kill).
fn resolve_tsls_command(workspace_root: &Path) -> Result<(String, Vec<String>), TsLspError> {
    // 1. Project-local node_modules
    let mut cur = Some(workspace_root);
    for _ in 0..3 {
        let Some(dir) = cur else { break };
        for rel in [
            "node_modules/typescript-language-server/lib/cli.mjs",
            "node_modules/typescript-language-server/lib/cli.js",
        ] {
            let p = dir.join(rel);
            if p.is_file() {
                return Ok((
                    node_binary().to_string(),
                    vec![p.to_string_lossy().into_owned(), "--stdio".to_string()],
                ));
            }
        }
        cur = dir.parent();
    }

    // 2. Global npm installation on Windows (`%APPDATA%\npm\node_modules\typescript-language-server\lib\cli.mjs`)
    #[cfg(windows)]
    if let Ok(appdata) = std::env::var("APPDATA") {
        for rel in [
            "npm/node_modules/typescript-language-server/lib/cli.mjs",
            "npm/node_modules/typescript-language-server/lib/cli.js",
        ] {
            let p = PathBuf::from(&appdata).join(rel);
            if p.is_file() {
                return Ok((
                    node_binary().to_string(),
                    vec![p.to_string_lossy().into_owned(), "--stdio".to_string()],
                ));
            }
        }
    }

    // 3. Fallback to PATH wrapper
    #[cfg(windows)]
    {
        Ok((
            "cmd.exe".to_string(),
            vec![
                "/C".to_string(),
                "typescript-language-server.cmd".to_string(),
                "--stdio".to_string(),
            ],
        ))
    }
    #[cfg(not(windows))]
    {
        Ok((
            "typescript-language-server".to_string(),
            vec!["--stdio".to_string()],
        ))
    }
}

fn node_binary() -> &'static str {
    if cfg!(windows) {
        "node.exe"
    } else {
        "node"
    }
}

/// Discovers up to 3 representative entry `.ts` files to seed `tsserver` so all `tsconfig` projects
/// (e.g. `tsconfig.app.json`, `apps/web/tsconfig.app.json`, `apps/web-kit/tsconfig.app.json`) load immediately.
fn find_seed_ts_files(workspace_root: &Path) -> Vec<PathBuf> {
    let mut seeds = Vec::new();
    let candidates = [
        "src/main.ts",
        "src/index.ts",
        "src/app/app.component.ts",
        "src/app/app.ts",
        "apps/web/src/main.ts",
        "apps/web-kit/src/main.ts",
    ];
    for rel in candidates {
        let p = workspace_root.join(rel);
        if p.is_file() {
            seeds.push(p);
            if seeds.len() >= 3 {
                return seeds;
            }
        }
    }
    if !seeds.is_empty() {
        return seeds;
    }
    // Generic fallback: first 2 non-spec `.ts` files under `src/` or `apps/` or `libs/` or root.
    for dir_name in ["src", "apps", "libs", "."] {
        let base = if dir_name == "." {
            workspace_root.to_path_buf()
        } else {
            workspace_root.join(dir_name)
        };
        if !base.is_dir() {
            continue;
        }
        let walker = ignore::WalkBuilder::new(&base)
            .max_depth(Some(4))
            .hidden(true)
            .git_ignore(true)
            .build();
        for entry in walker.flatten() {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let p = entry.path();
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_ascii_lowercase();
                if (lower.ends_with(".ts") || lower.ends_with(".tsx"))
                    && !lower.ends_with(".d.ts")
                    && !lower.ends_with(".spec.ts")
                    && !lower.ends_with(".test.ts")
                {
                    seeds.push(p.to_path_buf());
                    if seeds.len() >= 2 {
                        return seeds;
                    }
                }
            }
        }
    }
    seeds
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
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TsLspError::Io("Failed to open TS LSP stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TsLspError::Io("Failed to open TS LSP stdout".to_string()))?;

        let shared = Arc::new(SharedState {
            stdin: Mutex::new(stdin),
            child: Mutex::new(Some(child)),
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

        let client = Self {
            shared: Arc::clone(&shared),
        };

        // Reader task
        let reader_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_frame(&mut reader).await {
                Self::handle_incoming(&reader_shared, msg).await;
            }
            reader_shared.dead.store(true, Ordering::Release);
            reader_shared.warm_notify.notify_waiters();
            let waiters: Vec<_> = {
                let mut guard = reader_shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.drain().map(|(_, tx)| tx).collect()
            };
            for tx in waiters {
                let _ = tx.send(Err(TsLspError::Closed));
            }
        });

        // Background handshake + project seeding
        let init_client = client.clone();
        tokio::spawn(async move {
            if init_client.initialize_and_seed().await.is_ok() {
                init_client.shared.warm.store(true, Ordering::Release);
            } else {
                init_client.shared.dead.store(true, Ordering::Release);
            }
            init_client.shared.warm_notify.notify_waiters();
        });

        Ok(client)
    }

    async fn initialize_and_seed(&self) -> Result<(), TsLspError> {
        let root_uri = path_to_uri(&normalize_path(&self.shared.workspace_root));
        let mut init_opts = json!({
            "preferences": {
                "includeCompletionsForModuleExports": true,
                "importModuleSpecifierPreference": "non-relative",
                "includePackageJsonAutoImports": "auto"
            }
        });
        if let Some(tsserver) = find_local_tsserver_path(&self.shared.workspace_root) {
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

        let _ = self
            .send_request_timeout("initialize", Some(init_params), Duration::from_secs(20))
            .await?;
        self.send_notification("initialized", Some(json!({})))
            .await?;

        // Seed entry TS files so tsserver loads tsconfig projects and path aliases immediately.
        let seeds = find_seed_ts_files(&self.shared.workspace_root);
        for seed in seeds {
            let _ = self.sync_document(&seed).await;
        }
        // Trigger one fast workspace/symbol probe to wait for tsserver project graph init.
        let _ = self
            .send_request_timeout("workspace/symbol", Some(json!({ "query": "" })), Duration::from_secs(12))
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
            let mut stdin = shared.stdin.lock().await;
            let _ = write_frame(&mut *stdin, &reply).await;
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
        self.shared.warm.load(Ordering::Acquire) && !self.is_dead()
    }

    pub fn is_dead(&self) -> bool {
        self.shared.dead.load(Ordering::Acquire)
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
            let _ = tokio::time::timeout(rem, self.shared.warm_notify.notified()).await;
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
        if self.is_dead() {
            return Err(TsLspError::Closed);
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(id, tx);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params.unwrap_or(Value::Null),
        });
        {
            let mut stdin = self.shared.stdin.lock().await;
            if let Err(e) = write_frame(&mut *stdin, &frame).await {
                let mut guard = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&id);
                return Err(TsLspError::Io(e.to_string()));
            }
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(TsLspError::Closed),
            Err(_) => {
                let mut guard = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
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
        if self.is_dead() {
            return Err(TsLspError::Closed);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params.unwrap_or(Value::Null),
        });
        let mut stdin = self.shared.stdin.lock().await;
        write_frame(&mut *stdin, &frame)
            .await
            .map_err(|e| TsLspError::Io(e.to_string()))
    }

    pub async fn sync_document(&self, path: &Path) -> Result<(String, bool), TsLspError> {
        let canonical = normalize_path(path);
        let uri = path_to_uri(&canonical);
        let key = path_key(&canonical);

        let Ok(meta) = tokio::fs::metadata(&canonical).await else {
            return Ok((uri, false));
        };
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let len = meta.len();

        let mut docs = self.shared.open_docs.lock().await;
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

            if let Ok(mut counts) = self.shared.diag_push_counts.lock() {
                counts.insert(key, 0);
            }
            self.send_notification(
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

        if let Ok(mut counts) = self.shared.diag_push_counts.lock() {
            counts.insert(key, 0);
        }
        self.send_notification(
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
            let docs = self.shared.open_docs.lock().await;
            docs.values().map(|d| d.path.clone()).collect()
        };
        for p in paths {
            let _ = self.sync_document(&p).await;
        }
    }

    pub async fn opened_doc_paths(&self) -> Vec<PathBuf> {
        let docs = self.shared.open_docs.lock().await;
        docs.values().map(|d| d.path.clone()).collect()
    }

    /// Syncs `path` and waits cleanly for fresh semantic `publishDiagnostics` from `tsserver`
    /// whenever the document was opened/edited since the last diagnostic push.
    pub async fn get_diagnostics(&self, path: &Path) -> Result<Vec<RustDiagnostic>, TsLspError> {
        let _ = self.sync_document(path).await?;
        let key = path_key(&normalize_path(path));
        let push_count = || -> u32 {
            self.shared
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
                let _ = tokio::time::timeout(rem, self.shared.diag_notify.notified()).await;
            }
        }
        // tsserver pushes syntax diagnostics first (often empty), then semantic diagnostics (TS2304/TS2339) ~150-400ms later.
        if push_count() < 2 {
            let deadline = Instant::now() + Duration::from_millis(450);
            while push_count() < 2 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let _ = tokio::time::timeout(rem, self.shared.diag_notify.notified()).await;
            }
        }
        let guard = self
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
            .shared
            .raw_diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(&key).cloned().unwrap_or_default())
    }

    pub fn get_all_cached_diagnostics(&self) -> Vec<RustDiagnostic> {
        let guard = self
            .shared
            .diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.values().flatten().cloned().collect()
    }

    pub async fn shutdown(&self) {
        if !self.is_dead() {
            let _ = self
                .send_request_timeout("shutdown", None, Duration::from_secs(2))
                .await;
            let _ = self.send_notification("exit", None).await;
        }
        self.shared.dead.store(true, Ordering::Release);
        let mut child_guard = self.shared.child.lock().await;
        if let Some(ref mut ch) = *child_guard {
            let _ = ch.kill().await;
        }
        *child_guard = None;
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
