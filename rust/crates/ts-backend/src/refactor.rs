//! Surgical TypeScript & Angular refactoring: edit, create_file, atomic `.ts` + `.html` batch,
//! auto-import via LSP `codeAction`, Myers hunk-diff, `rename`, `safe_delete`, `cleanup`, and `undo`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use rust_backend::diff::compute_compact_line_diff;
use rust_backend::protocol::{apply_lsp_edits, extract_workspace_edits};
use rust_backend::uri::{is_inside_workspace, path_key, resolve_existing_file};
use rust_backend::AgentResult;
use serde_json::{json, Value};

use crate::backend::{
    get_arg_str, get_bool, get_str, PendingTsTransaction, TsWorkspaceBackend, UndoTsTransaction,
};
use crate::lsp::TsLspClient;
use crate::syntax::{
    find_html_member_references, is_ts_or_js_file, is_tsx_or_jsx_file, parse_ts_declarations,
    resolve_angular_companion,
};

struct WorkingTsFile {
    full_path: PathBuf,
    rel_path: String,
    original: String,
    current: String,
    is_new: bool,
}

struct TsEditSpec {
    target: String,
    position: String,
    code: String,
    old_text: Option<String>,
    new_text: Option<String>,
    create: bool,
    overwrite: bool,
}

impl TsWorkspaceBackend {
    pub(crate) async fn handle_refactor(&self, params: &Value) -> AgentResult {
        let _guard = self.inner.mutation_lock.lock().await;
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
            "edit" | "apply_patch" | "patch" | "add_member" | "insert" | "replace"
            | "create_file" => self.refactor_semantic_edit(&op, target, &mode, params).await,
            "rename" => self.refactor_rename(target, &mode, params).await,
            "safe_delete" | "delete" => self.refactor_safe_delete(target, &mode).await,
            "auto_import" => self.refactor_auto_import(target, &mode).await,
            "commit" => self.commit_transaction(target).await,
            "undo" => self.undo_transaction(target).await,
            other => AgentResult::error(format!(
                "Unsupported TypeScript refactor operation '{other}'. Use edit, create_file, rename, safe_delete, auto_import, commit, or undo."
            )),
        }
    }

    pub(crate) async fn handle_cleanup(&self, params: &Value) -> AgentResult {
        let _guard = self.inner.mutation_lock.lock().await;
        let target = get_str(params, "target").unwrap_or("").trim();
        let mode = get_str(params, "mode")
            .unwrap_or("preview")
            .trim()
            .to_ascii_lowercase();
        let profile = get_str(params, "profile")
            .unwrap_or("safe")
            .trim()
            .to_ascii_lowercase();
        if target.is_empty() {
            return AgentResult::error("cleanup requires target file path.");
        }
        match profile.as_str() {
            "auto_import" | "safe" | "code-actions" => {
                self.refactor_auto_import(target, &mode).await
            }
            "format" => self.cleanup_format(target, &mode).await,
            other => AgentResult::error(format!(
                "Unsupported cleanup profile '{other}'. Use format, auto_import, code-actions, or safe."
            )),
        }
    }

    // -------------------------------------------------------------------------
    // Surgical edit + create_file + atomic `.ts` & `.html` batch + auto-import
    // -------------------------------------------------------------------------
    async fn refactor_semantic_edit(
        &self,
        op: &str,
        default_target: &str,
        mode: &str,
        params: &Value,
    ) -> AgentResult {
        let specs = match parse_ts_edit_specs(op, default_target, params) {
            Ok(s) => s,
            Err(msg) => return AgentResult::error(msg),
        };
        let auto_import = get_bool(params, "autoImport", true);
        let verify_after = get_bool(params, "verify", true);

        let mut working: HashMap<String, WorkingTsFile> = HashMap::new();
        let mut order: Vec<String> = Vec::new();

        for (idx, spec) in specs.iter().enumerate() {
            let label = format!("Edit [{}/{}] ({})", idx + 1, specs.len(), spec.target);
            if spec.create {
                let raw_path = spec.target.replace('\\', "/");
                let candidate = if Path::new(&raw_path).is_absolute() {
                    PathBuf::from(&raw_path)
                } else {
                    self.inner.workspace_root.join(&raw_path)
                };
                if !is_inside_workspace(&self.inner.workspace_root, &candidate) {
                    return AgentResult::error(format!("{label}: Path escapes workspace root."));
                }
                if candidate.exists() && !spec.overwrite {
                    return AgentResult::error(format!(
                        "{label}: File '{}' already exists. Pass overwrite=true to replace.",
                        self.relative_path(&candidate)
                    ));
                }
                let key = path_key(&candidate);
                let mut content = spec.code.clone();
                if !content.is_empty() && !content.ends_with('\n') {
                    content.push('\n');
                }
                if !working.contains_key(&key) {
                    order.push(key.clone());
                }
                working.insert(
                    key,
                    WorkingTsFile {
                        rel_path: self.relative_path(&candidate),
                        full_path: candidate,
                        original: String::new(),
                        current: content,
                        is_new: true,
                    },
                );
                continue;
            }

            let (full_path, sym_name, line_range) =
                match self.resolve_edit_target(&spec.target).await {
                    Ok(v) => v,
                    Err(e) => return AgentResult::error(format!("{label}: {e}")),
                };
            let key = path_key(&full_path);
            if !working.contains_key(&key) {
                let Ok(orig) = tokio::fs::read_to_string(&full_path).await else {
                    return AgentResult::error(format!(
                        "{label}: Failed to read '{}'.",
                        full_path.display()
                    ));
                };
                working.insert(
                    key.clone(),
                    WorkingTsFile {
                        rel_path: self.relative_path(&full_path),
                        full_path: full_path.clone(),
                        original: orig.clone(),
                        current: orig,
                        is_new: false,
                    },
                );
                order.push(key.clone());
            }

            let wf = working.get_mut(&key).unwrap();
            let updated = if let Some(ref old_text) = spec.old_text {
                let new_text = spec.new_text.as_deref().unwrap_or("");
                match apply_patch_indent_tolerant(&wf.current, old_text, new_text) {
                    Ok(u) => u,
                    Err(e) => return AgentResult::error(format!("{label}: {e}")),
                }
            } else if let Some((s, e)) = line_range {
                replace_line_range(&wf.current, s, e, &spec.code)
            } else if let Some(ref sname) = sym_name {
                match apply_ts_symbol_edit(
                    &wf.current,
                    is_tsx_or_jsx_file(&wf.full_path),
                    sname,
                    &spec.position,
                    &spec.code,
                ) {
                    Ok(u) => u,
                    Err(e) => return AgentResult::error(format!("{label}: {e}")),
                }
            } else if spec.position == "replace" {
                spec.code.clone()
            } else {
                return AgentResult::error(format!(
                    "{label}: Provide oldText/newText, a line range file:start-end, or a TypeScript symbol target."
                ));
            };
            wf.current = updated;
        }

        let changed_keys: Vec<String> = order
            .into_iter()
            .filter(|k| working.get(k).is_some_and(|w| w.is_new || w.current != w.original))
            .collect();
        if changed_keys.is_empty() {
            return AgentResult {
                status: "unchanged".to_string(),
                summary: "Edit produced no file changes.".to_string(),
                data: Some(json!({ "changed": false })),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }

        let orig_pairs: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .map(|k| (working[k].full_path.clone(), working[k].original.clone()))
            .collect();
        let undo_originals: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .filter(|k| !working[*k].is_new)
            .map(|k| (working[k].full_path.clone(), working[k].original.clone()))
            .collect();
        let created_files: Vec<PathBuf> = changed_keys
            .iter()
            .filter(|k| working[*k].is_new)
            .map(|k| working[k].full_path.clone())
            .collect();
        let prepared: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .map(|k| (working[k].full_path.clone(), working[k].current.clone()))
            .collect();
        let rel_files: Vec<String> = changed_keys
            .iter()
            .map(|k| working[k].rel_path.clone())
            .collect();
        let label = if rel_files.len() == 1 {
            format!("edit '{}'", rel_files[0])
        } else {
            format!("edit {} file(s)", rel_files.len())
        };

        if mode != "apply" && mode != "commit" {
            let diffs = self.build_compact_diffs(&orig_pairs, &prepared);
            let tx_id = self.store_pending(PendingTsTransaction {
                label: label.clone(),
                prepared_files: prepared,
                originals: undo_originals,
                created_files,
                old_name: None,
            });
            return AgentResult::ok(
                format!("Preview {label} ({} file(s)).", rel_files.len()),
                json!({
                    "mode": "preview",
                    "transactionId": tx_id,
                    "files": rel_files,
                    "diff": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        let client = self.try_get_warm_lsp_briefly().await;
        if let Err(e) = self.write_files_atomically(&prepared, client.as_ref()).await {
            return AgentResult::error(format!("Failed to write edited file(s): {e}"));
        }

        let mut added_imports = Vec::new();
        if auto_import {
            if let Some(ref c) = client {
                for k in &changed_keys {
                    let full_path = working[k].full_path.clone();
                    if !is_ts_or_js_file(&full_path) {
                        continue;
                    }
                    let current = working[k].current.clone();
                    let (next_text, added) = self
                        .auto_import_in_ts_file(c, &full_path, &current)
                        .await;
                    if next_text != current
                        && self
                            .write_files_atomically(&[(full_path.clone(), next_text.clone())], Some(c))
                            .await
                            .is_ok()
                    {
                        working.get_mut(k).unwrap().current = next_text;
                        added_imports.extend(added);
                    }
                }
            }
        }

        let undo_id = self.store_undo(label.clone(), undo_originals, created_files);
        let final_pairs: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .map(|k| (working[k].full_path.clone(), working[k].current.clone()))
            .collect();
        let diffs = self.build_compact_diffs(&orig_pairs, &final_pairs);

        let mut diag_items = Vec::new();
        let mut errors = 0usize;
        let mut warnings = 0usize;
        let mut verified = false;

        if verify_after {
            if let Some(ref c) = client {
                for k in &changed_keys {
                    let full = &working[k].full_path;
                    if !is_ts_or_js_file(full) {
                        continue;
                    }
                    if let Ok(diags) = c.get_diagnostics(full).await {
                        verified = true;
                        for d in diags {
                            if d.severity == "Error" {
                                errors += 1;
                            } else if d.severity == "Warning" {
                                warnings += 1;
                            } else {
                                continue;
                            }
                            diag_items.push(json!({
                                "file": self.relative_path(Path::new(&d.file)),
                                "line": d.line,
                                "col": d.column,
                                "severity": d.severity,
                                "code": d.code,
                                "message": d.message,
                            }));
                        }
                    }
                }
            }
        }

        let import_note = if added_imports.is_empty() {
            String::new()
        } else {
            format!(" Auto-imported: {}.", added_imports.join(", "))
        };
        let verify_note = if verified {
            format!(" Diagnostics: {errors} error(s), {warnings} warning(s).")
        } else {
            String::new()
        };

        let mut data = json!({
            "mode": "applied",
            "undoId": undo_id,
            "files": rel_files,
            "diff": diffs,
            "verified": verified,
            "diagnostics": { "errors": errors, "warnings": warnings, "items": diag_items },
        });
        if !added_imports.is_empty() {
            data["addedImports"] = json!(added_imports);
        }

        AgentResult::ok(
            format!("Applied {label}.{import_note}{verify_note}"),
            data,
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }

    async fn auto_import_in_ts_file(
        &self,
        client: &TsLspClient,
        full_path: &Path,
        initial_text: &str,
    ) -> (String, Vec<String>) {
        let mut text = initial_text.to_string();
        let mut added = Vec::new();
        for _pass in 0..6 {
            let Ok(raw_diags) = client.get_raw_diagnostics(full_path).await else {
                break;
            };
            let unresolved: Vec<Value> = raw_diags
                .into_iter()
                .filter(|d| {
                    let code = d.get("code").and_then(Value::as_i64).unwrap_or(0);
                    matches!(code, 2304 | 2552 | 2307)
                        || d.get("message")
                            .and_then(Value::as_str)
                            .is_some_and(|m| m.contains("Cannot find name"))
                })
                .collect();
            if unresolved.is_empty() {
                break;
            }
            let Ok((uri, _)) = client.sync_document(full_path).await else {
                break;
            };
            let mut applied_any = false;
            for diag in unresolved {
                let Some(range) = diag.get("range") else {
                    continue;
                };
                let Ok(resp) = client
                    .send_request(
                        "textDocument/codeAction",
                        Some(json!({
                            "textDocument": { "uri": uri },
                            "range": range,
                            "context": { "diagnostics": [diag], "only": ["quickfix"] },
                        })),
                    )
                    .await
                else {
                    continue;
                };
                let Some(actions) = resp.as_array() else {
                    continue;
                };
                let import_actions: Vec<&Value> = actions
                    .iter()
                    .filter(|a| {
                        a.get("title").and_then(Value::as_str).is_some_and(|t| {
                            t.starts_with("Add import from ")
                                || t.starts_with("Import '")
                                || t.starts_with("Update import from ")
                        })
                    })
                    .collect();
                if import_actions.len() != 1 {
                    continue;
                }
                let chosen = import_actions[0];
                let title = chosen
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Import")
                    .to_string();
                let edit_val = match chosen.get("edit") {
                    Some(e) if !e.is_null() => e.clone(),
                    _ => match client
                        .send_request("codeAction/resolve", Some(chosen.clone()))
                        .await
                    {
                        Ok(r) => r.get("edit").cloned().unwrap_or(Value::Null),
                        Err(_) => Value::Null,
                    },
                };
                let by_file = extract_workspace_edits(&edit_val);
                if let Some((_, edits)) = by_file
                    .iter()
                    .find(|(p, _)| path_key(p) == path_key(full_path))
                {
                    let next = apply_lsp_edits(&text, edits);
                    if next != text {
                        text = next;
                        added.push(title);
                        let _ = self
                            .write_files_atomically(&[(full_path.to_path_buf(), text.clone())], Some(client))
                            .await;
                        applied_any = true;
                        break;
                    }
                }
            }
            if !applied_any {
                break;
            }
        }
        (text, added)
    }

    // -------------------------------------------------------------------------
    // Rename (LSP workspace edit; hub.rs adds residualTextMatches for .html!)
    // -------------------------------------------------------------------------
    async fn refactor_rename(&self, target: &str, mode: &str, params: &Value) -> AgentResult {
        let Some(new_name) = get_arg_str(params, "newName")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentResult::error("rename requires arguments.newName.");
        };
        let Some(sym) = self.resolve_symbol_target(target).await else {
            return AgentResult::error(format!("Symbol not found for rename: '{target}'."));
        };
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}'.", sym.rel_path));
        };
        self.preopen_symbol_mentioning_files(&client, &sym.name, &sym.full_path)
            .await;
        let resp = match client
            .send_request(
                "textDocument/rename",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.col },
                    "newName": new_name,
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("TS rename failed: {e}")),
        };
        let by_file = extract_workspace_edits(&resp);
        if by_file.is_empty() {
            return AgentResult::error(format!("TS LSP returned no rename edits for '{}'.", sym.name));
        }

        let mut originals = Vec::new();
        let mut prepared = Vec::new();
        let mut rel_files = Vec::new();
        for (path, edits) in by_file {
            if !is_inside_workspace(&self.inner.workspace_root, &path) {
                continue;
            }
            let Ok(orig) = tokio::fs::read_to_string(&path).await else {
                continue;
            };
            let next = apply_lsp_edits(&orig, &edits);
            if next != orig {
                rel_files.push(self.relative_path(&path));
                originals.push((path.clone(), orig));
                prepared.push((path, next));
            }
        }
        if prepared.is_empty() {
            return AgentResult::error("Rename produced no workspace file edits.");
        }

        let diffs = self.build_compact_diffs(&originals, &prepared);
        let label = format!("rename '{}' -> '{new_name}'", sym.name);
        if mode == "apply" || mode == "commit" {
            if let Err(e) = self.write_files_atomically(&prepared, Some(&client)).await {
                return AgentResult::error(format!("Failed to apply rename: {e}"));
            }
            let undo_id = self.store_undo(label.clone(), originals, Vec::new());
            return AgentResult::ok(
                format!("Applied {label} across {} file(s).", rel_files.len()),
                json!({
                    "mode": "applied",
                    "oldName": sym.name,
                    "newName": new_name,
                    "undoId": undo_id,
                    "files": rel_files,
                    "diff": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
            )]);
        }

        let tx_id = self.store_pending(PendingTsTransaction {
            label: label.clone(),
            prepared_files: prepared,
            originals,
            created_files: Vec::new(),
            old_name: Some(sym.name.clone()),
        });
        AgentResult::ok(
            format!("Preview {label} across {} file(s).", rel_files.len()),
            json!({
                "mode": "preview",
                "oldName": sym.name,
                "newName": new_name,
                "transactionId": tx_id,
                "files": rel_files,
                "diff": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
        )])
    }

    // -------------------------------------------------------------------------
    // Safe delete (checks TS LSP references + Angular paired .component.html!)
    // -------------------------------------------------------------------------
    async fn refactor_safe_delete(&self, target: &str, mode: &str) -> AgentResult {
        let Some(sym) = self.resolve_symbol_target(target).await else {
            return AgentResult::error(format!("Symbol not found for safe_delete: '{target}'."));
        };
        let Some(ref decl) = sym.decl else {
            return AgentResult::error(format!(
                "Could not locate declaration block for '{}'.",
                sym.name
            ));
        };
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}'.", sym.rel_path));
        };
        self.preopen_symbol_mentioning_files(&client, &sym.name, &sym.full_path)
            .await;
        let resp = match client
            .send_request(
                "textDocument/references",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.col },
                    "context": { "includeDeclaration": false },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("safe_delete reference check failed: {e}")),
        };
        let mut live_refs: Vec<String> = self
            .convert_locations(&resp)
            .into_iter()
            .filter(|loc| {
                let f = loc.get("file").and_then(Value::as_str).unwrap_or("");
                let l = loc.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
                !(f.eq_ignore_ascii_case(&sym.rel_path) && l >= decl.start_line && l <= decl.end_line)
            })
            .map(|loc| {
                format!(
                    "{}:{} | {}",
                    loc.get("file").and_then(Value::as_str).unwrap_or("?"),
                    loc.get("line").and_then(Value::as_u64).unwrap_or(0),
                    loc.get("text").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();

        // Angular safety guard: also verify zero references in paired `.component.html`!
        if let Some(comp) = resolve_angular_companion(&sym.full_path, None) {
            if let Some(tpl) = comp.template_path {
                if let Ok(html) = std::fs::read_to_string(&tpl) {
                    let tpl_rel = self.relative_path(&tpl);
                    for (line_1, txt) in find_html_member_references(&html, &sym.name) {
                        live_refs.push(format!("{tpl_rel}:{line_1} [template] | {txt}"));
                    }
                }
            }
        }

        if !live_refs.is_empty() {
            let sample = live_refs.iter().take(6).cloned().collect::<Vec<_>>().join("; ");
            return AgentResult::error(format!(
                "Safe delete rejected: '{}' still has {} live reference(s): {sample}",
                sym.name,
                live_refs.len()
            ));
        }

        let Ok(orig) = tokio::fs::read_to_string(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to read '{}'.", sym.rel_path));
        };
        let start = expand_leading_ts_trivia(&orig, decl.start_line);
        let updated = remove_line_range_clean(&orig, start, decl.end_line);
        let originals = vec![(sym.full_path.clone(), orig)];
        let prepared = vec![(sym.full_path.clone(), updated)];
        let diffs = self.build_compact_diffs(&originals, &prepared);
        let label = format!("safe_delete '{}'", sym.name);

        if mode == "apply" || mode == "commit" {
            if let Err(e) = self.write_files_atomically(&prepared, Some(&client)).await {
                return AgentResult::error(format!("Failed to apply safe_delete: {e}"));
            }
            let undo_id = self.store_undo(label.clone(), originals, Vec::new());
            return AgentResult::ok(
                format!(
                    "Applied {label} ({}:{start}-{}).",
                    sym.rel_path, decl.end_line
                ),
                json!({
                    "mode": "applied",
                    "undoId": undo_id,
                    "files": [sym.rel_path],
                    "diff": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
            )]);
        }

        let tx_id = self.store_pending(PendingTsTransaction {
            label: label.clone(),
            prepared_files: prepared,
            originals,
            created_files: Vec::new(),
            old_name: None,
        });
        AgentResult::ok(
            format!("Preview {label} (0 live references)."),
            json!({
                "mode": "preview",
                "transactionId": tx_id,
                "files": [sym.rel_path],
                "diff": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
        )])
    }

    async fn refactor_auto_import(&self, target: &str, mode: &str) -> AgentResult {
        let Some(full) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("File not found: '{target}'."));
        };
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok(orig) = tokio::fs::read_to_string(&full).await else {
            return AgentResult::error(format!("Failed to read '{}'.", full.display()));
        };
        let (next, added) = self.auto_import_in_ts_file(&client, &full, &orig).await;
        if next == orig {
            return AgentResult {
                status: "unchanged".to_string(),
                summary: format!("No unambiguous imports to add in '{}'.", self.relative_path(&full)),
                data: Some(json!({ "changed": false })),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }
        let rel = self.relative_path(&full);
        let diffs = self.build_compact_diffs(&[(full.clone(), orig.clone())], &[(full.clone(), next.clone())]);
        if mode != "apply" && mode != "commit" {
            // Revert temp writes performed during iterative codeAction passes for clean preview isolation!
            let _ = self
                .write_files_atomically(&[(full.clone(), orig.clone())], Some(&client))
                .await;
            let tx_id = self.store_pending(PendingTsTransaction {
                label: format!("auto_import '{rel}'"),
                prepared_files: vec![(full.clone(), next)],
                originals: vec![(full, orig)],
                created_files: Vec::new(),
                old_name: None,
            });
            return AgentResult::ok(
                format!("Preview auto_import '{rel}' ({} import(s)).", added.len()),
                json!({ "mode": "preview", "transactionId": tx_id, "addedImports": added, "diff": diffs }),
            );
        }
        let undo_id = self.store_undo(format!("auto_import '{rel}'"), vec![(full, orig)], Vec::new());
        AgentResult::ok(
            format!("Auto-imported {} symbol(s) in '{rel}'.", added.len()),
            json!({ "mode": "applied", "undoId": undo_id, "addedImports": added, "diff": diffs }),
        )
    }

    async fn cleanup_format(&self, target: &str, mode: &str) -> AgentResult {
        let Some(full) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("File not found: '{target}'."));
        };
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok((uri, _)) = client.sync_document(&full).await else {
            return AgentResult::error("Failed to sync file.");
        };
        let Ok(orig) = tokio::fs::read_to_string(&full).await else {
            return AgentResult::error("Failed to read file.");
        };
        let resp = match client
            .send_request(
                "textDocument/formatting",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "options": { "tabSize": 2, "insertSpaces": true },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("Format failed: {e}")),
        };
        let edits: Vec<_> = resp
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(rust_backend::protocol::parse_lsp_text_edit)
                    .collect()
            })
            .unwrap_or_default();
        if edits.is_empty() {
            return AgentResult {
                status: "unchanged".to_string(),
                summary: format!("'{}' is already formatted.", self.relative_path(&full)),
                data: Some(json!({ "changed": false })),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }
        let next = apply_lsp_edits(&orig, &edits);
        let rel = self.relative_path(&full);
        let diffs = self.build_compact_diffs(&[(full.clone(), orig.clone())], &[(full.clone(), next.clone())]);
        if mode == "apply" || mode == "commit" {
            if let Err(e) = self
                .write_files_atomically(&[(full.clone(), next)], Some(&client))
                .await
            {
                return AgentResult::error(format!("Failed to write formatted file: {e}"));
            }
            let undo_id = self.store_undo(format!("format '{rel}'"), vec![(full, orig)], Vec::new());
            return AgentResult::ok(
                format!("Formatted '{rel}'."),
                json!({ "mode": "applied", "undoId": undo_id, "diff": diffs }),
            );
        }
        let tx_id = self.store_pending(PendingTsTransaction {
            label: format!("format '{rel}'"),
            prepared_files: vec![(full.clone(), next)],
            originals: vec![(full, orig)],
            created_files: Vec::new(),
            old_name: None,
        });
        AgentResult::ok(
            format!("Preview format '{rel}'."),
            json!({ "mode": "preview", "transactionId": tx_id, "diff": diffs }),
        )
    }

    // -------------------------------------------------------------------------
    // Transactions, atomic writes, and compact Myers diffs
    // -------------------------------------------------------------------------
    async fn commit_transaction(&self, tx_id: &str) -> AgentResult {
        let tx = {
            let mut guard = self
                .inner
                .pending_txs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(tx_id)
        };
        let Some(tx) = tx else {
            return AgentResult::error(format!("Pending transaction not found: '{tx_id}'."));
        };
        let client = self.try_get_warm_lsp_briefly().await;
        if let Err(e) = self
            .write_files_atomically(&tx.prepared_files, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Commit failed: {e}"));
        }
        let rels: Vec<String> = tx
            .prepared_files
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();
        let undo_id = self.store_undo(tx.label.clone(), tx.originals, tx.created_files);
        let mut data = json!({ "mode": "applied", "undoId": undo_id, "files": rels });
        if let Some(old) = tx.old_name {
            data["oldName"] = json!(old);
        }
        AgentResult::ok(format!("Committed {} ({} file(s)).", tx.label, rels.len()), data)
    }

    async fn undo_transaction(&self, undo_id: &str) -> AgentResult {
        let tx = {
            let mut stack = self
                .inner
                .undo_stack
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if undo_id.is_empty() {
                stack.pop()
            } else {
                stack
                    .iter()
                    .rposition(|u| u.id == undo_id)
                    .map(|pos| stack.remove(pos))
            }
        };
        let Some(tx) = tx else {
            return AgentResult::error(format!("Undo transaction not found: '{undo_id}'."));
        };
        let client = self.try_get_warm_lsp_briefly().await;
        if !tx.originals.is_empty() {
            if let Err(e) = self
                .write_files_atomically(&tx.originals, client.as_ref())
                .await
            {
                return AgentResult::error(format!("Undo restore failed: {e}"));
            }
        }
        let mut deleted = Vec::new();
        for f in &tx.created_files {
            if tokio::fs::remove_file(f).await.is_ok() {
                deleted.push(self.relative_path(f));
            }
        }
        let restored: Vec<String> = tx
            .originals
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();
        AgentResult::ok(
            format!(
                "Reverted {} ({} restored, {} deleted).",
                tx.label,
                restored.len(),
                deleted.len()
            ),
            json!({ "reverted": tx.id, "files": restored, "deletedFiles": deleted }),
        )
    }

    fn store_pending(&self, tx: PendingTsTransaction) -> String {
        let id = format!(
            "ts-tx:{:04}",
            self.inner.tx_counter.fetch_add(1, Ordering::Relaxed)
        );
        if let Ok(mut guard) = self.inner.pending_txs.lock() {
            guard.insert(id.clone(), tx);
        }
        id
    }

    fn store_undo(
        &self,
        label: String,
        originals: Vec<(PathBuf, String)>,
        created_files: Vec<PathBuf>,
    ) -> String {
        let id = format!(
            "ts-undo:{:04}",
            self.inner.tx_counter.fetch_add(1, Ordering::Relaxed)
        );
        if let Ok(mut stack) = self.inner.undo_stack.lock() {
            if stack.len() >= 25 {
                stack.remove(0);
            }
            stack.push(UndoTsTransaction {
                id: id.clone(),
                label,
                originals,
                created_files,
            });
        }
        id
    }

    async fn write_files_atomically(
        &self,
        files: &[(PathBuf, String)],
        client: Option<&TsLspClient>,
    ) -> Result<(), String> {
        let pid = std::process::id();
        for (full_path, content) in files {
            let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
            let parent = full_path
                .parent()
                .ok_or_else(|| format!("Invalid path '{}'", full_path.display()))?;
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("create_dir_all failed: {e}"))?;
            let tmp = parent.join(format!(".semantic-ts-{pid}-{seq}"));
            tokio::fs::write(&tmp, content.as_bytes())
                .await
                .map_err(|e| format!("write temp failed: {e}"))?;
            if let Err(err) = tokio::fs::rename(&tmp, full_path).await {
                let fallback = tokio::fs::write(full_path, content.as_bytes()).await;
                let _ = tokio::fs::remove_file(&tmp).await;
                if let Err(w) = fallback {
                    return Err(format!("atomic rename failed ({err}); fallback write failed ({w})"));
                }
            }
            self.record_modified(full_path);
            if let Some(c) = client {
                if is_ts_or_js_file(full_path) {
                    let _ = c.sync_document(full_path).await;
                }
            }
        }
        Ok(())
    }

    fn build_compact_diffs(
        &self,
        originals: &[(PathBuf, String)],
        prepared: &[(PathBuf, String)],
    ) -> Vec<Value> {
        originals
            .iter()
            .zip(prepared.iter())
            .map(|((path, before), (_, after))| {
                let (changed_lines, changes) = compute_compact_line_diff(before, after);
                json!({
                    "file": self.relative_path(path),
                    "changedLines": changed_lines,
                    "changes": changes,
                })
            })
            .collect()
    }

    async fn resolve_edit_target(
        &self,
        raw: &str,
    ) -> Result<(PathBuf, Option<String>, Option<(usize, usize)>), String> {
        let trimmed = raw.trim();
        if let Some(idx) = trimmed.rfind(':') {
            let (file, tail) = trimmed.split_at(idx);
            if let Some((a, b)) = tail[1..].split_once('-') {
                if let (Ok(s), Ok(e)) = (a.parse::<usize>(), b.parse::<usize>()) {
                    if s > 0 && e >= s {
                        if let Some(full) = resolve_existing_file(&self.inner.workspace_root, file) {
                            return Ok((full, None, Some((s, e))));
                        }
                    }
                }
            }
        }
        if let Some(full) = resolve_existing_file(&self.inner.workspace_root, trimmed) {
            return Ok((full, None, None));
        }
        if let Some(sym) = self.resolve_symbol_target(trimmed).await {
            return Ok((sym.full_path, Some(sym.name), None));
        }
        Err(format!("Edit target not found: '{trimmed}'."))
    }
}

fn parse_ts_edit_specs(
    op: &str,
    default_target: &str,
    params: &Value,
) -> Result<Vec<TsEditSpec>, String> {
    let args = params.get("arguments").filter(|v| v.is_object());
    let edits_arr = params
        .get("edits")
        .or_else(|| args.and_then(|a| a.get("edits")))
        .and_then(Value::as_array);
    if let Some(arr) = edits_arr {
        if arr.is_empty() {
            let has_single_payload = get_arg_str(params, "oldText").is_some()
                || get_arg_str(params, "old_text").is_some()
                || get_arg_str(params, "code").is_some()
                || get_arg_str(params, "newText").is_some()
                || get_arg_str(params, "new_text").is_some()
                || get_arg_str(params, "content").is_some();
            if !has_single_payload {
                return Err("arguments.edits must not be empty.".to_string());
            }
        } else {
            let mut specs = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let tgt = item
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_target);
                if tgt.is_empty() {
                    return Err(format!("Edit [{}] requires target.", i + 1));
                }
                specs.push(parse_single_spec(op, tgt, item)?);
            }
            return Ok(specs);
        }
    }
    if default_target.is_empty() {
        return Err("refactor(edit) requires target or arguments.edits.".to_string());
    }
    let container = args.unwrap_or(params);
    Ok(vec![parse_single_spec(op, default_target, container)?])
}

fn parse_single_spec(op: &str, target: &str, obj: &Value) -> Result<TsEditSpec, String> {
    let create = obj
        .get("create")
        .and_then(Value::as_bool)
        .unwrap_or(op == "create_file");
    let overwrite = obj
        .get("overwrite")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let position = obj
        .get("position")
        .and_then(Value::as_str)
        .unwrap_or(if op == "add_member" {
            "add_member"
        } else {
            "replace"
        })
        .trim()
        .to_ascii_lowercase();
    let old_text = obj
        .get("oldText")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let new_text = obj
        .get("newText")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let code = obj
        .get("code")
        .or_else(|| obj.get("newText"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(TsEditSpec {
        target: target.to_string(),
        position,
        code,
        old_text,
        new_text,
        create,
        overwrite,
    })
}

fn apply_patch_indent_tolerant(full: &str, old_text: &str, new_text: &str) -> Result<String, String> {
    if old_text.is_empty() {
        return Err("oldText must not be empty.".to_string());
    }
    let matches: Vec<usize> = full.match_indices(old_text).map(|(i, _)| i).collect();
    if matches.len() == 1 {
        let idx = matches[0];
        let mut out = String::with_capacity(full.len() + new_text.len());
        out.push_str(&full[..idx]);
        out.push_str(new_text);
        out.push_str(&full[idx + old_text.len()..]);
        return Ok(out);
    }
    if matches.len() > 1 {
        return Err(format!(
            "oldText matched {} locations; provide more surrounding lines.",
            matches.len()
        ));
    }

    // Indent-tolerant fallback: match trimmed non-empty line sequence uniquely.
    let eol = if full.contains("\r\n") { "\r\n" } else { "\n" };
    let file_lines: Vec<&str> = full.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let pat_lines: Vec<&str> = old_text
        .split('\n')
        .map(|l| l.trim_end_matches('\r'))
        .collect();
    let pat_len = pat_lines.len();
    if pat_len == 0 || pat_len > file_lines.len() {
        return Err("oldText was not found in target file.".to_string());
    }
    let mut hit_starts = Vec::new();
    for start in 0..=file_lines.len() - pat_len {
        let ok = (0..pat_len).all(|k| file_lines[start + k].trim() == pat_lines[k].trim());
        if ok {
            hit_starts.push(start);
        }
    }
    if hit_starts.is_empty() {
        return Err("oldText was not found in target file.".to_string());
    }
    if hit_starts.len() > 1 {
        return Err(format!(
            "oldText matched {} locations (ignoring indent); provide more context.",
            hit_starts.len()
        ));
    }
    let start = hit_starts[0];
    let target_indent: String = file_lines[start]
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let old_base_indent = pat_lines
        .iter()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.chars().take_while(|c| *c == ' ' || *c == '\t').count())
        .unwrap_or(0);
    let rep_lines: Vec<String> = new_text
        .split('\n')
        .map(|l| {
            let clean = l.trim_end_matches('\r');
            if clean.trim().is_empty() {
                String::new()
            } else {
                let lead = clean.chars().take_while(|c| *c == ' ' || *c == '\t').count();
                let rel_strip = lead.min(old_base_indent);
                format!("{target_indent}{}", &clean[rel_strip..])
            }
        })
        .collect();

    let mut result_lines: Vec<String> = Vec::with_capacity(file_lines.len() + rep_lines.len());
    result_lines.extend(file_lines[..start].iter().map(|s| s.to_string()));
    result_lines.extend(rep_lines);
    result_lines.extend(file_lines[start + pat_len..].iter().map(|s| s.to_string()));
    Ok(result_lines.join(eol))
}

fn replace_line_range(full: &str, start_1: usize, end_1: usize, code: &str) -> String {
    let eol = if full.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = full.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let s = start_1.saturating_sub(1).min(lines.len());
    let e = end_1.min(lines.len());
    let mut out = Vec::new();
    out.extend(lines[..s].iter().map(|l| l.to_string()));
    out.extend(code.split('\n').map(|l| l.trim_end_matches('\r').to_string()));
    out.extend(lines[e..].iter().map(|l| l.to_string()));
    out.join(eol)
}

fn apply_ts_symbol_edit(
    full: &str,
    is_tsx: bool,
    sym_name: &str,
    position: &str,
    code: &str,
) -> Result<String, String> {
    let decls = parse_ts_declarations(full, is_tsx);
    let Some(decl) = decls.iter().find(|d| d.name == sym_name) else {
        return Err(format!("Symbol '{sym_name}' not found in file."));
    };
    let eol = if full.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = full.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let start_idx = decl.start_line.saturating_sub(1).min(lines.len());
    let end_idx = decl.end_line.min(lines.len());

    match position {
        "add_member" => {
            // Insert before closing `}` of class/interface block
            let mut close_idx = end_idx.saturating_sub(1);
            while close_idx > start_idx && !lines[close_idx].trim().starts_with('}') {
                close_idx -= 1;
            }
            let base_indent: String = lines[start_idx]
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect();
            let member_indent = format!("{base_indent}  ");
            let indented: Vec<String> = code
                .split('\n')
                .map(|l| {
                    let clean = l.trim_end_matches('\r');
                    if clean.trim().is_empty() {
                        String::new()
                    } else {
                        format!("{member_indent}{clean}")
                    }
                })
                .collect();
            let mut out = Vec::new();
            out.extend(lines[..close_idx].iter().map(|s| s.to_string()));
            out.push(String::new());
            out.extend(indented);
            out.extend(lines[close_idx..].iter().map(|s| s.to_string()));
            Ok(out.join(eol))
        }
        "insert_before" => {
            let mut out = Vec::new();
            out.extend(lines[..start_idx].iter().map(|s| s.to_string()));
            out.extend(code.split('\n').map(|l| l.trim_end_matches('\r').to_string()));
            out.extend(lines[start_idx..].iter().map(|s| s.to_string()));
            Ok(out.join(eol))
        }
        "insert_after" => {
            let mut out = Vec::new();
            out.extend(lines[..end_idx].iter().map(|s| s.to_string()));
            out.push(String::new());
            out.extend(code.split('\n').map(|l| l.trim_end_matches('\r').to_string()));
            out.extend(lines[end_idx..].iter().map(|s| s.to_string()));
            Ok(out.join(eol))
        }
        _ => Ok(replace_line_range(full, decl.start_line, decl.end_line, code)),
    }
}

fn expand_leading_ts_trivia(content: &str, start_line: usize) -> usize {
    let lines: Vec<&str> = content.lines().collect();
    let mut cur = start_line;
    let mut in_block_comment = false;
    while cur > 1 {
        let prev = lines.get(cur - 2).map(|l| l.trim()).unwrap_or("");
        if in_block_comment {
            cur -= 1;
            if prev.starts_with("/*") {
                in_block_comment = false;
            }
            continue;
        }
        if prev.ends_with("*/") {
            cur -= 1;
            if !prev.starts_with("/*") {
                in_block_comment = true;
            }
        } else if prev.starts_with("//") || prev.starts_with('@') {
            cur -= 1;
        } else {
            break;
        }
    }
    cur
}

fn remove_line_range_clean(content: &str, start_line: usize, end_line: usize) -> String {
    let segments: Vec<&str> = content.split_inclusive('\n').collect();
    if start_line == 0 || start_line > segments.len() {
        return content.to_string();
    }
    let s_idx = start_line - 1;
    let mut e_idx = end_line.min(segments.len());
    if e_idx < segments.len() && segments[e_idx].trim().is_empty() {
        let prev_blank = s_idx == 0 || segments[s_idx - 1].trim().is_empty();
        if prev_blank {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn ts_batch_edit_updates_component_ts_and_html_atomically_and_undoes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        tokio::fs::create_dir_all(root.join("src")).await.unwrap();
        tokio::fs::write(
            root.join("src/card.component.ts"),
            "export class CardComponent {\n  title = 'hi';\n}\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("src/card.component.html"),
            "<h1>{{ title }}</h1>\n",
        )
        .await
        .unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let res = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "apply",
                    "arguments": {
                        "verify": false,
                        "autoImport": false,
                        "edits": [
                            {
                                "target": "src/card.component.ts::CardComponent",
                                "position": "add_member",
                                "code": "subtitle = 'world';"
                            },
                            {
                                "target": "src/card.component.html",
                                "oldText": "<h1>{{ title }}</h1>",
                                "newText": "<h1>{{ title }}</h1>\n<p>{{ subtitle }}</p>"
                            },
                            {
                                "target": "src/helper.ts",
                                "create": true,
                                "code": "export const VERSION = 1;"
                            }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(res.status, "ok", "batch edit failed: {}", res.summary);
        let ts_after = std::fs::read_to_string(root.join("src/card.component.ts")).unwrap();
        let html_after = std::fs::read_to_string(root.join("src/card.component.html")).unwrap();
        assert!(ts_after.contains("subtitle = 'world';"));
        assert!(html_after.contains("<p>{{ subtitle }}</p>"));
        assert!(root.join("src/helper.ts").exists());

        let undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": "" }))
            .await;
        assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
        assert!(!root.join("src/helper.ts").exists());
        assert!(!std::fs::read_to_string(root.join("src/card.component.ts"))
            .unwrap()
            .contains("subtitle"));
    }
}
