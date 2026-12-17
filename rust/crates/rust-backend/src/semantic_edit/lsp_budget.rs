//! Wall-clock budgeted post-edit LSP phase (`auto_import` + pull diagnostics) for `refactor(edit)`.
//!
//! Guarantees that fast `VERIFY: lsp-only` edits never stall for 6-52s waiting on a busy
//! `rust-analyzer`:
//! - Enforces a single shared wall-clock budget (default 1.5s, env `SEMANTIC_EDIT_LSP_BUDGET_MS`).
//! - Pre-filters candidate identifiers already declared or imported in the edited file to avoid
//!   redundant sequential `textDocument/codeAction` RPC storms.
//! - Reuses diagnostics fetched during `auto_import` when no imports were applied.
//! - Never skips silently: reports exact `skipped_reason` strings (`auto-import skipped (LSP busy)`,
//!   `LSP diagnostics skipped (LSP busy)`) whenever the budget expires.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::RustWorkspaceBackend;
use crate::lsp::{LspError, RustLspClient};
use crate::protocol::{apply_lsp_edits, extract_workspace_edits, RustDiagnostic};

use super::post_edit::{extract_import_candidate_idents, is_unresolved_rust_diag};

/// Default total wall-clock budget for post-edit LSP auto-import + diagnostics (1.5 seconds).
pub const DEFAULT_EDIT_LSP_BUDGET_MS: u64 = 1_500;
const MAX_AUTO_IMPORT_PROBES_PER_FILE: usize = 8;
const MAX_AUTO_IMPORT_PASSES: usize = 4;
pub(super) const AUTO_IMPORT_SKIPPED_BUSY: &str = "auto-import skipped (LSP busy)";
pub(super) const AUTO_IMPORT_PARTIAL_BUSY: &str = "auto-import partial (LSP busy)";
pub(super) const AUTO_IMPORT_SKIPPED_UNAVAILABLE: &str = "auto-import skipped (LSP unavailable)";

#[cfg(test)]
tokio::task_local! {
    static TEST_EDIT_LSP_BUDGET_MS: Option<u64>;
}

#[cfg(test)]
pub(super) async fn scope_test_edit_lsp_budget_ms<F: std::future::Future>(
    ms: Option<u64>,
    fut: F,
) -> F::Output {
    TEST_EDIT_LSP_BUDGET_MS.scope(ms, fut).await
}

/// Resolves the post-edit LSP wall-clock budget (`SEMANTIC_EDIT_LSP_BUDGET_MS`, default 1500 ms).
pub fn resolve_edit_lsp_budget() -> Duration {
    #[cfg(test)]
    if let Some(ms) = TEST_EDIT_LSP_BUDGET_MS.try_with(|v| *v).ok().flatten() {
        return Duration::from_millis(ms);
    }
    let ms = std::env::var("SEMANTIC_EDIT_LSP_BUDGET_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(50, 15_000))
        .unwrap_or(DEFAULT_EDIT_LSP_BUDGET_MS);
    Duration::from_millis(ms)
}

/// Shared deadline tracker across all post-edit LSP requests in one `refactor(edit)` call.
#[derive(Debug, Clone, Copy)]
pub(super) struct LspEditBudget {
    deadline: Instant,
}

impl LspEditBudget {
    pub(super) fn start(total: Duration) -> Self {
        Self {
            deadline: Instant::now() + total,
        }
    }

    pub(super) fn remaining(&self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    }
}

/// Outcome of bounded auto-import for one edited file.
pub(super) struct BoundedAutoImportOutcome {
    pub(super) text: String,
    pub(super) added: Vec<String>,
    pub(super) ambiguous: Vec<String>,
    /// Explicit non-silent explanation when auto-import could not finish inside the budget.
    pub(super) skipped_reason: Option<String>,
    /// Fresh parsed diagnostics pulled for the final text (reused to skip a duplicate LSP pull).
    pub(super) fresh_diags: Option<Vec<RustDiagnostic>>,
}

impl RustWorkspaceBackend {
    /// Runs `auto_import` strictly within `budget`, pre-filtering identifiers already in scope
    /// and returning an explicit `skipped_reason` whenever `rust-analyzer` exceeds the budget.
    pub(super) async fn bounded_auto_import_in_file(
        &self,
        client: &RustLspClient,
        full_path: &Path,
        initial_text: &str,
        initial_changed_lines: &[usize],
        budget: LspEditBudget,
    ) -> BoundedAutoImportOutcome {
        let mut text = initial_text.to_string();
        let mut added = Vec::new();
        let mut ambiguous = Vec::new();
        let mut seen_ambig = HashSet::new();
        let mut probed_idents = HashSet::new();
        let mut line_shift: isize = 0;
        let mut skipped_reason: Option<String> = None;
        let mut fresh_diags: Option<Vec<RustDiagnostic>> = None;

        for _pass in 0..MAX_AUTO_IMPORT_PASSES {
            let Some(rem) = budget.remaining() else {
                skipped_reason = Some(auto_import_busy_msg(!added.is_empty()));
                break;
            };
            let (parsed_diags, raw_diags) = match client
                .get_diagnostics_and_raw_timeout(full_path, rem)
                .await
            {
                Ok(pair) => pair,
                Err(LspError::Timeout(_)) => {
                    skipped_reason = Some(auto_import_busy_msg(!added.is_empty()));
                    break;
                }
                Err(_) => {
                    skipped_reason = Some(AUTO_IMPORT_SKIPPED_UNAVAILABLE.to_string());
                    break;
                }
            };
            fresh_diags = Some(parsed_diags);

            let uri = crate::uri::path_to_uri(&crate::uri::normalize_path(full_path));
            let in_scope = collect_in_scope_idents(&text);

            let mut probes: Vec<(Value, Vec<Value>)> = Vec::new();
            for diag in raw_diags.iter().filter(|d| is_unresolved_rust_diag(d)) {
                if let Some(range) = diag.get("range") {
                    probes.push((range.clone(), vec![diag.clone()]));
                }
            }
            let text_lines: Vec<&str> = text.lines().collect();
            'lines: for &orig_line_1 in initial_changed_lines {
                let shifted = (orig_line_1 as isize + line_shift).max(1) as usize;
                let Some(line_str) = text_lines.get(shifted.saturating_sub(1)) else {
                    continue;
                };
                for (start_col, end_col, ident) in extract_import_candidate_idents(line_str) {
                    if in_scope.contains(ident.as_str()) || !probed_idents.insert(ident) {
                        continue;
                    }
                    let zero_line = shifted.saturating_sub(1);
                    probes.push((
                        json!({
                            "start": { "line": zero_line, "character": start_col },
                            "end": { "line": zero_line, "character": end_col },
                        }),
                        Vec::new(),
                    ));
                    if probes.len() >= MAX_AUTO_IMPORT_PROBES_PER_FILE {
                        break 'lines;
                    }
                }
            }

            if probes.is_empty() {
                break;
            }

            let mut applied_this_pass = false;
            for (range, diag_ctx) in probes {
                let Some(rem_ca) = budget.remaining() else {
                    skipped_reason = Some(auto_import_busy_msg(!added.is_empty()));
                    break;
                };
                let resp = match client
                    .send_request_timeout(
                        "textDocument/codeAction",
                        Some(json!({
                            "textDocument": { "uri": uri },
                            "range": range,
                            "context": { "diagnostics": diag_ctx },
                        })),
                        rem_ca,
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(LspError::Timeout(_)) => {
                        skipped_reason = Some(auto_import_busy_msg(!added.is_empty()));
                        break;
                    }
                    Err(_) => continue,
                };
                let Some(actions) = resp.as_array() else {
                    continue;
                };
                let import_actions: Vec<&Value> = actions
                    .iter()
                    .filter(|a| {
                        a.get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.starts_with("Import "))
                    })
                    .collect();

                if import_actions.len() > 1 {
                    for a in import_actions {
                        if let Some(t) = a.get("title").and_then(Value::as_str) {
                            if seen_ambig.insert(t.to_string()) {
                                ambiguous.push(t.to_string());
                            }
                        }
                    }
                    continue;
                }

                if let Some(&chosen) = import_actions.first() {
                    let title = chosen
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Import")
                        .to_string();
                    let edit_val = match chosen.get("edit") {
                        Some(e) if !e.is_null() => e.clone(),
                        _ => {
                            let Some(rem_res) = budget.remaining() else {
                                skipped_reason = Some(auto_import_busy_msg(!added.is_empty()));
                                break;
                            };
                            match client
                                .send_request_timeout(
                                    "codeAction/resolve",
                                    Some(chosen.clone()),
                                    rem_res,
                                )
                                .await
                            {
                                Ok(r) => r.get("edit").cloned().unwrap_or(Value::Null),
                                Err(LspError::Timeout(_)) => {
                                    skipped_reason =
                                        Some(auto_import_busy_msg(!added.is_empty()));
                                    break;
                                }
                                Err(_) => Value::Null,
                            }
                        }
                    };
                    let by_file = extract_workspace_edits(&edit_val);
                    if let Some((_, edits)) = by_file.iter().find(|(p, _)| {
                        crate::uri::path_key(p) == crate::uri::path_key(full_path)
                    }) {
                        let prev_line_count = text.lines().count() as isize;
                        let next = apply_lsp_edits(&text, edits);
                        if next != text {
                            match self
                                .write_files_atomically(
                                    &[(full_path.to_path_buf(), next.clone())],
                                    &[(full_path.to_path_buf(), text.clone())],
                                    Some(client),
                                )
                                .await
                            {
                                Ok(()) => {
                                    line_shift += next.lines().count() as isize - prev_line_count;
                                    text = next;
                                    added.push(title);
                                    fresh_diags = None; // Text changed; invalidate cached diagnostics.
                                    applied_this_pass = true;
                                    break;
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[rust-backend] bounded auto-import write failed for '{}': {err}",
                                        full_path.display()
                                    );
                                }
                            }
                        }
                    }
                }
            }

            if skipped_reason.is_some() || !applied_this_pass {
                break;
            }
        }

        BoundedAutoImportOutcome {
            text,
            added,
            ambiguous,
            skipped_reason,
            fresh_diags,
        }
    }
}

fn auto_import_busy_msg(had_partial: bool) -> String {
    if had_partial {
        AUTO_IMPORT_PARTIAL_BUSY.to_string()
    } else {
        AUTO_IMPORT_SKIPPED_BUSY.to_string()
    }
}

/// Fast zero-LSP collection of identifiers already brought into scope by `use` statements
/// or declared locally (`struct`, `enum`, `trait`, `type`, `union`), preventing pointless
/// sequential `textDocument/codeAction` probes on every already-imported type name.
pub(crate) fn collect_in_scope_idents(source: &str) -> HashSet<String> {
    let mut set = HashSet::new();

    // 1. Collect locally declared UpperCamelCase type/trait/enum names.
    for decl in crate::syntax::parse_declarations(source) {
        if matches!(
            decl.kind.as_str(),
            "struct" | "enum" | "trait" | "type" | "union"
        ) {
            set.insert(decl.name);
        }
    }

    // 2. Collect identifiers imported by top-level/module `use ...;` statements (single or multiline).
    let mut in_use = false;
    let mut use_buf = String::new();
    for raw_line in source.lines() {
        let code = raw_line.split("//").next().unwrap_or(raw_line).trim();
        if !in_use {
            let stripped = strip_vis_prefix(code);
            if stripped.starts_with("use ") {
                in_use = true;
                use_buf.clear();
                use_buf.push_str(stripped);
            }
        } else {
            use_buf.push(' ');
            use_buf.push_str(code);
        }
        if in_use && use_buf.contains(';') {
            extract_use_bound_idents(&use_buf, &mut set);
            use_buf.clear();
            in_use = false;
        }
    }

    set
}

fn strip_vis_prefix(s: &str) -> &str {
    let s = s.trim_start();
    if let Some(rest) = s.strip_prefix("pub(") {
        if let Some(close) = rest.find(')') {
            return rest[close + 1..].trim_start();
        }
    }
    s.strip_prefix("pub ").map(str::trim_start).unwrap_or(s)
}

fn extract_use_bound_idents(use_stmt: &str, out: &mut HashSet<String>) {
    // Tokenize identifiers in `use ...;` and record every UpperCamelCase name (plus `as Alias` targets).
    let mut prev_was_as = false;
    let bytes = use_stmt.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let tok = &use_stmt[start..i];
            if tok == "as" {
                prev_was_as = true;
                continue;
            }
            if prev_was_as {
                if tok != "_" {
                    out.insert(tok.to_string());
                }
                prev_was_as = false;
                continue;
            }
            // Only record terminal or type-like segments (not `use`, `crate`, `super`, `self`, `std`).
            if tok.as_bytes()[0].is_ascii_uppercase()
                && tok.bytes().any(|b| b.is_ascii_lowercase())
            {
                out.insert(tok.to_string());
            }
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{read_frame, write_frame};
    use tokio::io::BufReader;

    #[test]
    fn collect_in_scope_idents_skips_imported_and_declared_types() {
        let src = r#"
use std::collections::{HashMap, BTreeSet as OrderedSet};
use crate::config::SessionSummary;

pub struct LocalWidget {
    pub id: u64,
}
enum LocalMode { Fast, Full }
"#;
        let in_scope = collect_in_scope_idents(src);
        assert!(in_scope.contains("HashMap"));
        assert!(in_scope.contains("OrderedSet"));
        assert!(in_scope.contains("SessionSummary"));
        assert!(in_scope.contains("LocalWidget"));
        assert!(in_scope.contains("LocalMode"));
        assert!(!in_scope.contains("PathBuf"));
    }

    #[tokio::test]
    async fn bounded_auto_import_reports_explicit_skipped_reason_when_lsp_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"lsp_budget_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let lib = src_dir.join("lib.rs");
        let code = "pub fn demo() -> PathBuf { todo!() }\n";
        std::fs::write(&lib, code).unwrap();

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);

        // Mock LSP: completes initialize, then stalls textDocument/diagnostic forever.
        let server_task = tokio::spawn(async move {
            let mut reader = BufReader::new(server_r);
            while let Ok(Some(msg)) = read_frame(&mut reader).await {
                if msg.get("method").and_then(Value::as_str) == Some("initialize") {
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    let _ = write_frame(
                        &mut server_w,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": { "capabilities": {} } }),
                    )
                    .await;
                }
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

        let backend = RustWorkspaceBackend::new(dir.path().to_path_buf());
        let t0 = Instant::now();
        let outcome = backend
            .bounded_auto_import_in_file(
                &client,
                &lib,
                code,
                &[1],
                LspEditBudget::start(Duration::from_millis(120)),
            )
            .await;
        let elapsed = t0.elapsed();

        assert_eq!(
            outcome.skipped_reason.as_deref(),
            Some("auto-import skipped (LSP busy)"),
            "must explicitly report skipped auto-import, never skip silently"
        );
        assert!(outcome.fresh_diags.is_none());
        assert!(
            elapsed < Duration::from_secs(2),
            "bounded auto_import stalled for {elapsed:?}"
        );

        server_task.abort();
    }
}
