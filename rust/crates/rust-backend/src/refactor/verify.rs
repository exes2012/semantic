use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::{
    get_arg_str, get_str, get_usize, lsp_ready_timeout, paginate, RustWorkspaceBackend,
};
use crate::cargo::{git_modified_rust_files, run_cargo_tracked, CargoRunOptions};
use crate::diag_enrich::enrich_rust_diagnostics;
use crate::lsp::RustLspClient;
use crate::protocol::RustDiagnostic;
use crate::reads::missing_file_hint_result;
use crate::semantic_edit::CargoCheckOutcome;
use crate::uri::{
    enumerate_workspace_files, find_missing_file_hint, is_inside_workspace, path_key,
    resolve_existing_file,
};
use crate::{parse_str_list, AgentResult};

use super::build::{parse_build_bool, parse_build_env_map, parse_build_u64};
use super::{DEFAULT_VERIFY_LIMIT, MAX_VERIFY_LIMIT};

impl RustWorkspaceBackend {
    // -------------------------------------------------------------------------
    // Tool: verify
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_verify(&self, params: &Value) -> AgentResult {
        let level = get_str(params, "level")
            .or_else(|| get_str(params, "view"))
            .unwrap_or("diagnostics")
            .trim()
            .to_ascii_lowercase();
        let target = get_str(params, "target").map(str::trim).filter(|s| !s.is_empty());
        let scope = get_str(params, "scope").map(str::trim).filter(|s| !s.is_empty());
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_VERIFY_LIMIT)
            .clamp(1, MAX_VERIFY_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);
        let severity_filter = get_arg_str(params, "severity");
        let code_filter = get_arg_str(params, "code");

        if level == "cargo" {
            let crate_target = target.or(scope);
            let owning_crate = match crate_target {
                Some(t) if !matches!(t.to_ascii_lowercase().as_str(), "workspace" | "solution" | "file" | "changed") => {
                    self.find_owning_crate(t).await
                }
                _ => None,
            };
            let all_targets = parse_build_bool(params, "allTargets", true);
            let target_triple = get_arg_str(params, "targetTriple")
                .or_else(|| get_arg_str(params, "triple"))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let exclude = parse_str_list(params, &["exclude", "excludes"]);
            let env_vars = parse_build_env_map(params);
            let mut res = run_cargo_tracked(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: "check",
                    crate_info: owning_crate.as_ref(),
                    packages: &[],
                    features: &[],
                    all_features: false,
                    no_default_features: false,
                    target_dir: None,
                    no_run: false,
                    test_filter: None,
                    test_target: None,
                    bin_target: None,
                    doc_tests: false,
                    extra_filters: &[],
                    test_args: &[],
                    target_triple,
                    exclude: &exclude,
                    no_fail_fast: false,
                    env_vars: &env_vars,
                    offset,
                    limit,
                    severity_filter,
                    code_filter,
                    is_verify: true,
                    all_targets,
                    deny_warnings: false,
                    strict_lints: false,
                    lib_only: false,
                    release: false,
                    tests_only: false,
                    workspace_all: false,
                    jobs: None,
                    timeout_secs: parse_build_u64(params, "timeoutSec"),
                    soft_timeout_override: None,
                },
                Some(&self.inner.bg_builds),
            )
            .await;
            if let Some(Value::Object(ref mut data)) = res.data {
                if let Some(items) = data.get("items").and_then(Value::as_array) {
                    let hints = enrich_rust_diagnostics(&self.inner.workspace_root, items);
                    if !hints.is_empty() {
                        data.insert("hints".to_string(), json!(hints));
                    }
                }
            }
            return res;
        }

        let batch_targets: Vec<String> = params
            .get("targets")
            .or_else(|| params.get("arguments").and_then(|a| a.get("targets")))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        // If caller explicitly targeted a missing `.rs` file -> give actionable hint!
        if batch_targets.is_empty() {
            if let Some(t) = target {
                if resolve_existing_file(&self.inner.workspace_root, t).is_none() {
                    if let Some(hint) = find_missing_file_hint(&self.inner.workspace_root, t) {
                        return missing_file_hint_result(hint);
                    }
                }
            }
        }

        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };

        // Sync any previously opened documents modified externally on disk.
        let _ = client.sync_all_opened_docs().await;

        let target_files = if !batch_targets.is_empty() {
            batch_targets
                .iter()
                .filter_map(|t| resolve_existing_file(&self.inner.workspace_root, t))
                .collect()
        } else {
            self.resolve_verify_files(&client, target, scope).await
        };
        let mut all_diags = Vec::new();
        let mut seen = HashSet::new();

        for file in &target_files {
            if let Ok(diags) = client.get_diagnostics(file).await {
                for d in diags {
                    let dedup_key = (
                        path_key(Path::new(&d.file)),
                        d.line,
                        d.column,
                        d.code.clone(),
                        d.message.clone(),
                    );
                    if seen.insert(dedup_key) {
                        all_diags.push(d);
                    }
                }
            }
        }

        // For workspace scope (not explicit file/batch/changed), also include cached push diagnostics.
        let is_explicit_files = !batch_targets.is_empty()
            || scope.is_some_and(|s| s.eq_ignore_ascii_case("changed"))
            || target
                .and_then(|t| resolve_existing_file(&self.inner.workspace_root, t))
                .is_some();
        if !is_explicit_files {
            for d in client.get_all_cached_diagnostics() {
                let dedup_key = (
                    path_key(Path::new(&d.file)),
                    d.line,
                    d.column,
                    d.code.clone(),
                    d.message.clone(),
                );
                if seen.insert(dedup_key) {
                    all_diags.push(d);
                }
            }
        }

        // Merge bounded `rustc` diagnostics (e.g. `unused_imports`, `dead_code`, borrow/type
        // checks missed when `rust-analyzer.checkOnSave` is false) unless caller explicitly asked
        // for `level="lsp"`.
        if level != "lsp" && !target_files.is_empty() && target_files.len() <= 30 {
            let rel_files: Vec<String> = target_files
                .iter()
                .map(|p| self.relative_path(p))
                .collect();
            let changed_rel_set: HashSet<String> = rel_files
                .iter()
                .map(|r| r.replace('\\', "/").to_ascii_lowercase())
                .collect();
            if let CargoCheckOutcome::Completed { changed_diags, .. } = self
                .run_bounded_cargo_check_for_changed(&rel_files, &changed_rel_set)
                .await
            {
                for cd in changed_diags {
                    let Some(rel_f) = cd.get("file").and_then(Value::as_str) else {
                        continue;
                    };
                    let full_f = self.inner.workspace_root.join(rel_f);
                    let f_key = path_key(&full_f);
                    let line = cd.get("line").and_then(Value::as_u64).unwrap_or(0) as u32;
                    let col = cd.get("col").and_then(Value::as_u64).unwrap_or(1) as u32;
                    let raw_sev = cd.get("severity").and_then(Value::as_str).unwrap_or("Warning");
                    let severity = if raw_sev.eq_ignore_ascii_case("error") {
                        "Error"
                    } else if raw_sev.eq_ignore_ascii_case("warning") {
                        "Warning"
                    } else {
                        "Info"
                    };
                    let code = cd
                        .get("code")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    let message = cd
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();

                    let norm_code = code
                        .as_deref()
                        .map(|c| c.to_ascii_lowercase().replace('-', "_"));
                    let msg_head: String = message
                        .to_ascii_lowercase()
                        .chars()
                        .take(36)
                        .collect();
                    let already_present = all_diags.iter().any(|existing| {
                        path_key(Path::new(&existing.file)) == f_key
                            && existing.line == line
                            && existing.severity.eq_ignore_ascii_case(severity)
                            && (norm_code.is_some()
                                && existing
                                    .code
                                    .as_deref()
                                    .map(|c| c.to_ascii_lowercase().replace('-', "_"))
                                    == norm_code
                                || existing
                                    .message
                                    .to_ascii_lowercase()
                                    .starts_with(&msg_head))
                    });
                    if !already_present {
                        all_diags.push(RustDiagnostic {
                            file: full_f.to_string_lossy().into_owned(),
                            line,
                            column: col,
                            severity: severity.to_string(),
                            code,
                            message,
                        });
                    }
                }
            }
        }

        self.build_verify_result(
            all_diags,
            target_files.len(),
            severity_filter,
            code_filter,
            offset,
            limit,
        )
    }

    async fn resolve_verify_files(
        &self,
        client: &RustLspClient,
        target: Option<&str>,
        scope: Option<&str>,
    ) -> Vec<PathBuf> {
        // Explicit file target
        if let Some(t) = target {
            if let Some(single) = resolve_existing_file(&self.inner.workspace_root, t) {
                return vec![single];
            }
        }
        if let Some(sc) = scope {
            if let Some(single) = resolve_existing_file(&self.inner.workspace_root, sc) {
                return vec![single];
            }
        }

        // Crate-scoped verification
        let crate_candidate = target.or(scope).filter(|s| {
            !matches!(
                s.to_ascii_lowercase().as_str(),
                "workspace" | "solution" | "file" | "affected" | "changed"
            )
        });
        if let Some(name) = crate_candidate {
            if let Some(cr) = self.find_owning_crate(name).await {
                let mut files = self.collect_dirty_and_opened_files(client).await;
                files.retain(|p| is_inside_workspace(&cr.root_dir, p));
                if !files.is_empty() {
                    return files;
                }
                let crate_rs =
                    enumerate_workspace_files(&cr.root_dir, &self.inner.workspace_root, &["rs"]);
                if crate_rs.len() <= 50 {
                    return crate_rs;
                }
                return crate_rs.into_iter().take(50).collect();
            }
        }

        // Workspace scope: git-modified + recently modified + opened docs.
        let mut files = self.collect_dirty_and_opened_files(client).await;
        if files.is_empty() {
            // Non-git temp crate or clean workspace: check all .rs files if small workspace.
            let all_rs = enumerate_workspace_files(
                &self.inner.workspace_root,
                &self.inner.workspace_root,
                &["rs"],
            );
            if all_rs.len() <= 30 {
                files = all_rs;
            }
        }
        files
    }

    async fn collect_dirty_and_opened_files(&self, client: &RustLspClient) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut files = Vec::new();

        for path in git_modified_rust_files(&self.inner.workspace_root).await {
            if path.is_file() && seen.insert(path_key(&path)) {
                files.push(path);
            }
        }
        if let Ok(recent) = self.inner.recently_modified.lock() {
            for (k, (p, _)) in recent.iter() {
                if p.is_file() && seen.insert(k.clone()) {
                    files.push(p.clone());
                }
            }
        }
        for path in client.opened_doc_paths().await {
            if path.is_file() && seen.insert(path_key(&path)) {
                files.push(path);
            }
        }
        files
    }

    fn build_verify_result(
        &self,
        all: Vec<RustDiagnostic>,
        checked_files: usize,
        severity_filter: Option<&str>,
        code_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        let mut filtered: Vec<RustDiagnostic> = all
            .into_iter()
            .filter(|d| {
                severity_filter.is_none_or(|s| d.severity.eq_ignore_ascii_case(s))
                    && code_filter.is_none_or(|c| {
                        d.code
                            .as_deref()
                            .is_some_and(|dc| dc.to_ascii_lowercase().contains(&c.to_ascii_lowercase()))
                    })
            })
            .collect();

        filtered.sort_by(|a, b| {
            let rank = |s: &str| if s.eq_ignore_ascii_case("error") { 0 } else { 1 };
            rank(&a.severity)
                .cmp(&rank(&b.severity))
                .then_with(|| a.file.to_ascii_lowercase().cmp(&b.file.to_ascii_lowercase()))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
        });

        let errors = filtered.iter().filter(|d| d.severity == "Error").count();
        let warnings = filtered.iter().filter(|d| d.severity == "Warning").count();
        let items: Vec<Value> = filtered
            .into_iter()
            .map(|d| {
                json!({
                    "file": self.relative_path(Path::new(&d.file)),
                    "line": d.line,
                    "col": d.column,
                    "severity": d.severity,
                    "code": d.code,
                    "message": d.message,
                })
            })
            .collect();

        let hints = enrich_rust_diagnostics(&self.inner.workspace_root, &items);
        let mut page = paginate(items, offset, limit);
        page["errors"] = json!(errors);
        page["warnings"] = json!(warnings);
        page["checkedFiles"] = json!(checked_files);
        if !hints.is_empty() {
            page["hints"] = json!(hints);
        }

        AgentResult::ok(
            format!(
                "Rust verify ({checked_files} file(s)): {errors} error(s), {warnings} warning(s)."
            ),
            page,
        )
    }
}
