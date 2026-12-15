//! Preview transaction and atomic apply/undo commit helpers for `move_items`.

use std::path::PathBuf;

use serde_json::{json, Value};

use crate::backend::{PendingTransaction, RustWorkspaceBackend};
use crate::extract_module::TopItem;
use crate::AgentResult;

use super::plan::PrivateDependency;

pub(super) struct MoveOutcome {
    pub mode: String,
    pub src_rel: String,
    pub dst_rel: String,
    pub dst_exists: bool,
    pub moved_names: Vec<String>,
    pub moved_count: usize,
    pub prepared: Vec<(PathBuf, String)>,
    pub originals: Vec<(PathBuf, String)>,
    pub created_files: Vec<PathBuf>,
    pub updated_ref_files: Vec<String>,
    pub warnings: Vec<String>,
    pub private_deps: Vec<PrivateDependency>,
    pub promoted_visibility: Vec<(String, String)>,
}

impl MoveOutcome {
    pub(super) fn format_moved_names(selected: &[&TopItem]) -> Vec<String> {
        selected
            .iter()
            .map(|it| {
                if it.kind == "impl" {
                    it.name.clone()
                } else {
                    format!("{} {}", it.kind, it.name)
                }
            })
            .collect()
    }
}

impl RustWorkspaceBackend {
    pub(super) async fn finalize_move_outcome(&self, out: MoveOutcome) -> AgentResult {
        let rel_files: Vec<String> = out
            .prepared
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();
        let diffs = self.build_compact_diffs(&out.originals, &out.prepared);
        let label = format!(
            "move_items {} item(s) '{}' -> '{}'{}",
            out.moved_count,
            out.src_rel,
            out.dst_rel,
            if out.updated_ref_files.is_empty() {
                String::new()
            } else {
                format!(" (+{} caller file(s) updated)", out.updated_ref_files.len())
            }
        );
        let priv_json: Vec<Value> = out.private_deps.iter().map(|d| d.to_json()).collect();
        let promo_json: Vec<Value> = out
            .promoted_visibility
            .iter()
            .map(|(item, vis)| json!({ "item": item, "visibility": vis }))
            .collect();
        let warn_note = if out.warnings.is_empty() {
            String::new()
        } else {
            format!(" Warning: {}", out.warnings.join(" "))
        };

        if !matches!(out.mode.as_str(), "apply" | "commit") {
            let tx_id = self.store_module_pending(PendingTransaction {
                label: label.clone(),
                old_name: None,
                new_name: None,
                prepared: out.prepared,
                originals: out.originals,
                created_files: out.created_files,
                files_to_delete: Vec::new(),
            });
            let mut data = json!({
                "mode": "preview",
                "transaction": tx_id,
                "from": out.src_rel,
                "to": out.dst_rel,
                "destinationExisted": out.dst_exists,
                "movedItems": out.moved_names,
                "movedCount": out.moved_count,
                "updatedReferenceFiles": out.updated_ref_files,
                "files": rel_files,
                "diffs": diffs,
                "warnings": out.warnings,
            });
            if !priv_json.is_empty() {
                data["privateDependencies"] = json!(priv_json);
            }
            if !promo_json.is_empty() {
                data["promotedVisibility"] = json!(promo_json);
            }
            return AgentResult::ok(
                format!("Preview {label} (no files written).{warn_note}"),
                data,
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        let client = self.current_lsp();
        if let Err(err) = self
            .write_files_atomically(&out.prepared, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Failed to write files for move_items: {err}"));
        }
        for (p, _) in &out.prepared {
            self.record_modified(p);
        }

        let undo_id = self.store_undo_with_created(label.clone(), out.originals, out.created_files);
        let mut data = json!({
            "mode": "applied",
            "undoId": undo_id,
            "from": out.src_rel,
            "to": out.dst_rel,
            "destinationExisted": out.dst_exists,
            "movedItems": out.moved_names,
            "movedCount": out.moved_count,
            "updatedReferenceFiles": out.updated_ref_files,
            "files": rel_files,
            "diffs": diffs,
            "warnings": out.warnings,
        });
        if !priv_json.is_empty() {
            data["privateDependencies"] = json!(priv_json);
        }
        if !promo_json.is_empty() {
            data["promotedVisibility"] = json!(promo_json);
        }
        AgentResult::ok(format!("Applied {label}.{warn_note}"), data).with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }
}
