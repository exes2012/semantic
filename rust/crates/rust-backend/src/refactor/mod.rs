pub mod atomic_fs;
mod build;
pub mod tx;
mod verify;

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use crate::backend::{get_arg_str, get_str, lsp_ready_timeout, PendingTransaction, RustWorkspaceBackend};
use crate::cargo::run_rustfmt;
use crate::lsp::RustLspClient;
use crate::protocol::{apply_lsp_edits, byte_col_to_utf16, parse_lsp_text_edit, LspTextEdit};
use crate::reads::{missing_file_hint_result, RustSymbolTarget};
use crate::uri::{find_missing_file_hint, resolve_existing_file};
use crate::AgentResult;

pub(super) const DEFAULT_VERIFY_LIMIT: usize = 50;
pub(super) const MAX_VERIFY_LIMIT: usize = 500;

impl RustWorkspaceBackend {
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
            "extract_module" => self.refactor_extract_module(target, params, &mode).await,
            "move_items" => self.refactor_move_items(target, params, &mode).await,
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
                "Unsupported Rust refactor operation '{other}'. Supported: edit, create_file, rename, safe_delete, split_to_dir_mod, extract_module, move_items, delete_file, move_file, rewrite_use_path, auto_import, code_action, commit, undo."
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
            if let Err(err) = self
                .write_files_atomically(&prepared, &originals, Some(&client))
                .await
            {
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
