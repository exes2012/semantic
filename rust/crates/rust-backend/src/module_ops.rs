//! Reliable Rust structural file & module refactorings:
//! - `split_to_dir_mod` (`src/foo.rs` -> `src/foo/mod.rs`)
//! - `delete_file` (checks live module refs, cleans up parent `mod` decl, deletes file with full `undo`)
//! - `move_file` (uses `rust-analyzer` `workspace/willRenameFiles` + parent `mod` cleanup/registration + optional `rewriteUseFrom`/`rewriteUseTo` + `undo`)
//! - `rewrite_use_path` (comment/string-safe, boundary-checked path prefix replacement across workspace `.rs` files + `undo`)

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};

use crate::backend::{get_arg_str, PendingTransaction, RustWorkspaceBackend};
use crate::protocol::{apply_lsp_edits, extract_workspace_edits};
use crate::semantic_edit::insert_rust_mod_declaration;
use crate::uri::{
    enumerate_workspace_files, is_inside_workspace, normalize_path, path_key, path_to_uri,
    resolve_existing_file,
};
use crate::AgentResult;

impl RustWorkspaceBackend {
    /// Converts `src/foo.rs` -> `src/foo/mod.rs` atomically (semantically identical in Rust's module system).
    pub(crate) async fn refactor_split_to_dir_mod(&self, target: &str, mode: &str) -> AgentResult {
        let Some(src_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("File not found for split_to_dir_mod: '{target}'."));
        };
        if !src_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return AgentResult::error("split_to_dir_mod only applies to .rs files.");
        }
        let stem = src_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem.is_empty() || matches!(stem, "mod" | "lib" | "main" | "build") {
            return AgentResult::error(format!(
                "Cannot split '{}' into a directory module (already a root/mod file).",
                self.relative_path(&src_path)
            ));
        }
        let Some(parent_dir) = src_path.parent() else {
            return AgentResult::error("Invalid source file path.");
        };
        let dst_dir = parent_dir.join(stem);
        let dst_path = dst_dir.join("mod.rs");
        if dst_path.exists() {
            return AgentResult::error(format!(
                "Destination '{}' already exists.",
                self.relative_path(&dst_path)
            ));
        }
        let Ok(content) = tokio::fs::read_to_string(&src_path).await else {
            return AgentResult::error(format!("Failed to read '{}'.", self.relative_path(&src_path)));
        };

        // Warn if relative macros/attributes may need depth adjustment after moving down one folder.
        let mut warnings = Vec::new();
        for needle in ["include_str!(", "include_bytes!(", "#[path ="] {
            if content.contains(needle) {
                warnings.push(format!(
                    "File contains `{needle}` — verify relative paths after moving into `{stem}/mod.rs`."
                ));
            }
        }

        let src_rel = self.relative_path(&src_path);
        let dst_rel = self.relative_path(&dst_path);
        let label = format!("split_to_dir_mod '{src_rel}' -> '{dst_rel}'");
        let prepared = vec![(dst_path.clone(), content.clone())];
        let originals = vec![(src_path.clone(), content)];
        let created_files = vec![dst_path.clone()];
        let files_to_delete = vec![src_path.clone()];

        if mode != "apply" && mode != "commit" {
            let tx_id = self.store_module_pending(PendingTransaction {
                label: label.clone(),
                old_name: None,
                new_name: None,
                prepared,
                originals,
                created_files,
                files_to_delete,
            });
            return AgentResult::ok(
                format!("Preview {label} (no files written)."),
                json!({
                    "mode": "preview",
                    "transaction": tx_id,
                    "from": src_rel,
                    "to": dst_rel,
                    "warnings": warnings,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        let client = self.current_lsp();
        if let Err(err) = self
            .write_files_atomically(&prepared, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Failed to create '{dst_rel}': {err}"));
        }
        if let Err(err) = tokio::fs::remove_file(&src_path).await {
            let _ = tokio::fs::remove_file(&dst_path).await;
            return AgentResult::error(format!("Failed to remove '{src_rel}': {err}"));
        }
        self.record_modified(&src_path);
        self.record_modified(&dst_path);

        let undo_id = self.store_undo_with_created(label.clone(), originals, created_files);
        let warn_note = if warnings.is_empty() {
            String::new()
        } else {
            format!(" Warning: {}", warnings.join(" "))
        };
        AgentResult::ok(
            format!("Applied {label}.{warn_note}"),
            json!({
                "mode": "applied",
                "undoId": undo_id,
                "from": src_rel,
                "to": dst_rel,
                "files": [src_rel, dst_rel],
                "warnings": warnings,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }

    /// Safely deletes a Rust `.rs` module file, removing its `mod <stem>;` declaration in parent `mod.rs`/`lib.rs`/`main.rs`.
    pub(crate) async fn refactor_delete_file(
        &self,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        let Some(src_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("File not found for delete_file: '{target}'."));
        };
        if !src_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return AgentResult::error("delete_file only supports .rs files.");
        }
        let stem = src_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if matches!(stem, "lib" | "main" | "build") {
            return AgentResult::error(format!(
                "Refusing to delete crate root file '{}'.",
                self.relative_path(&src_path)
            ));
        }
        let mod_name = if stem == "mod" {
            src_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("")
        } else {
            stem
        };
        let force = params
            .get("force")
            .or_else(|| params.get("arguments").and_then(|a| a.get("force")))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let parent_mod = find_parent_mod_file(&src_path);
        let src_key = path_key(&src_path);
        let parent_key = parent_mod.as_ref().map(|p| path_key(p));

        // Guard against deleting a module that is still imported/referenced elsewhere (unless force=true).
        if !force && !mod_name.is_empty() {
            let live_refs = self.scan_module_references(mod_name, &src_key, parent_key.as_deref());
            if !live_refs.is_empty() {
                let sample = live_refs.iter().take(6).cloned().collect::<Vec<_>>().join("; ");
                return AgentResult::error(format!(
                    "delete_file rejected: module '{mod_name}' still has {} reference(s) ({sample}). Pass arguments.force=true to override.",
                    live_refs.len()
                ));
            }
        }

        let Ok(src_orig) = tokio::fs::read_to_string(&src_path).await else {
            return AgentResult::error(format!("Failed to read '{}'.", self.relative_path(&src_path)));
        };

        let mut prepared = Vec::new();
        let mut originals = vec![(src_path.clone(), src_orig)];
        let mut diff_before = Vec::new();
        let mut diff_after = Vec::new();
        if let Some(ref pmod) = parent_mod {
            if let Ok(p_orig) = tokio::fs::read_to_string(pmod).await {
                let (p_next, _) = remove_rust_mod_declaration(&p_orig, mod_name);
                if p_next != p_orig {
                    originals.push((pmod.clone(), p_orig.clone()));
                    prepared.push((pmod.clone(), p_next.clone()));
                    diff_before.push((pmod.clone(), p_orig));
                    diff_after.push((pmod.clone(), p_next));
                }
            }
        }

        let src_rel = self.relative_path(&src_path);
        let label = format!("delete_file '{src_rel}'");
        let diffs = self.build_compact_diffs(&diff_before, &diff_after);
        let files_to_delete = vec![src_path.clone()];

        if mode != "apply" && mode != "commit" {
            let tx_id = self.store_module_pending(PendingTransaction {
                label: label.clone(),
                old_name: None,
                new_name: None,
                prepared,
                originals,
                created_files: Vec::new(),
                files_to_delete,
            });
            return AgentResult::ok(
                format!("Preview {label} (no files deleted)."),
                json!({
                    "mode": "preview",
                    "transaction": tx_id,
                    "deletedFile": src_rel,
                    "diffs": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        let client = self.current_lsp();
        if !prepared.is_empty() {
            if let Err(err) = self
                .write_files_atomically(&prepared, client.as_ref())
                .await
            {
                return AgentResult::error(format!("Failed to update parent mod file: {err}"));
            }
        }
        if let Err(err) = tokio::fs::remove_file(&src_path).await {
            return AgentResult::error(format!("Failed to delete '{src_rel}': {err}"));
        }
        self.record_modified(&src_path);

        let undo_id = self.store_undo_with_created(label.clone(), originals, Vec::new());
        AgentResult::ok(
            format!("Applied {label}."),
            json!({
                "mode": "applied",
                "undoId": undo_id,
                "deletedFile": src_rel,
                "diffs": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }

    /// Moves a Rust `.rs` file within the workspace using `rust-analyzer`'s native `workspace/willRenameFiles`,
    /// parent `mod` cleanup/registration, optional `rewriteUseFrom`/`rewriteUseTo`, and full `undo`.
    pub(crate) async fn refactor_move_file(
        &self,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        let Some(src_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("Source file not found for move_file: '{target}'."));
        };
        let Some(raw_to) = get_arg_str(params, "to")
            .or_else(|| get_arg_str(params, "destination"))
            .or_else(|| get_arg_str(params, "newPath"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentResult::error("move_file requires arguments.to destination path.");
        };

        let dst_raw = Path::new(&raw_to.replace('\\', "/")).to_path_buf();
        let dst_path = normalize_path(&if dst_raw.is_absolute() {
            dst_raw
        } else {
            self.inner.workspace_root.join(&dst_raw)
        });
        if !is_inside_workspace(&self.inner.workspace_root, &dst_path) {
            return AgentResult::error("move_file destination escapes workspace root.");
        }
        if dst_path.exists() {
            return AgentResult::error(format!(
                "move_file destination '{}' already exists.",
                self.relative_path(&dst_path)
            ));
        }

        let Ok(src_content) = tokio::fs::read_to_string(&src_path).await else {
            return AgentResult::error(format!("Failed to read '{}'.", self.relative_path(&src_path)));
        };

        let mut file_map: HashMap<String, (PathBuf, String, String)> = HashMap::new();

        // 1. Ask warm rust-analyzer for compiler-exact `workspace/willRenameFiles` edits (bounded 4s timeout).
        let client = self.current_lsp();
        if let Some(ref c) = client {
            if c.is_warm() {
                let old_uri = path_to_uri(&normalize_path(&src_path));
                let new_uri = path_to_uri(&dst_path);
                if let Ok(Ok(edit_val)) = tokio::time::timeout(
                    Duration::from_secs(4),
                    c.send_request(
                        "workspace/willRenameFiles",
                        Some(json!({ "files": [{ "oldUri": old_uri, "newUri": new_uri }] })),
                    ),
                )
                .await
                {
                    let by_file = extract_workspace_edits(&edit_val);
                    for (p, edits) in by_file {
                        if !is_inside_workspace(&self.inner.workspace_root, &p)
                            || !p.is_file()
                            || edits.is_empty()
                        {
                            continue;
                        }
                        if let Ok(orig) = tokio::fs::read_to_string(&p).await {
                            let next = apply_lsp_edits(&orig, &edits);
                            if next != orig {
                                file_map.insert(path_key(&p), (p, orig, next));
                            }
                        }
                    }
                }
            }
        }

        // 2. Ensure old parent `mod <old_stem>;` is removed and new parent `mod <new_stem>;` is registered.
        let old_stem = src_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let new_stem = dst_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let mut preserved_pub = true;

        if !old_stem.is_empty() && !matches!(old_stem, "mod" | "lib" | "main") {
            if let Some(old_parent) = find_parent_mod_file(&src_path) {
                let k = path_key(&old_parent);
                let (orig, cur) = if let Some((_, o, c)) = file_map.get(&k) {
                    (o.clone(), c.clone())
                } else {
                    let o = tokio::fs::read_to_string(&old_parent)
                        .await
                        .unwrap_or_default();
                    (o.clone(), o)
                };
                let (updated, was_pub) = remove_rust_mod_declaration(&cur, old_stem);
                if let Some(p) = was_pub {
                    preserved_pub = p;
                }
                if updated != orig {
                    file_map.insert(k, (old_parent, orig, updated));
                }
            }
        }
        if !new_stem.is_empty() && !matches!(new_stem, "mod" | "lib" | "main") {
            if let Some(new_parent) = find_parent_mod_file(&dst_path) {
                let k = path_key(&new_parent);
                let (orig, cur) = if let Some((_, o, c)) = file_map.get(&k) {
                    (o.clone(), c.clone())
                } else {
                    let o = tokio::fs::read_to_string(&new_parent)
                        .await
                        .unwrap_or_default();
                    (o.clone(), o)
                };
                let updated = insert_rust_mod_declaration(&cur, new_stem, preserved_pub);
                if updated != orig {
                    file_map.insert(k, (new_parent, orig, updated));
                }
            }
        }

        // 3. Optional cross-crate `use` path prefix rewrite in the same atomic transaction!
        if let (Some(from_p), Some(to_p)) = (
            get_arg_str(params, "rewriteUseFrom")
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            get_arg_str(params, "rewriteUseTo")
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            for f in enumerate_workspace_files(
                &self.inner.workspace_root,
                &self.inner.workspace_root,
                &["rs"],
            ) {
                if path_key(&f) == path_key(&src_path) {
                    continue;
                }
                let k = path_key(&f);
                let (orig, cur) = if let Some((_, o, c)) = file_map.get(&k) {
                    (o.clone(), c.clone())
                } else if let Ok(o) = tokio::fs::read_to_string(&f).await {
                    (o.clone(), o)
                } else {
                    continue;
                };
                let (rewritten, count) = rewrite_rust_path_prefix(&cur, from_p, to_p);
                if count > 0 && rewritten != orig {
                    file_map.insert(k, (f, orig, rewritten));
                }
            }
        }

        // Apply any LSP edit that targeted `src_path` onto `dst_content`!
        let dst_content = file_map
            .remove(&path_key(&src_path))
            .map(|(_, _, c)| c)
            .unwrap_or_else(|| src_content.clone());

        let mut prepared = vec![(dst_path.clone(), dst_content)];
        let mut originals = vec![(src_path.clone(), src_content)];
        let mut diff_before = Vec::new();
        let mut diff_after = Vec::new();
        for (_, (p, o, n)) in file_map {
            if n != o {
                originals.push((p.clone(), o.clone()));
                prepared.push((p.clone(), n.clone()));
                diff_before.push((p.clone(), o));
                diff_after.push((p, n));
            }
        }

        let src_rel = self.relative_path(&src_path);
        let dst_rel = self.relative_path(&dst_path);
        let label = format!("move_file '{src_rel}' -> '{dst_rel}'");
        let diffs = self.build_compact_diffs(&diff_before, &diff_after);
        let created_files = vec![dst_path.clone()];
        let files_to_delete = vec![src_path.clone()];

        if mode != "apply" && mode != "commit" {
            let tx_id = self.store_module_pending(PendingTransaction {
                label: label.clone(),
                old_name: None,
                new_name: None,
                prepared,
                originals,
                created_files,
                files_to_delete,
            });
            return AgentResult::ok(
                format!(
                    "Preview {label} (+{} companion file edit(s), no files written).",
                    diffs.len()
                ),
                json!({
                    "mode": "preview",
                    "transaction": tx_id,
                    "from": src_rel,
                    "to": dst_rel,
                    "diffs": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        if let Err(err) = self
            .write_files_atomically(&prepared, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Failed to write moved file(s): {err}"));
        }
        if let Err(err) = tokio::fs::remove_file(&src_path).await {
            return AgentResult::error(format!("Moved to '{dst_rel}', but failed to delete '{src_rel}': {err}"));
        }
        self.record_modified(&src_path);

        let undo_id = self.store_undo_with_created(label.clone(), originals, created_files);
        AgentResult::ok(
            format!("Applied {label} (+{} updated file(s)).", diffs.len()),
            json!({
                "mode": "applied",
                "undoId": undo_id,
                "from": src_rel,
                "to": dst_rel,
                "diffs": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }

    /// Rewrites a Rust module/item path prefix across workspace `.rs` files (skipping strings & comments),
    /// e.g. `from="dxf_model::feedback", to="dxf_viewer_core::feedback"` or wildcard `from="dxf_model::Caritas*"`.
    pub(crate) async fn refactor_rewrite_use_path(
        &self,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        let Some(from_prefix) = get_arg_str(params, "from")
            .or_else(|| get_arg_str(params, "oldPrefix"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentResult::error("rewrite_use_path requires arguments.from.");
        };
        let Some(to_prefix) = get_arg_str(params, "to")
            .or_else(|| get_arg_str(params, "newPrefix"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentResult::error("rewrite_use_path requires arguments.to.");
        };
        if from_prefix == to_prefix {
            return AgentResult::error("rewrite_use_path: arguments.from and arguments.to are identical.");
        }

        let scope = get_arg_str(params, "scope")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| (!target.is_empty()).then_some(target));
        let scan_root = if let Some(sc) = scope {
            let candidate = self.inner.workspace_root.join(sc.replace('\\', "/"));
            if candidate.exists() {
                candidate
            } else if let Some(cr) = self.find_owning_crate(sc).await {
                cr.root_dir
            } else {
                self.inner.workspace_root.clone()
            }
        } else {
            self.inner.workspace_root.clone()
        };

        let rs_files = if scan_root.is_file() {
            vec![scan_root]
        } else {
            enumerate_workspace_files(&scan_root, &self.inner.workspace_root, &["rs"])
        };

        let mut originals = Vec::new();
        let mut prepared = Vec::new();
        let mut rel_files = Vec::new();
        let mut total_replacements = 0usize;

        for f in rs_files {
            let Ok(orig) = tokio::fs::read_to_string(&f).await else {
                continue;
            };
            let (updated, count) = rewrite_rust_path_prefix(&orig, from_prefix, to_prefix);
            if count > 0 && updated != orig {
                total_replacements += count;
                rel_files.push(self.relative_path(&f));
                originals.push((f.clone(), orig));
                prepared.push((f, updated));
            }
        }

        if prepared.is_empty() {
            return AgentResult {
                status: "unchanged".to_string(),
                summary: format!("No Rust path occurrences found for '{from_prefix}'."),
                data: Some(json!({ "changed": false, "replacements": 0 })),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }

        let diffs = self.build_compact_diffs(&originals, &prepared);
        let label = format!("rewrite_use_path '{from_prefix}' -> '{to_prefix}'");

        if mode != "apply" && mode != "commit" {
            let tx_id = self.store_module_pending(PendingTransaction {
                label: label.clone(),
                old_name: None,
                new_name: None,
                prepared,
                originals,
                created_files: Vec::new(),
                files_to_delete: Vec::new(),
            });
            return AgentResult::ok(
                format!(
                    "Preview {label}: {total_replacements} replacement(s) across {} file(s) (no files written).",
                    rel_files.len()
                ),
                json!({
                    "mode": "preview",
                    "transaction": tx_id,
                    "replacements": total_replacements,
                    "files": rel_files,
                    "diffs": diffs,
                }),
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        let client = self.current_lsp();
        if let Err(err) = self
            .write_files_atomically(&prepared, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Failed to write rewritten files: {err}"));
        }
        let undo_id = self.store_undo_with_created(label.clone(), originals, Vec::new());
        AgentResult::ok(
            format!(
                "Applied {label}: {total_replacements} replacement(s) across {} file(s).",
                rel_files.len()
            ),
            json!({
                "mode": "applied",
                "undoId": undo_id,
                "replacements": total_replacements,
                "files": rel_files,
                "diffs": diffs,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }

    pub(crate) fn store_module_pending(&self, tx: PendingTransaction) -> String {
        let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx:{seq:04}");
        if let Ok(mut map) = self.inner.pending_transactions.lock() {
            map.insert(tx_id.clone(), tx);
        }
        tx_id
    }

    fn scan_module_references(
        &self,
        mod_name: &str,
        src_key: &str,
        parent_key: Option<&str>,
    ) -> Vec<String> {
        let files = enumerate_workspace_files(
            &self.inner.workspace_root,
            &self.inner.workspace_root,
            &["rs"],
        );
        let mut hits = Vec::new();
        for f in files {
            let k = path_key(&f);
            if k == src_key {
                continue;
            }
            let is_parent = parent_key == Some(k.as_str());
            let Ok(text) = std::fs::read_to_string(&f) else {
                continue;
            };
            if !text.contains(mod_name) {
                continue;
            }
            let rel = self.relative_path(&f);
            for (idx, line) in text.lines().enumerate() {
                let t = line.trim();
                if t.starts_with("//") {
                    continue;
                }
                if is_parent && is_mod_decl_line_for(t, mod_name).is_some() {
                    continue;
                }
                if contains_rust_path_segment(t, mod_name) {
                    hits.push(format!("{rel}:{} | {}", idx + 1, t.chars().take(100).collect::<String>()));
                    if hits.len() >= 10 {
                        return hits;
                    }
                }
            }
        }
        hits
    }
}

fn find_parent_mod_file(file: &Path) -> Option<PathBuf> {
    let is_dir_mod = file
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("mod.rs"));
    let search_dir = if is_dir_mod {
        file.parent()?.parent()?
    } else {
        file.parent()?
    };
    ["mod.rs", "lib.rs", "main.rs"]
        .iter()
        .map(|name| search_dir.join(name))
        .find(|p| p.is_file() && path_key(p) != path_key(file))
}

/// Checks if `trimmed_line` is a `mod <name>;` / `pub mod <name>;` / `pub(...) mod <name>;` declaration.
/// Returns `Some(is_pub)` when matched.
fn is_mod_decl_line_for(trimmed_line: &str, mod_name: &str) -> Option<bool> {
    let no_comment = trimmed_line.split("//").next().unwrap_or("").trim();
    let target_tail = format!("mod {mod_name};");
    if no_comment == target_tail {
        return Some(false);
    }
    if no_comment.starts_with("pub") && no_comment.ends_with(&target_tail) {
        let mid = no_comment[3..no_comment.len() - target_tail.len()].trim();
        if mid.is_empty() || (mid.starts_with('(') && mid.ends_with(')')) {
            return Some(true);
        }
    }
    None
}

fn remove_rust_mod_declaration(parent_src: &str, mod_name: &str) -> (String, Option<bool>) {
    let mut was_pub = None;
    let mut out = String::with_capacity(parent_src.len());
    for seg in parent_src.split_inclusive('\n') {
        if let Some(p) = is_mod_decl_line_for(seg.trim(), mod_name) {
            was_pub = Some(p);
            continue;
        }
        out.push_str(seg);
    }
    (out, was_pub)
}

fn contains_rust_path_segment(line: &str, mod_name: &str) -> bool {
    let bytes = line.as_bytes();
    let pat = mod_name.as_bytes();
    if pat.is_empty() || bytes.len() < pat.len() {
        return false;
    }
    for (i, _) in line.match_indices(mod_name) {
        let before_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
        let after_idx = i + pat.len();
        let after_ok = after_idx == bytes.len() || !is_ident_byte(bytes[after_idx]);
        if !before_ok || !after_ok {
            continue;
        }
        // Only treat as module reference when used with `::` or in a `use`/`mod` statement.
        let rest = &line[after_idx..];
        let prev = &line[..i];
        if rest.starts_with("::")
            || prev.ends_with("::")
            || line.trim_start().starts_with("use ")
            || line.trim_start().starts_with("pub use ")
        {
            return true;
        }
    }
    false
}

/// Comment- and string-aware Rust path prefix rewriter with strict identifier boundary checks.
/// Supports both exact prefixes (`dxf_model::feedback` -> `dxf_viewer_core::feedback`)
/// and wildcard prefixes (`dxf_model::Caritas*` -> `dxf_caritas_spec::Caritas*`).
pub fn rewrite_rust_path_prefix(source: &str, from: &str, to: &str) -> (String, usize) {
    let wildcard = from.ends_with('*');
    let from_pat = from.strip_suffix('*').unwrap_or(from);
    let to_rep = to.strip_suffix('*').unwrap_or(to);
    if from_pat.is_empty() {
        return (source.to_string(), 0);
    }

    let bytes = source.as_bytes();
    let pat_bytes = from_pat.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    let mut count = 0usize;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
            }
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if block_comment_depth > 0 {
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                out.push_str("/*");
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                out.push_str("*/");
                i += 2;
                continue;
            }
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if bytes[i] == b'\\' {
                escaped = true;
            } else if bytes[i] == b'"' {
                in_string = false;
            }
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        // Detect comment / string entry
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            in_line_comment = true;
            out.push_str("//");
            i += 2;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_comment_depth = 1;
            out.push_str("/*");
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }

        // Attempt boundary-checked prefix match
        if bytes[i..].starts_with(pat_bytes) {
            let before_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            let end_idx = i + pat_bytes.len();
            let after_ok = wildcard || end_idx == bytes.len() || !is_ident_byte(bytes[end_idx]);
            if before_ok && after_ok {
                out.push_str(to_rep);
                i = end_idx;
                count += 1;
                continue;
            }
        }

        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, count)
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rewrite_rust_path_prefix_respects_boundaries_comments_strings_and_wildcards() {
        let src = r#"
use dxf_model::feedback::{FeedbackItem, Status};
use dxf_model::feedback_v2::Other;
use my_dxf_model::feedback::SkipMe;
// dxf_model::feedback::InComment
const NOTE: &str = "dxf_model::feedback::InString";
fn run() {
    let _ = dxf_model::feedback::make();
}
"#;
        let (out, n) = rewrite_rust_path_prefix(src, "dxf_model::feedback", "dxf_viewer_core::feedback");
        assert_eq!(n, 2, "only exact code occurrences must match:\n{out}");
        assert!(out.contains("use dxf_viewer_core::feedback::{FeedbackItem, Status};"));
        assert!(out.contains("let _ = dxf_viewer_core::feedback::make();"));
        assert!(out.contains("use dxf_model::feedback_v2::Other;"));
        assert!(out.contains("use my_dxf_model::feedback::SkipMe;"));
        assert!(out.contains("// dxf_model::feedback::InComment"));
        assert!(out.contains("\"dxf_model::feedback::InString\""));

        let wild_src = "use dxf_model::CaritasSpec;\nlet x = dxf_model::CaritasRule::default();\n";
        let (w_out, wn) = rewrite_rust_path_prefix(wild_src, "dxf_model::Caritas*", "dxf_caritas_spec::Caritas*");
        assert_eq!(wn, 2);
        assert!(w_out.contains("use dxf_caritas_spec::CaritasSpec;"));
        assert!(w_out.contains("dxf_caritas_spec::CaritasRule::default()"));
    }

    #[tokio::test]
    async fn split_to_dir_mod_delete_file_move_file_and_rewrite_use_path_all_undo_cleanly() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        tokio::fs::create_dir_all(root.join("src/sub")).await.unwrap();
        tokio::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"modops_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("src/lib.rs"),
            "pub mod foo;\npub mod dead_mod;\npub mod sub;\n\npub fn use_foo() -> i32 { foo::val() }\n",
        )
        .await
        .unwrap();
        tokio::fs::write(root.join("src/foo.rs"), "pub fn val() -> i32 { 7 }\n")
            .await
            .unwrap();
        tokio::fs::write(root.join("src/dead_mod.rs"), "pub fn unused() {}\n")
            .await
            .unwrap();
        tokio::fs::write(root.join("src/sub/mod.rs"), "").await.unwrap();

        let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

        // 1. split_to_dir_mod + undo!
        let sp = backend
            .handle_tool(
                "refactor",
                json!({ "operation": "split_to_dir_mod", "target": "src/foo.rs", "mode": "apply" }),
            )
            .await;
        assert_eq!(sp.status, "ok", "split failed: {}", sp.summary);
        assert!(!root.join("src/foo.rs").exists());
        assert!(root.join("src/foo/mod.rs").is_file());
        let sp_undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": "" }))
            .await;
        assert_eq!(sp_undo.status, "ok", "split undo failed: {}", sp_undo.summary);
        assert!(root.join("src/foo.rs").is_file());
        assert!(!root.join("src/foo/mod.rs").exists());

        // 2. delete_file rejects referenced `foo.rs`, deletes unreferenced `dead_mod.rs` + cleans lib.rs, and undoes!
        let del_bad = backend
            .handle_tool(
                "refactor",
                json!({ "operation": "delete_file", "target": "src/foo.rs", "mode": "apply" }),
            )
            .await;
        assert_eq!(del_bad.status, "error", "referenced module must be rejected");
        let del_ok = backend
            .handle_tool(
                "refactor",
                json!({ "operation": "delete_file", "target": "src/dead_mod.rs", "mode": "apply" }),
            )
            .await;
        assert_eq!(del_ok.status, "ok", "delete dead_mod failed: {}", del_ok.summary);
        assert!(!root.join("src/dead_mod.rs").exists());
        assert!(!std::fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("dead_mod"));
        let del_undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": "" }))
            .await;
        assert_eq!(del_undo.status, "ok");
        assert!(root.join("src/dead_mod.rs").is_file());
        assert!(std::fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("pub mod dead_mod;"));

        // 3. move_file (`src/dead_mod.rs` -> `src/sub/moved.rs`) updates parent mods + undo!
        let mv = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "move_file",
                    "target": "src/dead_mod.rs",
                    "mode": "apply",
                    "arguments": { "to": "src/sub/moved.rs" }
                }),
            )
            .await;
        assert_eq!(mv.status, "ok", "move_file failed: {}", mv.summary);
        assert!(!root.join("src/dead_mod.rs").exists());
        assert!(root.join("src/sub/moved.rs").is_file());
        assert!(std::fs::read_to_string(root.join("src/sub/mod.rs"))
            .unwrap()
            .contains("pub mod moved;"));
        let mv_undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": "" }))
            .await;
        assert_eq!(mv_undo.status, "ok");
        assert!(root.join("src/dead_mod.rs").is_file());
        assert!(!root.join("src/sub/moved.rs").exists());

        // 4. rewrite_use_path + undo!
        let rw = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "rewrite_use_path",
                    "mode": "apply",
                    "arguments": { "from": "foo::val", "to": "crate::foo::val" }
                }),
            )
            .await;
        assert_eq!(rw.status, "ok", "rewrite_use_path failed: {}", rw.summary);
        assert!(std::fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("crate::foo::val()"));
        let rw_undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": "" }))
            .await;
        assert_eq!(rw_undo.status, "ok");
        assert!(!std::fs::read_to_string(root.join("src/lib.rs"))
            .unwrap()
            .contains("crate::foo::val()"));
    }
}
