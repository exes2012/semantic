//! Core `TsWorkspaceBackend` state, lifecycle management, and 8-tool request dispatch.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rust_backend::uri::{normalize_path, path_key};
use rust_backend::AgentResult;
use serde_json::{json, Value};

use crate::lsp::{find_local_tsserver_path, TsLspClient};

#[derive(Debug, Clone)]
pub(crate) struct PendingTsTransaction {
    pub label: String,
    pub prepared_files: Vec<(PathBuf, String)>,
    pub originals: Vec<(PathBuf, String)>,
    pub created_files: Vec<PathBuf>,
    pub old_name: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct UndoTsTransaction {
    pub id: String,
    pub label: String,
    pub originals: Vec<(PathBuf, String)>,
    pub created_files: Vec<PathBuf>,
}

pub(crate) struct TsBackendInner {
    pub workspace_root: PathBuf,
    pub lsp: StdMutex<Option<TsLspClient>>,
    pub last_error: StdMutex<Option<String>>,
    pub mutation_lock: tokio::sync::Mutex<()>,
    pub pending_txs: StdMutex<HashMap<String, PendingTsTransaction>>,
    pub undo_stack: StdMutex<Vec<UndoTsTransaction>>,
    pub recently_modified: StdMutex<HashMap<String, (PathBuf, Instant)>>,
    pub tx_counter: AtomicU64,
}

#[derive(Clone)]
pub struct TsWorkspaceBackend {
    pub(crate) inner: Arc<TsBackendInner>,
}

impl TsWorkspaceBackend {
    pub fn new(workspace_root: PathBuf) -> Self {
        let canonical = normalize_path(&workspace_root);
        Self {
            inner: Arc::new(TsBackendInner {
                workspace_root: canonical,
                lsp: StdMutex::new(None),
                last_error: StdMutex::new(None),
                mutation_lock: tokio::sync::Mutex::new(()),
                pending_txs: StdMutex::new(HashMap::new()),
                undo_stack: StdMutex::new(Vec::new()),
                recently_modified: StdMutex::new(HashMap::new()),
                tx_counter: AtomicU64::new(1),
            }),
        }
    }

    pub fn workspace_root(&self) -> &Path {
        &self.inner.workspace_root
    }

    pub fn start_warmup(&self) {
        let _ = self.current_lsp_or_respawn();
    }

    pub fn is_warm(&self) -> bool {
        let guard = self.inner.lsp.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().is_some_and(TsLspClient::is_warm)
    }

    pub(crate) fn current_lsp_or_respawn(&self) -> Option<TsLspClient> {
        let mut guard = self.inner.lsp.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref c) = *guard {
            if !c.is_dead() {
                return Some(c.clone());
            }
        }
        match TsLspClient::spawn(self.inner.workspace_root.clone()) {
            Ok(client) => {
                *guard = Some(client.clone());
                if let Ok(mut err) = self.inner.last_error.lock() {
                    *err = None;
                }
                Some(client)
            }
            Err(e) => {
                if let Ok(mut err) = self.inner.last_error.lock() {
                    *err = Some(e.to_string());
                }
                None
            }
        }
    }

    pub(crate) async fn ensure_lsp_ready(&self, timeout: Duration) -> Result<TsLspClient, String> {
        let Some(client) = self.current_lsp_or_respawn() else {
            let msg = self
                .inner
                .last_error
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "typescript-language-server unavailable.".to_string());
            return Err(msg);
        };
        if client.wait_for_warm(timeout).await {
            Ok(client)
        } else {
            Err("typescript-language-server is still warming up or failed to initialize.".to_string())
        }
    }

    pub(crate) async fn try_get_warm_lsp_briefly(&self) -> Option<TsLspClient> {
        let client = self.current_lsp_or_respawn()?;
        if client.is_warm() || client.wait_for_warm(Duration::from_secs(4)).await {
            Some(client)
        } else {
            None
        }
    }

    pub async fn shutdown(&self) {
        let client = {
            let mut guard = self.inner.lsp.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(c) = client {
            c.shutdown().await;
        }
    }

    pub(crate) fn relative_path(&self, path: &Path) -> String {
        let norm = normalize_path(path);
        if let Ok(rel) = norm.strip_prefix(&self.inner.workspace_root) {
            return rel.to_string_lossy().replace('\\', "/");
        }
        let root_str = self
            .inner
            .workspace_root
            .to_string_lossy()
            .replace('\\', "/");
        let p_str = norm.to_string_lossy().replace('\\', "/");
        if p_str
            .to_ascii_lowercase()
            .starts_with(&root_str.to_ascii_lowercase())
        {
            let rest = &p_str[root_str.len()..];
            return rest.trim_start_matches('/').to_string();
        }
        p_str
    }

    pub(crate) fn record_modified(&self, full_path: &Path) {
        if let Ok(mut guard) = self.inner.recently_modified.lock() {
            guard.insert(path_key(full_path), (full_path.to_path_buf(), Instant::now()));
        }
    }

    pub async fn handle_tool(&self, tool: &str, params: Value) -> AgentResult {
        match tool.to_ascii_lowercase().as_str() {
            "search" => self.handle_search(&params).await,
            "read" => self.handle_read(&params).await,
            "refactor" => self.handle_refactor(&params).await,
            "cleanup" => self.handle_cleanup(&params).await,
            "verify" => self.handle_verify(&params).await,
            "build" => self.handle_build(&params).await,
            "context" => self.handle_context(&params).await,
            "workspace" => self.handle_workspace(&params).await,
            other => AgentResult::error(format!("Unsupported TypeScript tool: '{other}'.")),
        }
    }

    async fn handle_workspace(&self, params: &Value) -> AgentResult {
        let action = get_str(params, "action")
            .unwrap_or("status")
            .to_ascii_lowercase();
        let has_local_ts = find_local_tsserver_path(&self.inner.workspace_root).is_some();
        let has_angular = self.inner.workspace_root.join("angular.json").is_file()
            || self.inner.workspace_root.join("nx.json").is_file();
        match action.as_str() {
            "reload" => {
                self.shutdown().await;
                self.start_warmup();
                AgentResult::ok(
                    "TypeScript/Angular LSP reloaded.",
                    json!({ "reloaded": true, "warm": self.is_warm() }),
                )
            }
            "shutdown" => {
                self.shutdown().await;
                AgentResult::ok("TypeScript/Angular LSP stopped.", json!({ "stopped": true }))
            }
            _ => AgentResult::ok(
                format!(
                    "TypeScript/Angular backend ({}, localTsServer={has_local_ts}, angular={has_angular}).",
                    if self.is_warm() { "warm" } else { "cold" }
                ),
                json!({
                    "backend": "typescript-language-server",
                    "workspaceRoot": self.inner.workspace_root.display().to_string(),
                    "warm": self.is_warm(),
                    "localTsServer": has_local_ts,
                    "angular": has_angular,
                }),
            ),
        }
    }
}

pub(crate) fn get_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

pub(crate) fn get_arg_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)))
        .and_then(Value::as_str)
}

pub(crate) fn get_usize(params: &Value, key: &str) -> Option<usize> {
    params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
}

pub(crate) fn get_bool(params: &Value, key: &str, default: bool) -> bool {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        _ => default,
    }
}

pub(crate) fn build_ts_symbol_id(rel_path: &str, line_1: usize, col_1: usize, name: &str) -> String {
    format!("ts:{}:{}:{}:{}", rel_path.replace('\\', "/"), line_1, col_1, name)
}

pub(crate) fn parse_ts_symbol_id(raw: &str) -> Option<(String, usize, usize, String)> {
    let rest = raw.trim().strip_prefix("ts:")?;
    let parts: Vec<&str> = rest.rsplitn(4, ':').collect();
    if parts.len() != 4 {
        return None;
    }
    let name = parts[0].to_string();
    let col: usize = parts[1].parse().ok()?;
    let line: usize = parts[2].parse().ok()?;
    let path = parts[3].to_string();
    if path.is_empty() || line == 0 {
        return None;
    }
    Some((path, line, col, name))
}
