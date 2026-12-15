use std::path::PathBuf;
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use crate::backend::{PendingTransaction, RustWorkspaceBackend, UndoTransaction};
use crate::diff::compute_compact_line_diff;
use crate::lsp::RustLspClient;
use crate::protocol::{apply_lsp_edits, extract_workspace_edits};
use crate::uri::is_inside_workspace;
use crate::AgentResult;

type FileWriteBatch = Vec<(PathBuf, String)>;

impl RustWorkspaceBackend {
    // -------------------------------------------------------------------------
    // WorkspaceEdit preparation, atomic apply, preview transactions, undo
    // -------------------------------------------------------------------------
    pub(super) async fn finalize_workspace_edit(
        &self,
        client: &RustLspClient,
        label: &str,
        workspace_edit: &Value,
        mode: &str,
    ) -> AgentResult {
        self.finalize_workspace_edit_with_names(client, label, workspace_edit, mode, None, None)
            .await
    }

    pub(super) async fn finalize_workspace_edit_with_names(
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

    pub(super) async fn finalize_prepared_writes(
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
    pub(super) async fn finalize_prepared_writes_with_names(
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

    pub(super) async fn commit_transaction(&self, tx_id: &str) -> AgentResult {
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

    pub(super) async fn undo_transaction(&self, undo_id: Option<&str>) -> AgentResult {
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

    pub(super) async fn count_post_edit_errors(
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
        let orig_map: std::collections::HashMap<String, &str> = originals
            .iter()
            .map(|(p, content)| (crate::uri::path_key(p), content.as_str()))
            .collect();
        let mut diffs = Vec::new();
        for (path, after) in prepared {
            let key = crate::uri::path_key(path);
            let before = orig_map.get(&key).copied().unwrap_or("");
            let is_new = !orig_map.contains_key(&key);
            let (changed_lines, changes) = compute_compact_line_diff(before, after);
            let mut obj = json!({
                "file": self.relative_path(path),
                "changedLines": changed_lines,
                "changes": changes,
            });
            if is_new {
                obj["newFile"] = json!(true);
            }
            diffs.push(obj);
        }
        diffs
    }
}
