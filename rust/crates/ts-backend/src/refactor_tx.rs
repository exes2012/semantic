//! Transaction staging, stale-preview preimage verification, atomic two-phase writes,
//! and rollback/undo support for `TsWorkspaceBackend`.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Mutex as StdMutex, MutexGuard};

use rust_backend::refactor::atomic_fs::{
    apply_atomic_batch_with, snapshot_disk_originals, stale_preview_result, verify_preimages,
    BatchFsOps, DefaultBatchFsOps,
};
use rust_backend::AgentResult;
use serde_json::json;

use crate::backend::{PendingTsTransaction, TsWorkspaceBackend, UndoTsTransaction};
use crate::lsp::TsLspClient;
use crate::syntax::is_ts_or_js_file;

fn lock_or_recover<'a, T>(mutex: &'a StdMutex<T>, name: &str) -> MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|err| {
        eprintln!("[ts-backend] mutex '{name}' was poisoned; recovering inner state");
        err.into_inner()
    })
}

impl TsWorkspaceBackend {
    pub(super) async fn commit_transaction(&self, tx_id: &str) -> AgentResult {
        let mut ops = DefaultBatchFsOps;
        self.commit_transaction_with(tx_id, &mut ops).await
    }

    pub(super) async fn commit_transaction_with(
        &self,
        tx_id: &str,
        ops: &mut dyn BatchFsOps,
    ) -> AgentResult {
        let key = tx_id.trim();
        let tx = {
            let mut guard = lock_or_recover(&self.inner.pending_txs, "pending_txs");
            guard.remove(key)
        };
        let Some(tx) = tx else {
            return AgentResult::error(format!("Pending transaction not found: '{key}'."));
        };

        if let Err(stale) = verify_preimages(&tx.originals, &tx.created_files, &[]).await {
            let changed_rel: Vec<String> = stale
                .changed_files
                .iter()
                .map(|p| self.relative_path(p))
                .collect();
            return stale_preview_result(key, &changed_rel);
        }

        let client = self.try_get_warm_lsp_briefly().await;
        if !tx.prepared_files.is_empty() {
            if let Err(e) = self
                .write_files_atomically_with(
                    &tx.prepared_files,
                    &tx.originals,
                    &[],
                    client.as_ref(),
                    ops,
                )
                .await
            {
                return AgentResult::error(format!("Commit failed: {e}"));
            }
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

    pub(super) async fn undo_transaction(&self, undo_id: &str) -> AgentResult {
        let tx = {
            let mut stack = lock_or_recover(&self.inner.undo_stack, "undo_stack");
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

        let mut existing_created = Vec::new();
        for f in &tx.created_files {
            match tokio::fs::try_exists(f).await {
                Ok(true) => existing_created.push(f.clone()),
                Ok(false) => {}
                Err(err) => {
                    eprintln!(
                        "[ts-backend] undo failed checking created file '{}': {err}",
                        f.display()
                    );
                    return AgentResult::error(format!(
                        "Undo inspect failed for '{}': {err}",
                        self.relative_path(f)
                    ));
                }
            }
        }

        let mut snapshot_targets: Vec<PathBuf> =
            tx.originals.iter().map(|(p, _)| p.clone()).collect();
        snapshot_targets.extend(existing_created.iter().cloned());
        let pre_undo_originals = match snapshot_disk_originals(&snapshot_targets).await {
            Ok(s) => s,
            Err(err) => {
                return AgentResult::error(format!("Undo snapshot failed: {err}"));
            }
        };

        let client = self.try_get_warm_lsp_briefly().await;
        if !tx.originals.is_empty() || !existing_created.is_empty() {
            let mut ops = DefaultBatchFsOps;
            if let Err(e) = self
                .write_files_atomically_with(
                    &tx.originals,
                    &pre_undo_originals,
                    &existing_created,
                    client.as_ref(),
                    &mut ops,
                )
                .await
            {
                return AgentResult::error(format!("Undo restore failed: {e}"));
            }
        }

        let deleted: Vec<String> = existing_created
            .iter()
            .map(|f| self.relative_path(f))
            .collect();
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

    pub(super) fn store_pending(&self, tx: PendingTsTransaction) -> String {
        let id = format!(
            "ts-tx:{:04}",
            self.inner.tx_counter.fetch_add(1, Ordering::Relaxed)
        );
        let mut guard = lock_or_recover(&self.inner.pending_txs, "pending_txs");
        guard.insert(id.clone(), tx);
        id
    }

    pub(super) fn store_undo(
        &self,
        label: String,
        originals: Vec<(PathBuf, String)>,
        created_files: Vec<PathBuf>,
    ) -> String {
        let id = format!(
            "ts-undo:{:04}",
            self.inner.tx_counter.fetch_add(1, Ordering::Relaxed)
        );
        let mut stack = lock_or_recover(&self.inner.undo_stack, "undo_stack");
        if stack.len() >= 25 {
            stack.remove(0);
        }
        stack.push(UndoTsTransaction {
            id: id.clone(),
            label,
            originals,
            created_files,
        });
        id
    }

    pub(super) async fn write_files_atomically(
        &self,
        files: &[(PathBuf, String)],
        originals: &[(PathBuf, String)],
        client: Option<&TsLspClient>,
    ) -> Result<(), String> {
        let mut ops = DefaultBatchFsOps;
        self.write_files_atomically_with(files, originals, &[], client, &mut ops)
            .await
    }

    async fn write_files_atomically_with(
        &self,
        files: &[(PathBuf, String)],
        originals: &[(PathBuf, String)],
        files_to_delete: &[PathBuf],
        client: Option<&TsLspClient>,
        ops: &mut dyn BatchFsOps,
    ) -> Result<(), String> {
        let res = apply_atomic_batch_with(
            files,
            originals,
            files_to_delete,
            &self.inner.tx_counter,
            &|p| self.relative_path(p),
            ops,
        )
        .await;

        for path in files.iter().map(|(p, _)| p).chain(files_to_delete.iter()) {
            self.record_modified(path);
            if let Some(c) = client {
                if is_ts_or_js_file(path) {
                    if let Err(err) = c.sync_document(path).await {
                        eprintln!(
                            "[ts-backend] failed to sync '{}' to LSP: {err}",
                            path.display()
                        );
                    }
                }
            }
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::path::Path;
    use std::pin::Pin;

    use rust_backend::refactor::atomic_fs::{default_delete_target_file, default_replace_target_file};
    use rust_backend::uri::path_key;
    use serde_json::json;
    use tempfile::tempdir;

    use super::*;

    struct FailOnTargetTsOps {
        fail_replace_key: Option<String>,
    }

    impl BatchFsOps for FailOnTargetTsOps {
        fn replace_file<'a>(
            &'a mut self,
            tmp_path: &'a Path,
            full_path: &'a Path,
            content: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            let should_fail = self
                .fail_replace_key
                .as_deref()
                .is_some_and(|k| path_key(full_path) == k);
            Box::pin(async move {
                if should_fail {
                    return Err("simulated rename+fallback failure".to_string());
                }
                default_replace_target_file(tmp_path, full_path, content).await
            })
        }

        fn delete_file<'a>(
            &'a mut self,
            path: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
            Box::pin(default_delete_target_file(path))
        }
    }

    fn has_any_semantic_tmp(root: &Path) -> bool {
        fn walk(dir: &Path) -> bool {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return false;
            };
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    if walk(&p) {
                        return true;
                    }
                } else if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(".semantic-tmp-"))
                {
                    return true;
                }
            }
            false
        }
        walk(root)
    }

    #[tokio::test]
    async fn ts_stale_preview_rejects_modified_and_appeared_files_and_drops_tx() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.ts"), "export const A = 1;\n").unwrap();
        std::fs::write(root.join("src/b.ts"), "export const B = 2;\n").unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let preview = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "preview",
                    "arguments": {
                        "edits": [
                            { "target": "src/a.ts", "oldText": "A = 1", "newText": "A = 10" },
                            { "target": "src/b.ts", "oldText": "B = 2", "newText": "B = 20" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
        let tx_id = preview.data.as_ref().unwrap()["transactionId"]
            .as_str()
            .unwrap()
            .to_string();

        // External edit changes src/b.ts before commit.
        std::fs::write(root.join("src/b.ts"), "export const B = 999;\n").unwrap();

        let commit = backend
            .handle_tool("refactor", json!({ "operation": "commit", "target": tx_id }))
            .await;
        assert_eq!(commit.status, "error");
        assert!(commit.summary.contains("stale_preview") && commit.summary.contains("src/b.ts"));
        let data = commit.data.as_ref().unwrap();
        assert_eq!(data["reason"], "stale_preview");
        assert_eq!(data["dropped"], true);
        assert_eq!(data["changedFiles"], json!(["src/b.ts"]));

        // Neither file changed by commit; tx was dropped.
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.ts")).unwrap(),
            "export const A = 1;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/b.ts")).unwrap(),
            "export const B = 999;\n"
        );
        let retry = backend
            .handle_tool("refactor", json!({ "operation": "commit", "target": tx_id }))
            .await;
        assert_eq!(retry.status, "error");
        assert!(retry.summary.contains("not found"));

        // Created file appearing between preview and commit must also yield stale_preview.
        let preview2 = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "preview",
                    "arguments": {
                        "edits": [
                            { "target": "src/a.ts", "oldText": "A = 1", "newText": "A = 11" },
                            { "target": "src/new_file.ts", "create": true, "code": "export const N = 1;" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(preview2.status, "ok");
        let tx_id2 = preview2.data.as_ref().unwrap()["transactionId"]
            .as_str()
            .unwrap()
            .to_string();
        std::fs::write(root.join("src/new_file.ts"), "// appeared externally\n").unwrap();

        let commit2 = backend
            .handle_tool("refactor", json!({ "operation": "commit", "target": tx_id2 }))
            .await;
        assert_eq!(commit2.status, "error");
        assert_eq!(commit2.data.as_ref().unwrap()["reason"], "stale_preview");
        assert_eq!(
            commit2.data.as_ref().unwrap()["changedFiles"],
            json!(["src/new_file.ts"])
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.ts")).unwrap(),
            "export const A = 1;\n"
        );
    }

    #[tokio::test]
    async fn ts_mid_write_failure_rolls_back_all_three_files_and_cleans_temps() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/f1.ts"), "export const F1 = 1;\n").unwrap();
        std::fs::write(root.join("src/f2.ts"), "export const F2 = 2;\n").unwrap();
        std::fs::write(root.join("src/f3.ts"), "export const F3 = 3;\n").unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let preview = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "preview",
                    "arguments": {
                        "edits": [
                            { "target": "src/f1.ts", "oldText": "F1 = 1", "newText": "F1 = 10" },
                            { "target": "src/created.ts", "create": true, "code": "export const C = 1;" },
                            { "target": "src/f2.ts", "oldText": "F2 = 2", "newText": "F2 = 20" },
                            { "target": "src/f3.ts", "oldText": "F3 = 3", "newText": "F3 = 30" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(preview.status, "ok");
        let tx_id = preview.data.as_ref().unwrap()["transactionId"]
            .as_str()
            .unwrap()
            .to_string();

        let mut ops = FailOnTargetTsOps {
            fail_replace_key: Some(path_key(&root.join("src/f2.ts"))),
        };
        let commit = backend.commit_transaction_with(&tx_id, &mut ops).await;
        assert_eq!(commit.status, "error");
        assert!(
            commit.summary.contains("src/f2.ts") && commit.summary.contains("rolled back"),
            "unexpected commit failure message: {}",
            commit.summary
        );

        assert_eq!(
            std::fs::read_to_string(root.join("src/f1.ts")).unwrap(),
            "export const F1 = 1;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/f2.ts")).unwrap(),
            "export const F2 = 2;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/f3.ts")).unwrap(),
            "export const F3 = 3;\n"
        );
        assert!(!root.join("src/created.ts").exists());
        assert!(!has_any_semantic_tmp(root));

        // Real directory target test via write_files_atomically directly.
        std::fs::create_dir_all(root.join("src/dir_target")).unwrap();
        let err = backend
            .write_files_atomically(
                &[
                    (root.join("src/f1.ts"), "export const F1 = 99;\n".to_string()),
                    (root.join("src/created_real.ts"), "export const X = 1;\n".to_string()),
                    (root.join("src/dir_target"), "nope\n".to_string()),
                    (root.join("src/f3.ts"), "export const F3 = 99;\n".to_string()),
                ],
                &[
                    (root.join("src/f1.ts"), "export const F1 = 1;\n".to_string()),
                    (root.join("src/f3.ts"), "export const F3 = 3;\n".to_string()),
                ],
                None,
            )
            .await
            .expect_err("directory target must fail");
        assert!(err.contains("src/dir_target") && err.contains("rolled back"));
        assert_eq!(
            std::fs::read_to_string(root.join("src/f1.ts")).unwrap(),
            "export const F1 = 1;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/f3.ts")).unwrap(),
            "export const F3 = 3;\n"
        );
        assert!(!root.join("src/created_real.ts").exists());
        assert!(!has_any_semantic_tmp(root));
    }

    #[tokio::test]
    async fn ts_happy_path_preview_commit_and_undo_work() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.ts"), "export const A = 1;\n").unwrap();
        std::fs::write(root.join("src/b.ts"), "export const B = 2;\n").unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let preview = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "preview",
                    "arguments": {
                        "edits": [
                            { "target": "src/a.ts", "oldText": "A = 1", "newText": "A = 10" },
                            { "target": "src/b.ts", "oldText": "B = 2", "newText": "B = 20" },
                            { "target": "src/c.ts", "create": true, "code": "export const C = 30;" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(preview.status, "ok");
        assert!(!root.join("src/c.ts").exists());
        let tx_id = preview.data.as_ref().unwrap()["transactionId"]
            .as_str()
            .unwrap()
            .to_string();

        let commit = backend
            .handle_tool("refactor", json!({ "operation": "commit", "target": tx_id }))
            .await;
        assert_eq!(commit.status, "ok", "commit failed: {}", commit.summary);
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.ts")).unwrap(),
            "export const A = 10;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/b.ts")).unwrap(),
            "export const B = 20;\n"
        );
        assert!(root.join("src/c.ts").is_file());

        let undo_id = commit.data.as_ref().unwrap()["undoId"]
            .as_str()
            .unwrap()
            .to_string();
        let undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
            .await;
        assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.ts")).unwrap(),
            "export const A = 1;\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("src/b.ts")).unwrap(),
            "export const B = 2;\n"
        );
        assert!(!root.join("src/c.ts").exists());
        assert!(!has_any_semantic_tmp(root));
    }

    #[tokio::test]
    async fn ts_overwrite_existing_file_preview_commit_and_undo_restores_original() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/existing.ts"), "export const V = 1;\n").unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let preview = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "create_file",
                    "target": "src/existing.ts",
                    "mode": "preview",
                    "arguments": { "overwrite": true, "code": "export const V = 2;" }
                }),
            )
            .await;
        assert_eq!(preview.status, "ok", "preview failed: {}", preview.summary);
        let tx_id = preview.data.as_ref().unwrap()["transactionId"]
            .as_str()
            .unwrap()
            .to_string();

        let commit = backend
            .handle_tool("refactor", json!({ "operation": "commit", "target": tx_id }))
            .await;
        assert_eq!(commit.status, "ok", "commit failed: {}", commit.summary);
        assert_eq!(
            std::fs::read_to_string(root.join("src/existing.ts")).unwrap(),
            "export const V = 2;\n"
        );

        let undo_id = commit.data.as_ref().unwrap()["undoId"]
            .as_str()
            .unwrap()
            .to_string();
        let undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": undo_id }))
            .await;
        assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
        assert_eq!(
            std::fs::read_to_string(root.join("src/existing.ts")).unwrap(),
            "export const V = 1;\n"
        );
    }
}
