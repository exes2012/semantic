//! Unified Rust backend handle: delegates either to a shared detached `--rust-daemon`
//! Named Pipe process (default in `semantic.exe` on Windows) or an in-process
//! `RustWorkspaceBackend` (default in unit tests and non-Windows / `SEMANTIC_RUST_DAEMON=0`).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::Value;

pub use rust_backend::RustWorkspaceBackend;

use crate::rust_daemon::{should_use_rust_daemon, RustDaemonClient};
use crate::types::AgentResult;

pub enum RustBackendHandle {
    InProcess(Arc<RustWorkspaceBackend>),
    Daemon(Arc<RustDaemonClient>),
}

impl RustBackendHandle {
    pub fn new(entry_point: PathBuf) -> Self {
        if should_use_rust_daemon() {
            Self::Daemon(Arc::new(RustDaemonClient::new(entry_point)))
        } else {
            Self::InProcess(Arc::new(RustWorkspaceBackend::new(entry_point)))
        }
    }

    pub fn is_warm_fast(&self) -> bool {
        match self {
            Self::InProcess(b) => b.is_warm(),
            Self::Daemon(d) => d.is_warm_fast(),
        }
    }

    pub async fn is_warm(&self) -> bool {
        match self {
            Self::InProcess(b) => b.is_warm(),
            Self::Daemon(d) => d.is_warm().await,
        }
    }

    pub fn start_warmup(&self) {
        match self {
            Self::InProcess(b) => b.start_warmup(),
            Self::Daemon(d) => {
                if d.is_warmup_sent() {
                    return;
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let client = Arc::clone(d);
                    handle.spawn(async move {
                        client.start_warmup_background().await;
                    });
                }
            }
        }
    }

    pub async fn poll_bg_builds_if_active(&self) -> Vec<Value> {
        match self {
            Self::InProcess(_) => Vec::new(),
            Self::Daemon(d) => d.poll_bg_builds_if_active().await,
        }
    }

    pub async fn handle_tool(&self, tool: &str, params: Value) -> AgentResult {
        match self {
            Self::InProcess(b) => b.handle_tool(tool, params).await,
            Self::Daemon(d) => d.call_tool(tool, params).await,
        }
    }

    pub fn is_lsp_started(&self) -> bool {
        match self {
            Self::InProcess(b) => b.is_lsp_started(),
            Self::Daemon(d) => d.has_spawned_or_connected(),
        }
    }

    /// Releases local in-process resources (kills embedded `rust-analyzer`), and releases this
    /// hub's lease on any connected shared `--rust-daemon`.
    pub async fn shutdown_local(&self) {
        match self {
            Self::InProcess(b) => b.shutdown().await,
            Self::Daemon(d) => d.release_lease_best_effort().await,
        }
    }

    /// Explicitly shuts down either the embedded backend or the shared remote `--rust-daemon`.
    pub async fn shutdown_explicit(&self) {
        match self {
            Self::InProcess(b) => b.shutdown().await,
            Self::Daemon(d) => d.shutdown_remote().await,
        }
    }
}
