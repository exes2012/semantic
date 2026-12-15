use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use crate::backend::{
    get_arg_str, get_str, get_usize, lsp_ready_timeout, paginate, PendingTransaction,
    RustWorkspaceBackend, UndoTransaction,
};
use crate::cargo::{git_modified_rust_files, run_cargo, run_rustfmt, CargoRunOptions};
use crate::diag_enrich::enrich_rust_diagnostics;
use crate::diff::compute_compact_line_diff;
use crate::lsp::RustLspClient;
use crate::protocol::{
    apply_lsp_edits, byte_col_to_utf16, extract_workspace_edits, parse_lsp_text_edit, LspTextEdit,
    RustDiagnostic,
};
use crate::reads::{missing_file_hint_result, RustSymbolTarget};
use crate::semantic_edit::CargoCheckOutcome;
use crate::uri::{
    enumerate_workspace_files, find_missing_file_hint, is_inside_workspace, path_key,
    resolve_existing_file,
};
use crate::AgentResult;

const DEFAULT_VERIFY_LIMIT: usize = 50;
const MAX_VERIFY_LIMIT: usize = 500;

type FileWriteBatch = Vec<(PathBuf, String)>;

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
            let exclude = parse_build_str_list(params, &["exclude", "excludes"]);
            let env_vars = parse_build_env_map(params);
            let mut res = run_cargo(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: "check",
                    crate_info: owning_crate.as_ref(),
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
                    timeout_secs: parse_build_u64(params, "timeoutSec"),
                },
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

    // -------------------------------------------------------------------------
    // Tool: build
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_build(&self, params: &Value) -> AgentResult {
        let action = get_str(params, "action")
            .unwrap_or("check")
            .trim()
            .to_ascii_lowercase();
        let is_combo = matches!(
            action.as_str(),
            "clippy_test" | "clippy+test" | "check_test" | "verify"
        );
        if !is_combo && !matches!(action.as_str(), "check" | "build" | "test" | "clippy") {
            return AgentResult::error(format!(
                "Unsupported Rust build action '{action}'. Supported: check, build, test, clippy, clippy_test."
            ));
        }

        let target = get_str(params, "target").map(str::trim).filter(|s| !s.is_empty());
        let owning_crate = match target {
            Some(t) => self.find_owning_crate(t).await,
            None => None,
        };
        let test_target = get_arg_str(params, "testTarget")
            .or_else(|| get_arg_str(params, "integrationTest"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bin_target = get_arg_str(params, "bin")
            .or_else(|| get_arg_str(params, "binTarget"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let doc_tests = parse_build_bool(params, "doc", false);
        let extra_filters = parse_build_str_list(params, &["filters"]);
        let test_args = parse_build_str_list(params, &["testArgs", "extraArgs"]);
        let target_triple = get_arg_str(params, "targetTriple")
            .or_else(|| get_arg_str(params, "triple"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let exclude = parse_build_str_list(params, &["exclude", "excludes"]);
        let no_fail_fast = parse_build_bool(params, "noFailFast", false);
        let env_vars = parse_build_env_map(params);
        let explicit_filter = get_arg_str(params, "filter")
            .or_else(|| get_arg_str(params, "testName"))
            .or_else(|| get_arg_str(params, "test"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let test_filter = if action == "test" || is_combo {
            explicit_filter.or_else(|| if owning_crate.is_none() { target } else { None })
        } else {
            None
        };
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_VERIFY_LIMIT)
            .clamp(1, MAX_VERIFY_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);
        let severity_filter = get_arg_str(params, "severity");
        let code_filter = get_arg_str(params, "code");
        let strict_lints = parse_build_bool(params, "strict", false)
            || get_arg_str(params, "lintProfile")
                .or_else(|| get_str(params, "lintProfile"))
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("strict"));
        let explicit_all_targets = params
            .get("arguments")
            .and_then(|a| a.get("allTargets"))
            .or_else(|| params.get("allTargets"))
            .and_then(Value::as_bool);
        // Strict clippy profile targets production crates (lib/bins) by default so `unwrap_used`
        // catches production footguns without breaking unit/integration tests.
        let all_targets = explicit_all_targets.unwrap_or(is_combo && !strict_lints);
        let deny_warnings = parse_build_bool(
            params,
            "denyWarnings",
            strict_lints || (is_combo && action != "check_test"),
        );
        let lib_only = parse_build_bool(params, "lib", false);
        let timeout_secs = parse_build_u64(params, "timeoutSec");

        if is_combo {
            let lint_action = if action == "check_test" { "check" } else { "clippy" };
            let lint_res = run_cargo(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: lint_action,
                    crate_info: owning_crate.as_ref(),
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
                    is_verify: false,
                    all_targets,
                    deny_warnings,
                    strict_lints,
                    lib_only: false,
                    timeout_secs,
                },
            )
            .await;
            let lint_exit = lint_res
                .data
                .as_ref()
                .and_then(|d| d.get("exitCode"))
                .and_then(Value::as_i64)
                .unwrap_or(if lint_res.status == "ok" { 0 } else { 1 });
            if lint_exit != 0 || lint_res.status != "ok" {
                return lint_res;
            }

            let test_res = run_cargo(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: "test",
                    crate_info: owning_crate.as_ref(),
                    test_filter,
                    test_target,
                    bin_target,
                    doc_tests,
                    extra_filters: &extra_filters,
                    test_args: &test_args,
                    target_triple,
                    exclude: &exclude,
                    no_fail_fast,
                    env_vars: &env_vars,
                    offset,
                    limit,
                    severity_filter: None,
                    code_filter: None,
                    is_verify: false,
                    all_targets: false,
                    deny_warnings: false,
                    strict_lints: false,
                    lib_only,
                    timeout_secs,
                },
            )
            .await;
            let mut merged_data = test_res.data.unwrap_or_else(|| json!({}));
            if let Value::Object(ref mut map) = merged_data {
                map.insert("lintSummary".to_string(), json!(lint_res.summary));
                map.insert("lintExitCode".to_string(), json!(lint_exit));
                if strict_lints && lint_action == "clippy" {
                    map.insert("lintProfile".to_string(), json!("strict"));
                }
            }
            return AgentResult {
                status: test_res.status,
                summary: format!("{} | {}", lint_res.summary, test_res.summary),
                data: Some(merged_data),
                version: test_res.version,
                artifact: test_res.artifact.or(lint_res.artifact),
                next: test_res.next,
                degraded: lint_res.degraded || test_res.degraded,
            };
        }

        run_cargo(
            &self.inner.workspace_root,
            CargoRunOptions {
                action: &action,
                crate_info: owning_crate.as_ref(),
                test_filter,
                test_target,
                bin_target,
                doc_tests,
                extra_filters: &extra_filters,
                test_args: &test_args,
                target_triple,
                exclude: &exclude,
                no_fail_fast,
                env_vars: &env_vars,
                offset,
                limit,
                severity_filter,
                code_filter,
                is_verify: false,
                all_targets,
                deny_warnings,
                strict_lints,
                lib_only,
                timeout_secs,
            },
        )
        .await
    }

    // -------------------------------------------------------------------------
    // Tool: refactor
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_refactor(&self, params: &Value) -> AgentResult {
        let _mutation_guard = self.inner.mutation_lock.lock().await;
        let mut op = get_str(params, "operation")
            .or_else(|| get_str(params, "action"))
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if op.is_empty() {
            let has_edit_payload = params.get("edits").is_some()
                || params
                    .get("arguments")
                    .and_then(Value::as_object)
                    .is_some_and(|a| {
                        a.contains_key("edits")
                            || a.contains_key("oldText")
                            || a.contains_key("old_text")
                            || a.contains_key("code")
                            || a.contains_key("newText")
                            || a.contains_key("new_text")
                    });
            if has_edit_payload {
                op = "edit".to_string();
            }
        }
        let target = get_str(params, "target").unwrap_or("").trim();
        let mode = get_str(params, "mode")
            .unwrap_or("preview")
            .trim()
            .to_ascii_lowercase();

        match op.as_str() {
            "edit" | "apply_patch" | "patch" | "add_member" | "insert" | "replace" | "create_file" => {
                self.refactor_semantic_edit(&op, target, params, &mode).await
            }
            "rename" => self.refactor_rename(target, params, &mode).await,
            "safe_delete" | "delete" => self.refactor_safe_delete(target, &mode).await,
            "split_to_dir_mod" => self.refactor_split_to_dir_mod(target, &mode).await,
            "delete_file" => self.refactor_delete_file(target, params, &mode).await,
            "move_file" => self.refactor_move_file(target, params, &mode).await,
            "rewrite_use_path" => self.refactor_rewrite_use_path(target, params, &mode).await,
            "auto_import" | "fix_imports" | "code_action" => {
                self.refactor_code_action(target, &op, params, &mode).await
            }
            "commit" => {
                let tx_id = if !target.is_empty() {
                    target
                } else {
                    get_arg_str(params, "transaction").unwrap_or("")
                };
                self.commit_transaction(tx_id).await
            }
            "undo" => {
                let undo_id = if !target.is_empty() {
                    Some(target)
                } else {
                    get_arg_str(params, "transaction")
                };
                self.undo_transaction(undo_id).await
            }
            other => AgentResult::error(format!(
                "Unsupported Rust refactor operation '{other}'. Supported: edit, create_file, rename, safe_delete, auto_import, code_action, commit, undo."
            )),
        }
    }

    async fn refactor_safe_delete(&self, target: &str, mode: &str) -> AgentResult {
        if target.is_empty() {
            return AgentResult::error(
                "safe_delete requires a target symbol (handle, file::symbol, Type::method, or bare symbol).",
            );
        }

        let Some(sym) = self.resolve_symbol_target(target).await else {
            return AgentResult::error(format!("Symbol target not found: '{target}'."));
        };

        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}' to LSP.", sym.rel_path));
        };

        let content = match tokio::fs::read_to_string(&sym.full_path).await {
            Ok(s) => s,
            Err(e) => return AgentResult::error(format!("Failed to read '{}': {e}", sym.rel_path)),
        };

        let (raw_start, end_line) = if let Some(ref decl) = sym.syntax_decl {
            (decl.start_line, decl.end_line)
        } else {
            crate::syntax::extract_block_range_at_line(&content, sym.line)
        };
        let start_line = expand_leading_rust_trivia(&content, raw_start);

        let refs_resp = match client
            .send_request(
                "textDocument/references",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                    "context": { "includeDeclaration": true },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("LSP references failed for safe_delete: {e}")),
        };

        let all_refs = self.convert_location_list(refs_resp.as_array());
        let sym_rel_lower = sym.rel_path.to_ascii_lowercase();
        let external_refs: Vec<&Value> = all_refs
            .iter()
            .filter(|item| {
                let f = item
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let l = item.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
                f != sym_rel_lower || l < start_line || l > end_line
            })
            .collect();

        if !external_refs.is_empty() {
            let preview: Vec<String> = external_refs
                .iter()
                .take(10)
                .map(|r| {
                    format!(
                        "{}:{}: {}",
                        r.get("file").and_then(Value::as_str).unwrap_or(""),
                        r.get("line").and_then(Value::as_u64).unwrap_or(0),
                        r.get("snippet").and_then(Value::as_str).unwrap_or("").trim()
                    )
                })
                .collect();
            return AgentResult::error(format!(
                "Safe delete rejected: {} live reference(s) remain for '{}' ({}:{start_line}-{end_line}). Remove callers first.\n{}",
                external_refs.len(),
                sym.name,
                sym.rel_path,
                preview.join("\n")
            ));
        }

        let updated = remove_line_range_clean(&content, start_line, end_line);
        if updated == content {
            return AgentResult::error("safe_delete produced no source changes.");
        }

        let label = format!("safe_delete '{}'", sym.name);
        let prepared = vec![(sym.full_path.clone(), updated)];
        let originals = vec![(sym.full_path.clone(), content)];
        let diffs = self.build_compact_diffs(&originals, &prepared);

        if matches!(mode, "apply" | "commit") {
            if let Err(err) = self.write_files_atomically(&prepared, Some(&client)).await {
                return AgentResult::error(format!("Failed to apply {label}: {err}"));
            }
            let undo_id = self.store_undo(label.clone(), originals);
            let errors = self.count_post_edit_errors(&client, &prepared).await;
            return AgentResult::ok(
                format!("Applied {label} in '{}'; post-edit diagnostics: {errors} error(s).", sym.rel_path),
                json!({
                    "mode": "applied",
                    "undoId": undo_id,
                    "files": [sym.rel_path],
                    "errors": errors,
                    "diffs": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
            )]);
        }

        let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx:{seq:04}");
        if let Ok(mut map) = self.inner.pending_transactions.lock() {
            map.insert(
                tx_id.clone(),
                PendingTransaction {
                    label: label.clone(),
                    old_name: None,
                    new_name: None,
                    prepared,
                    originals,
                    created_files: Vec::new(),
                    files_to_delete: Vec::new(),
                },
            );
        }
        AgentResult::ok(
            format!("Preview {label}: 1 file(s) would change (no files written)."),
            json!({
                "mode": "preview",
                "transaction": tx_id,
                "files": [sym.rel_path],
                "diffs": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
        )])
    }

    async fn refactor_rename(&self, target: &str, params: &Value, mode: &str) -> AgentResult {
        let new_name = get_arg_str(params, "newName")
            .or_else(|| get_arg_str(params, "new_name"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(new_name) = new_name else {
            return AgentResult::error("rename requires arguments.newName (or newName).");
        };

        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;

        let Some(sym) = self.resolve_symbol_target(target).await else {
            return AgentResult::error(format!("Symbol not found for rename: '{target}'."));
        };
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}'.", sym.rel_path));
        };

        let edit_val = match client
            .send_request(
                "textDocument/rename",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                    "newName": new_name,
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("LSP rename failed: {e}")),
        };

        let label = format!("rename '{}' -> '{new_name}'", sym.name);
        let mut res = self
            .finalize_workspace_edit_with_names(
                &client,
                &label,
                &edit_val,
                mode,
                Some(sym.name.clone()),
                Some(new_name.to_string()),
            )
            .await;
        if let Some(Value::Object(ref mut map)) = res.data {
            map.entry("oldName".to_string()).or_insert_with(|| json!(sym.name));
            map.entry("newName".to_string()).or_insert_with(|| json!(new_name));
        }
        res
    }

    async fn refactor_code_action(
        &self,
        target: &str,
        op: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;

        let (sym, has_explicit_col) = if let Some(exact_col) = self.try_resolve_exact_line_col_target(target) {
            (exact_col, true)
        } else if let Some(exact_line) = self.try_resolve_exact_line_target(target) {
            (exact_line, false)
        } else {
            match self.resolve_symbol_target(target).await {
                Some(s) => (s, true),
                None => return AgentResult::error(format!("Target not found for {op}: '{target}'.")),
            }
        };

        let title_arg = get_arg_str(params, "title").map(str::trim).filter(|s| !s.is_empty());
        let symbol_arg = get_arg_str(params, "symbol").map(str::trim).filter(|s| !s.is_empty());
        let wanted = match title_arg {
            Some(t) => Some(t),
            None if matches!(op, "auto_import" | "fix_imports") => Some("Import "),
            None => None,
        };

        let actions = match self
            .query_code_actions(&client, &sym, has_explicit_col, symbol_arg, wanted)
            .await
        {
            Ok(a) => a,
            Err(msg) => return AgentResult::error(msg),
        };

        let Some(wanted_title) = wanted else {
            let summaries: Vec<Value> = actions
                .iter()
                .map(|a| {
                    json!({
                        "title": a.get("title").and_then(Value::as_str).unwrap_or(""),
                        "kind": a.get("kind").and_then(Value::as_str),
                        "isPreferred": a.get("isPreferred").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect();
            return AgentResult::ok(
                format!(
                    "{} code action(s) at {}:{}.",
                    summaries.len(),
                    sym.rel_path,
                    sym.line
                ),
                json!({ "actions": summaries }),
            );
        };

        let wanted_lower = wanted_title.to_ascii_lowercase();
        let chosen = actions.iter().find(|a| {
            let title_match = a
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|t| t.to_ascii_lowercase().contains(&wanted_lower));
            if !title_match {
                return false;
            }
            // If caller specified `arguments.symbol`, prefer an import action naming that symbol.
            match symbol_arg {
                Some(sym_name) => a
                    .get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains(sym_name)),
                None => true,
            }
        }).or_else(|| {
            actions.iter().find(|a| {
                a.get("title")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.to_ascii_lowercase().contains(&wanted_lower))
            })
        });

        let Some(chosen) = chosen else {
            let available: Vec<&str> = actions
                .iter()
                .filter_map(|a| a.get("title").and_then(Value::as_str))
                .take(10)
                .collect();
            return AgentResult::error(format!(
                "No code action matching '{wanted_title}' at {}:{}.",
                sym.rel_path, sym.line
            ))
            .with_next(if available.is_empty() {
                vec![]
            } else {
                vec![format!("Available actions: {}", available.join(", "))]
            });
        };

        let edit_val = match chosen.get("edit") {
            Some(edit) if !edit.is_null() => edit.clone(),
            _ => match client
                .send_request("codeAction/resolve", Some(chosen.clone()))
                .await
            {
                Ok(resolved) => resolved.get("edit").cloned().unwrap_or(Value::Null),
                Err(e) => return AgentResult::error(format!("codeAction/resolve failed: {e}")),
            },
        };

        let label = chosen
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(op);
        self.finalize_workspace_edit(&client, label, &edit_val, mode)
            .await
    }

    async fn query_code_actions(
        &self,
        client: &RustLspClient,
        sym: &RustSymbolTarget,
        has_explicit_col: bool,
        symbol_hint: Option<&str>,
        wanted_title: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        let (uri, _) = client
            .sync_document(&sym.full_path)
            .await
            .map_err(|e| format!("Failed to sync '{}': {e}", sym.rel_path))?;

        let zero_line = sym.line.saturating_sub(1);
        let raw_diags = client
            .get_raw_diagnostics(&sym.full_path)
            .await
            .unwrap_or_default();

        // Collect raw LSP diagnostics touching `zero_line` to forward in `context.diagnostics`.
        let mut line_raw_diags: Vec<Value> = raw_diags
            .into_iter()
            .filter(|d| {
                let start_l = d
                    .get("range")
                    .and_then(|r| r.get("start"))
                    .and_then(|s| s.get("line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(u64::MAX) as usize;
                let end_l = d
                    .get("range")
                    .and_then(|r| r.get("end"))
                    .and_then(|e| e.get("line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(start_l as u64) as usize;
                zero_line >= start_l && zero_line <= end_l
            })
            .collect();
        // Errors first so diagnostic probes hit unresolved symbols immediately.
        line_raw_diags.sort_by_key(|d| d.get("severity").and_then(Value::as_u64).unwrap_or(9));

        let line_text = tokio::fs::read_to_string(&sym.full_path)
            .await
            .ok()
            .and_then(|s| s.lines().nth(zero_line).map(ToString::to_string))
            .unwrap_or_default();

        let probes = build_code_action_probes(
            &line_text,
            sym.column,
            has_explicit_col,
            symbol_hint,
            &line_raw_diags,
        );

        let wanted_lower = wanted_title.map(str::to_ascii_lowercase);
        let mut merged = Vec::new();
        let mut seen_titles = HashSet::new();
        let max_probes = if wanted_lower.is_some() { 10 } else { 6 };

        for (start_col, end_col) in probes.into_iter().take(max_probes) {
            let resp = client
                .send_request(
                    "textDocument/codeAction",
                    Some(json!({
                        "textDocument": { "uri": uri },
                        "range": {
                            "start": { "line": zero_line, "character": start_col },
                            "end": { "line": zero_line, "character": end_col },
                        },
                        "context": { "diagnostics": line_raw_diags },
                    })),
                )
                .await
                .map_err(|e| format!("textDocument/codeAction failed: {e}"))?;

            if let Some(arr) = resp.as_array() {
                let mut found_wanted = false;
                for action in arr {
                    let title = action
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !title.is_empty() && seen_titles.insert(title.to_string()) {
                        if let Some(ref w) = wanted_lower {
                            let title_ok = title.to_ascii_lowercase().contains(w);
                            let sym_ok = symbol_hint.is_none_or(|sh| title.contains(sh));
                            if title_ok && sym_ok {
                                found_wanted = true;
                            }
                        }
                        merged.push(action.clone());
                    }
                }
                if found_wanted {
                    break;
                }
            }
        }

        Ok(merged)
    }

    // -------------------------------------------------------------------------
    // Tool: cleanup
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_cleanup(&self, params: &Value) -> AgentResult {
        let _mutation_guard = self.inner.mutation_lock.lock().await;
        let profile = get_str(params, "profile")
            .unwrap_or("format")
            .trim()
            .to_ascii_lowercase();
        let target = get_str(params, "target").unwrap_or("").trim();
        let mode = get_str(params, "mode")
            .unwrap_or("preview")
            .trim()
            .to_ascii_lowercase();

        if matches!(
            profile.as_str(),
            "auto_import" | "fix_imports" | "code-actions" | "code_actions"
        ) {
            let op = if matches!(profile.as_str(), "code-actions" | "code_actions") {
                "code_action"
            } else {
                "auto_import"
            };
            return self.refactor_code_action(target, op, params, &mode).await;
        }

        if target.is_empty() {
            return AgentResult::error("cleanup(format) requires a target file path.");
        }

        let Some(full_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            if let Some(hint) = find_missing_file_hint(&self.inner.workspace_root, target) {
                return missing_file_hint_result(hint);
            }
            return AgentResult::error(format!("File not found for cleanup: '{target}'."));
        };

        // Prefer LSP `textDocument/formatting` when warm; auto-respawn if crashed.
        if let Some(client) = self.current_lsp_or_respawn() {
            if client.is_warm() {
                if let Ok((uri, _)) = client.sync_document(&full_path).await {
                    if let Ok(resp) = client
                        .send_request(
                            "textDocument/formatting",
                            Some(json!({
                                "textDocument": { "uri": uri },
                                "options": { "tabSize": 4, "insertSpaces": true },
                            })),
                        )
                        .await
                    {
                        if let Some(edits_arr) = resp.as_array() {
                            let edits: Vec<LspTextEdit> = edits_arr
                                .iter()
                                .filter_map(parse_lsp_text_edit)
                                .collect();
                            if edits.is_empty() {
                                let rel = self.relative_path(&full_path);
                                return AgentResult {
                                    status: "unchanged".to_string(),
                                    summary: format!("'{rel}' is already formatted."),
                                    data: Some(json!({ "file": rel, "mode": mode })),
                                    version: None,
                                    artifact: None,
                                    next: None,
                                    degraded: false,
                                };
                            }
                            if let Ok(original) = tokio::fs::read_to_string(&full_path).await {
                                let updated = apply_lsp_edits(&original, &edits);
                                if updated == original {
                                    let rel = self.relative_path(&full_path);
                                    return AgentResult {
                                        status: "unchanged".to_string(),
                                        summary: format!("'{rel}' is already formatted."),
                                        data: Some(json!({ "file": rel, "mode": mode })),
                                        version: None,
                                        artifact: None,
                                        next: None,
                                        degraded: false,
                                    };
                                }
                                let prepared = vec![(full_path.clone(), updated)];
                                let originals = vec![(full_path.clone(), original)];
                                let rel = self.relative_path(&full_path);
                                return self
                                    .finalize_prepared_writes(
                                        Some(&client),
                                        &format!("format '{rel}'"),
                                        prepared,
                                        originals,
                                        &mode,
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }
        }

        // Fallback to `rustfmt`.
        let res = run_rustfmt(&self.inner.workspace_root, &full_path, &mode).await;
        if matches!(mode.as_str(), "apply" | "commit") && res.status == "ok" {
            self.record_modified(&full_path);
            if let Some(client) = self.current_lsp() {
                let _ = client.sync_document(&full_path).await;
            }
        }
        res
    }

    // -------------------------------------------------------------------------
    // WorkspaceEdit preparation, atomic apply, preview transactions, undo
    // -------------------------------------------------------------------------
    async fn finalize_workspace_edit(
        &self,
        client: &RustLspClient,
        label: &str,
        workspace_edit: &Value,
        mode: &str,
    ) -> AgentResult {
        self.finalize_workspace_edit_with_names(client, label, workspace_edit, mode, None, None)
            .await
    }

    async fn finalize_workspace_edit_with_names(
        &self,
        client: &RustLspClient,
        label: &str,
        workspace_edit: &Value,
        mode: &str,
        old_name: Option<String>,
        new_name: Option<String>,
    ) -> AgentResult {
        let (prepared, originals) = self.prepare_file_writes(workspace_edit);
        if prepared.is_empty() {
            return AgentResult::error(format!("Operation '{label}' produced no file changes."));
        }
        self.finalize_prepared_writes_with_names(
            Some(client),
            label,
            prepared,
            originals,
            mode,
            old_name,
            new_name,
        )
        .await
    }

    async fn finalize_prepared_writes(
        &self,
        client: Option<&RustLspClient>,
        label: &str,
        prepared: Vec<(PathBuf, String)>,
        originals: Vec<(PathBuf, String)>,
        mode: &str,
    ) -> AgentResult {
        self.finalize_prepared_writes_with_names(client, label, prepared, originals, mode, None, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_prepared_writes_with_names(
        &self,
        client: Option<&RustLspClient>,
        label: &str,
        prepared: Vec<(PathBuf, String)>,
        originals: Vec<(PathBuf, String)>,
        mode: &str,
        old_name: Option<String>,
        new_name: Option<String>,
    ) -> AgentResult {
        let diffs = self.build_compact_diffs(&originals, &prepared);
        let rel_files: Vec<String> = prepared
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();

        if matches!(mode, "apply" | "commit") {
            if let Err(err) = self.write_files_atomically(&prepared, client).await {
                return AgentResult::error(format!("Failed to write files for {label}: {err}"));
            }
            let undo_id = self.store_undo(label.to_string(), originals);
            let errors = match client {
                Some(c) => self.count_post_edit_errors(c, &prepared).await,
                None => 0,
            };
            let mut data = json!({
                "mode": "applied",
                "undoId": undo_id,
                "files": rel_files,
                "errors": errors,
                "diffs": diffs,
            });
            if let Some(old) = old_name {
                data["oldName"] = json!(old);
            }
            if let Some(new) = new_name {
                data["newName"] = json!(new);
            }
            return AgentResult::ok(
                format!(
                    "Applied {label} across {} file(s); post-edit diagnostics: {errors} error(s).",
                    rel_files.len()
                ),
                data,
            )
            .with_next(vec![format!(
                "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
            )]);
        }

        // Preview mode: NEVER touch canonical files on disk!
        let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx:{seq:04}");
        if let Ok(mut map) = self.inner.pending_transactions.lock() {
            map.insert(
                tx_id.clone(),
                PendingTransaction {
                    label: label.to_string(),
                    old_name,
                    new_name,
                    prepared,
                    originals,
                    created_files: Vec::new(),
                    files_to_delete: Vec::new(),
                },
            );
        }

        AgentResult::ok(
            format!(
                "Preview {label}: {} file(s) would change (no files written).",
                rel_files.len()
            ),
            json!({
                "mode": "preview",
                "transaction": tx_id,
                "files": rel_files,
                "diffs": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
        )])
    }

    async fn commit_transaction(&self, tx_id: &str) -> AgentResult {
        let key = tx_id.trim();
        let tx = self
            .inner
            .pending_transactions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(key));
        let Some(tx) = tx else {
            return AgentResult::error(format!("Unknown or expired transaction '{key}'."));
        };

        let client = self.current_lsp();
        if !tx.prepared.is_empty() {
            if let Err(err) = self
                .write_files_atomically(&tx.prepared, client.as_ref())
                .await
            {
                return AgentResult::error(format!("Failed to commit '{key}': {err}"));
            }
        }
        for del in &tx.files_to_delete {
            if del.exists() {
                if let Err(err) = tokio::fs::remove_file(del).await {
                    return AgentResult::error(format!(
                        "Failed to remove '{}' during commit '{key}': {err}",
                        self.relative_path(del)
                    ));
                }
            }
            self.record_modified(del);
        }

        let undo_id = self.store_undo_with_created(tx.label.clone(), tx.originals, tx.created_files);
        let errors = match client.as_ref() {
            Some(c) => self.count_post_edit_errors(c, &tx.prepared).await,
            None => 0,
        };
        let rel_files: Vec<String> = tx
            .prepared
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();

        let mut data = json!({
            "mode": "applied",
            "transaction": key,
            "undoId": undo_id,
            "files": rel_files,
            "errors": errors,
        });
        if let Some(old) = tx.old_name {
            data["oldName"] = json!(old);
        }
        if let Some(new) = tx.new_name {
            data["newName"] = json!(new);
        }

        AgentResult::ok(
            format!(
                "Committed {key} ({}, {} file(s)); post-edit diagnostics: {errors} error(s).",
                tx.label,
                rel_files.len()
            ),
            data,
        )
    }

    async fn undo_transaction(&self, undo_id: Option<&str>) -> AgentResult {
        let key = match undo_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => explicit.to_string(),
            None => match self
                .inner
                .last_undo_id
                .lock()
                .ok()
                .and_then(|g| g.clone())
            {
                Some(last) => last,
                None => return AgentResult::error("No applied transaction available to undo."),
            },
        };

        let undo = self
            .inner
            .undo_transactions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&key));
        let Some(undo) = undo else {
            return AgentResult::error(format!("Unknown or already undone transaction '{key}'."));
        };

        let client = self.current_lsp();
        if !undo.originals.is_empty() {
            if let Err(err) = self
                .write_files_atomically(&undo.originals, client.as_ref())
                .await
            {
                return AgentResult::error(format!("Failed to undo '{key}': {err}"));
            }
        }
        for created in &undo.created_files {
            if created.exists() {
                if let Err(err) = tokio::fs::remove_file(created).await {
                    return AgentResult::error(format!(
                        "Failed to remove created file '{}' during undo: {err}",
                        self.relative_path(created)
                    ));
                }
            }
            // Remove now-empty directory created by `split_to_dir_mod` / `move_file` (no-op if non-empty).
            if let Some(parent) = created.parent() {
                let _ = tokio::fs::remove_dir(parent).await;
            }
            self.record_modified(created);
        }

        let errors = match client.as_ref() {
            Some(c) => self.count_post_edit_errors(c, &undo.originals).await,
            None => 0,
        };
        let mut rel_files: Vec<String> = undo
            .originals
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();
        for created in &undo.created_files {
            rel_files.push(self.relative_path(created));
        }

        AgentResult::ok(
            format!(
                "Undid {key} ({}, restored {} file(s){}); post-undo diagnostics: {errors} error(s).",
                undo.label,
                undo.originals.len(),
                if undo.created_files.is_empty() {
                    String::new()
                } else {
                    format!(", deleted {} created file(s)", undo.created_files.len())
                }
            ),
            json!({
                "mode": "undone",
                "undoId": key,
                "files": rel_files,
                "errors": errors,
            }),
        )
    }

    pub(crate) fn store_undo(&self, label: String, originals: Vec<(PathBuf, String)>) -> String {
        self.store_undo_with_created(label, originals, Vec::new())
    }

    pub(crate) fn store_undo_with_created(
        &self,
        label: String,
        originals: Vec<(PathBuf, String)>,
        created_files: Vec<PathBuf>,
    ) -> String {
        let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
        let undo_id = format!("undo:{seq:04}");
        if let Ok(mut map) = self.inner.undo_transactions.lock() {
            map.insert(
                undo_id.clone(),
                UndoTransaction {
                    label,
                    originals,
                    created_files,
                },
            );
        }
        if let Ok(mut last) = self.inner.last_undo_id.lock() {
            *last = Some(undo_id.clone());
        }
        undo_id
    }

    fn prepare_file_writes(
        &self,
        workspace_edit: &Value,
    ) -> (FileWriteBatch, FileWriteBatch) {
        let by_file = extract_workspace_edits(workspace_edit);
        let mut paths: Vec<PathBuf> = by_file.keys().cloned().collect();
        paths.sort();

        let mut prepared = Vec::new();
        let mut originals = Vec::new();
        for full_path in paths {
            if !is_inside_workspace(&self.inner.workspace_root, &full_path) || !full_path.is_file() {
                continue;
            }
            let Some(edits) = by_file.get(&full_path) else {
                continue;
            };
            if edits.is_empty() {
                continue;
            }
            let Ok(original) = std::fs::read_to_string(&full_path) else {
                continue;
            };
            let updated = apply_lsp_edits(&original, edits);
            if updated != original {
                originals.push((full_path.clone(), original));
                prepared.push((full_path, updated));
            }
        }
        (prepared, originals)
    }

    pub(crate) async fn write_files_atomically(
        &self,
        files: &[(PathBuf, String)],
        client: Option<&RustLspClient>,
    ) -> Result<(), String> {
        let pid = std::process::id();
        for (full_path, content) in files {
            let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
            let parent = full_path
                .parent()
                .ok_or_else(|| format!("Invalid target path '{}'", full_path.display()))?;
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("create_dir_all failed for '{}': {e}", parent.display()))?;
            let tmp_name = format!(".semantic-tmp-{pid}-{seq}");
            let tmp_path = parent.join(tmp_name);

            tokio::fs::write(&tmp_path, content.as_bytes())
                .await
                .map_err(|e| format!("write temp failed for '{}': {e}", full_path.display()))?;

            if let Err(rename_err) = tokio::fs::rename(&tmp_path, full_path).await {
                // Fallback if Windows antivirus holds a momentary rename lock: direct write + remove temp.
                let write_res = tokio::fs::write(full_path, content.as_bytes()).await;
                let _ = tokio::fs::remove_file(&tmp_path).await;
                if let Err(w_err) = write_res {
                    return Err(format!(
                        "atomic replace failed ({rename_err}); fallback write failed ({w_err})"
                    ));
                }
            }

            self.record_modified(full_path);
            if let Some(c) = client {
                let _ = c.sync_document(full_path).await;
            }
        }
        Ok(())
    }

    async fn count_post_edit_errors(
        &self,
        client: &RustLspClient,
        files: &[(PathBuf, String)],
    ) -> usize {
        let mut errors = 0usize;
        for (path, _) in files {
            if let Ok(diags) = client.get_diagnostics(path).await {
                errors += diags.iter().filter(|d| d.severity == "Error").count();
            }
        }
        errors
    }

    pub(crate) fn build_compact_diffs(
        &self,
        originals: &[(PathBuf, String)],
        prepared: &[(PathBuf, String)],
    ) -> Vec<Value> {
        let mut diffs = Vec::new();
        for ((path, before), (_, after)) in originals.iter().zip(prepared.iter()) {
            let (changed_lines, changes) = compute_compact_line_diff(before, after);
            diffs.push(json!({
                "file": self.relative_path(path),
                "changedLines": changed_lines,
                "changes": changes,
            }));
        }
        diffs
    }
}

/// Builds prioritized UTF-16 `(start_col, end_col)` probe ranges on a single source line
/// for `textDocument/codeAction` (explicit col -> `arguments.symbol` -> diagnostics ->
/// UpperCamelCase type/path identifiers -> remaining identifiers).
fn build_code_action_probes(
    line_text: &str,
    sym_col: u32,
    has_explicit_col: bool,
    symbol_hint: Option<&str>,
    line_raw_diags: &[Value],
) -> Vec<(u32, u32)> {
    let mut probes: Vec<(u32, u32)> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();

    let mut push_unique = |s: u32, e: u32| {
        if seen.insert(s) {
            probes.push((s, e.max(s + 1)));
        }
    };

    // 1. Explicit column (`file:line:col` or resolved symbol target).
    if has_explicit_col {
        push_unique(sym_col, sym_col + 1);
    }

    // 2. Explicit `arguments.symbol` occurrence on this line.
    if let Some(hint) = symbol_hint {
        for (start_col, end_col, ident) in extract_line_identifiers(line_text) {
            if ident == hint {
                push_unique(start_col, end_col);
            }
        }
    }

    // 3. Raw diagnostic ranges on this line (already sorted Errors-first).
    for diag in line_raw_diags {
        if let Some(range) = diag.get("range") {
            let s = range
                .get("start")
                .and_then(|p| p.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let e = range
                .get("end")
                .and_then(|p| p.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(u64::from(s + 1)) as u32;
            push_unique(s, e);
        }
    }

    // 4. Candidate identifier tokens on this line (UpperCamelCase types/traits first, then others).
    let idents = extract_line_identifiers(line_text);
    for &(start_col, end_col, ident) in &idents {
        if ident.chars().next().is_some_and(|c| c.is_ascii_uppercase())
            && !is_rust_keyword_or_primitive(ident)
        {
            push_unique(start_col, end_col);
        }
    }
    for &(start_col, end_col, ident) in &idents {
        if !is_rust_keyword_or_primitive(ident) {
            push_unique(start_col, end_col);
        }
    }

    // Fallback to sym_col if the line had no identifiers.
    if probes.is_empty() {
        probes.push((sym_col, sym_col + 1));
    }
    probes
}

fn extract_line_identifiers(line_text: &str) -> Vec<(u32, u32, &str)> {
    let code = crate::syntax::strip_line_comment(line_text);
    let bytes = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut in_str = false;

    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code[start..i];
            let s_col = byte_col_to_utf16(code, start);
            let e_col = byte_col_to_utf16(code, i);
            out.push((s_col, e_col, ident));
        } else {
            i += 1;
        }
    }
    out
}

fn is_rust_keyword_or_primitive(ident: &str) -> bool {
    matches!(
        ident,
        "pub"
            | "fn"
            | "let"
            | "mut"
            | "return"
            | "impl"
            | "struct"
            | "enum"
            | "trait"
            | "use"
            | "mod"
            | "const"
            | "static"
            | "type"
            | "where"
            | "async"
            | "await"
            | "unsafe"
            | "extern"
            | "ref"
            | "if"
            | "else"
            | "match"
            | "for"
            | "in"
            | "while"
            | "loop"
            | "break"
            | "continue"
            | "as"
            | "crate"
            | "self"
            | "super"
            | "Self"
            | "true"
            | "false"
            | "move"
            | "dyn"
            | "i8"
            | "i16"
            | "i32"
            | "i64"
            | "i128"
            | "isize"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "u128"
            | "usize"
            | "f32"
            | "f64"
            | "bool"
            | "str"
            | "char"
    )
}

fn parse_build_bool(params: &Value, key: &str, default: bool) -> bool {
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

fn parse_build_u64(params: &Value, key: &str) -> Option<u64> {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_build_str_list(params: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for &key in keys {
        let raw = params
            .get(key)
            .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
        match raw {
            Some(Value::Array(arr)) => {
                for v in arr {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(s.to_string());
                    }
                }
            }
            Some(Value::String(s)) => {
                for part in s.split_whitespace() {
                    if !part.is_empty() {
                        out.push(part.to_string());
                    }
                }
            }
            _ => {}
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

fn parse_build_env_map(params: &Value) -> Vec<(String, String)> {
    let raw = params
        .get("env")
        .or_else(|| params.get("arguments").and_then(|a| a.get("env")));
    let Some(Value::Object(map)) = raw else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(map.len());
    for (k, v) in map {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let val = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        out.push((key.to_string(), val));
    }
    out
}

/// Expands a declaration's 1-based `start_line` upward to capture contiguous doc comments (`///`)
/// and outer attributes (`#[...]`) so `safe_delete` does not leave orphaned attributes behind.
fn expand_leading_rust_trivia(content: &str, start_line: usize) -> usize {
    let lines: Vec<&str> = content.lines().collect();
    let mut cur = start_line;
    while cur > 1 {
        let prev = lines.get(cur - 2).map(|l| l.trim()).unwrap_or("");
        if prev.starts_with("///") || prev.starts_with("#[") {
            cur -= 1;
        } else {
            break;
        }
    }
    cur
}

/// Removes 1-based inclusive `[start_line..=end_line]` cleanly, collapsing one redundant blank line.
fn remove_line_range_clean(content: &str, start_line: usize, end_line: usize) -> String {
    let segments: Vec<&str> = content.split_inclusive('\n').collect();
    if start_line == 0 || start_line > segments.len() {
        return content.to_string();
    }
    let s_idx = start_line - 1;
    let mut e_idx = end_line.min(segments.len()); // exclusive
    // Collapse one trailing blank line if removing the item leaves two adjacent blank lines or leading blank line.
    if e_idx < segments.len() && segments[e_idx].trim().is_empty() {
        let prev_is_blank_or_start = s_idx == 0 || segments[s_idx - 1].trim().is_empty();
        if prev_is_blank_or_start {
            e_idx += 1;
        }
    }
    let mut out = String::with_capacity(content.len());
    for seg in &segments[..s_idx] {
        out.push_str(seg);
    }
    for seg in &segments[e_idx..] {
        out.push_str(seg);
    }
    out
}
