//! Embedded async `rust-analyzer` LSP + `cargo` workspace backend for `semantic`.

pub mod affected;
mod affected_run;
pub mod backend;
pub mod bg_build;
pub mod git_changes;
pub mod bg_verify;
pub mod build_log;
pub mod cargo;
pub(crate) mod cargo_fmt_pre;
pub mod cargo_summary;
pub mod diag_enrich;
pub mod diff;
pub mod extract_module;
pub mod job;
pub mod lsp;
pub mod lsp_timeout;
pub mod module_ops;
pub mod move_items;
pub mod params;
pub mod process_exec;
pub mod protocol;
pub mod reads;
pub mod refactor;
pub mod semantic_edit;
pub mod syntax;
pub mod syntax_search;
pub mod target_dir;
pub mod uri;

pub use backend::RustWorkspaceBackend;
pub use params::parse_str_list;
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub use backend::scope_test_disable_ra;
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub use bg_build::scope_test_min_soft_timeout_ms;
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub use semantic_edit::scope_test_verify_timeout_ms;

/// Unified response envelope shared across Rust and .NET MCP/CLI backends.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentResult {
    pub status: String, // "ok" | "error" | "unchanged"
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<Vec<String>>,
    #[serde(default)]
    pub degraded: bool,
}

impl AgentResult {
    /// Creates a successful `"ok"` result with payload data.
    pub fn ok(summary: impl Into<String>, data: serde_json::Value) -> Self {
        Self {
            status: "ok".to_string(),
            summary: summary.into(),
            data: Some(data),
            version: None,
            artifact: None,
            next: None,
            degraded: false,
        }
    }

    /// Creates an `"error"` result with an actionable summary.
    pub fn error(summary: impl Into<String>) -> Self {
        Self {
            status: "error".to_string(),
            summary: summary.into(),
            data: None,
            version: None,
            artifact: None,
            next: None,
            degraded: false,
        }
    }

    /// Attaches an artifact handle (for example `artifact://build/<id>`).
    pub fn with_artifact(mut self, artifact: Option<String>) -> Self {
        self.artifact = artifact;
        self
    }

    /// Attaches suggested follow-up commands when non-empty.
    pub fn with_next(mut self, next: Vec<String>) -> Self {
        if !next.is_empty() {
            self.next = Some(next);
        }
        self
    }

    /// Marks whether the result came from degraded (cold/syntax-only) analysis.
    pub fn with_degraded(mut self, degraded: bool) -> Self {
        self.degraded = degraded;
        self
    }

    /// Attaches a version stamp payload.
    pub fn with_version(mut self, version: serde_json::Value) -> Self {
        self.version = Some(version);
        self
    }
}
