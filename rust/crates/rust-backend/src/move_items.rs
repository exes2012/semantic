//! Generalized AST-based Rust item mover (`refactor(operation="move_items")`).
//!
//! Moves selected top-level items (by name or line range) byte-for-byte from a source `.rs`
//! file into either a brand-new OR an already-existing destination `.rs` file:
//! - Checks destination AST declarations & imports for name conflicts BEFORE touching disk;
//! - Strips stale self-imports in the destination file when moving an item into a module that
//!   previously imported it from the source;
//! - Inserts moved production items before any existing `#[cfg(test)]` block in the destination;
//! - Updates `use` statements (single, aliased, and grouped `{...}`) and qualified path
//!   references across the owning crate (including `lib.rs`, sibling `super::`, and `tests/`),
//!   plus imports still needed by remaining code in the source file;
//! - Preserves full preview isolation (`mode="preview"`) and atomic multi-file `undo`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::{get_arg_str, PendingTransaction, RustWorkspaceBackend};
use crate::extract_module::{
    classify_relation, find_parent_mod_file, is_valid_ident, parse_bool_opt, parse_line_ranges,
    parse_str_list, parse_top_level_rust_items, remove_byte_spans, select_items, TopItem,
};
use crate::semantic_edit::insert_rust_mod_declaration;
use crate::uri::{enumerate_workspace_files, is_inside_workspace, normalize_path, resolve_existing_file};
use crate::AgentResult;

impl RustWorkspaceBackend {
    pub(crate) async fn refactor_move_items(
        &self,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        if target.trim().is_empty() {
            return AgentResult::error("move_items requires a source `.rs` file in `target`.");
        }
        let Some(src_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("Source file not found for move_items: '{target}'."));
        };
        if !src_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return AgentResult::error("move_items only applies to `.rs` files.");
        }

        let Some(raw_to) = get_arg_str(params, "to")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentResult::error(
                "move_items requires arguments.to (destination `.rs` file path).",
            );
        };
        let dst_candidate = {
            let normalized_to = raw_to.replace('\\', "/");
            let p = Path::new(&normalized_to);
            if p.is_absolute() {
                normalize_path(p)
            } else {
                normalize_path(&self.inner.workspace_root.join(p))
            }
        };
        if !is_inside_workspace(&self.inner.workspace_root, &dst_candidate) {
            return AgentResult::error(format!(
                "Destination '{raw_to}' is outside the workspace."
            ));
        }
        if !dst_candidate
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return AgentResult::error("move_items destination `arguments.to` must end with `.rs`.");
        }
        if same_path_ci(&src_path, &dst_candidate) {
            return AgentResult::error("move_items source and destination refer to the same file.");
        }

        let dst_exists = dst_candidate.exists();
        let relation = classify_relation(&src_path, &dst_candidate);

        // Brand-new child module extraction (auto-split `foo.rs` -> `foo/mod.rs` + `foo/sub.rs`)
        // already re-exports from the parent so external paths stay valid; reuse `extract_module`.
        if !dst_exists && relation.is_child() {
            return self.refactor_extract_module(target, params, mode).await;
        }

        let dst_stem = dst_candidate
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if !is_valid_ident(&dst_stem) && dst_stem != "mod" {
            return AgentResult::error(format!(
                "Destination filename '{dst_stem}.rs' is not a valid Rust module identifier."
            ));
        }

        let wanted_items = parse_str_list(params, &["items", "symbols", "names"]);
        let wanted_ranges = match parse_line_ranges(params) {
            Ok(r) => r,
            Err(e) => return AgentResult::error(e),
        };
        if wanted_items.is_empty() && wanted_ranges.is_empty() {
            return AgentResult::error(
                "move_items requires arguments.items (symbol names) and/or arguments.ranges (e.g. [\"120-210\"]).",
            );
        }

        let copy_imports = parse_bool_opt(params, "copyImports").unwrap_or(true);
        let re_export = parse_bool_opt(params, "reExport").unwrap_or(false);
        let register_mod = parse_bool_opt(params, "registerMod").unwrap_or(!dst_exists);
        let update_references = parse_bool_opt(params, "updateReferences").unwrap_or(!re_export);
        let visibility = get_arg_str(params, "visibility")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("pub")
            .to_string();

        let src_content = match tokio::fs::read_to_string(&src_path).await {
            Ok(s) => s,
            Err(e) => return AgentResult::error(format!("Failed to read '{target}': {e}")),
        };
        let line_ending = if src_content.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };

        let top_items = parse_top_level_rust_items(&src_content);
        if top_items.is_empty() {
            return AgentResult::error(format!(
                "No top-level Rust items parsed in '{}'.",
                self.relative_path(&src_path)
            ));
        }

        let selected_indices = match select_items(&top_items, &wanted_items, &wanted_ranges) {
            Ok(idxs) => idxs,
            Err(e) => return AgentResult::error(e),
        };
        let selected: Vec<&TopItem> = selected_indices.iter().map(|&i| &top_items[i]).collect();
        let remaining_items: Vec<&TopItem> = top_items
            .iter()
            .enumerate()
            .filter(|(i, _)| !selected_indices.contains(i))
            .map(|(_, it)| it)
            .collect();

        let src_rel = self.relative_path(&src_path);
        let dst_rel = self.relative_path(&dst_candidate);

        // Locate owning crate root & module paths (`crate::...`) for both source and destination.
        let crate_info = self.find_owning_crate(&src_rel).await;
        let crate_root = crate_info
            .as_ref()
            .map(|c| c.root_dir.clone())
            .or_else(|| find_nearest_cargo_dir(&src_path, &self.inner.workspace_root))
            .unwrap_or_else(|| self.inner.workspace_root.clone());
        let crate_ident = crate_info
            .as_ref()
            .map(|c| c.name.replace('-', "_"))
            .or_else(|| read_package_name_ident(&crate_root));
        let src_mod_segs = rust_module_segments(&crate_root, &src_path);
        let dst_mod_segs = rust_module_segments(&crate_root, &dst_candidate);

        // Collect moved public/callable symbol names (for conflict checks & reference rewriting).
        let moved_symbol_names: Vec<String> = selected
            .iter()
            .filter(|it| !it.is_cfg_test && !matches!(it.kind.as_str(), "impl" | "use"))
            .map(|it| it.name.clone())
            .collect();
        let moved_name_set: HashSet<String> = moved_symbol_names.iter().cloned().collect();

        // Warnings for moving `impl Type` away from `struct Type` across non-child modules.
        let mut warnings: Vec<String> = Vec::new();
        let remaining_types: HashSet<&str> = remaining_items
            .iter()
            .filter(|it| matches!(it.kind.as_str(), "struct" | "enum" | "union"))
            .map(|it| it.name.as_str())
            .collect();
        for it in &selected {
            if it.kind == "impl" {
                if let Some(ref ty) = it.impl_target_type {
                    if remaining_types.contains(ty.as_str()) {
                        warnings.push(format!(
                            "Moving `impl {ty}` from '{src_rel}' into non-child module '{dst_rel}' loses access to private fields of `{ty}`."
                        ));
                    }
                }
            }
        }

        // Preserve every moved block byte-for-byte!
        let extracted_blocks: Vec<&str> = selected
            .iter()
            .map(|it| &src_content[it.full_start_byte..it.end_byte])
            .collect();

        let mut prepared: Vec<(PathBuf, String)> = Vec::new();
        let mut originals: Vec<(PathBuf, String)> = Vec::new();
        let mut created_files: Vec<PathBuf> = Vec::new();

        // Prepare destination content (existing file with conflict check, or brand-new file).
        if dst_exists {
            let dst_existing = match tokio::fs::read_to_string(&dst_candidate).await {
                Ok(s) => s,
                Err(e) => {
                    return AgentResult::error(format!("Failed to read destination '{dst_rel}': {e}"))
                }
            };
            let dst_line_ending = if dst_existing.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let dst_items = parse_top_level_rust_items(&dst_existing);

            // Mandatory AST + import name conflict check BEFORE modifying anything!
            let conflicts = check_destination_conflicts(
                &dst_existing,
                &dst_items,
                &selected,
                &src_content,
                src_mod_segs.as_deref(),
                &dst_rel,
            );
            if !conflicts.is_empty() {
                return AgentResult::error(format!(
                    "Name conflict(s) in destination '{dst_rel}' (no files modified):\n  - {}",
                    conflicts.join("\n  - ")
                ));
            }

            // Strip now-stale self-imports from `src_mod` inside `dst_existing` & unqualify calls.
            let mut dst_updated = dst_existing.clone();
            if let (Some(ref sm), Some(ref dm)) = (&src_mod_segs, &dst_mod_segs) {
                if !moved_name_set.is_empty() {
                    let prefixes =
                        compute_src_prefixes_for_file(sm, dm, Some(dm), crate_ident.as_deref(), false);
                    for (src_pref, _) in &prefixes {
                        dst_updated = strip_moved_imports_and_qualifiers_in_dst(
                            &dst_updated,
                            src_pref,
                            &moved_name_set,
                            dst_line_ending,
                        );
                    }
                }
            }

            // Copy non-duplicate `use` statements from source (excluding self-imports of dst).
            if copy_imports {
                let dst_prefix_str = dst_mod_segs
                    .as_ref()
                    .map(|segs| format_mod_path(segs))
                    .unwrap_or_default();
                let existing_use_trimmed: HashSet<String> = parse_top_level_rust_items(&dst_updated)
                    .into_iter()
                    .filter(|it| it.kind == "use")
                    .map(|it| dst_updated[it.full_start_byte..it.end_byte].trim().to_string())
                    .collect();
                let mut new_uses: Vec<String> = Vec::new();
                for it in &top_items {
                    if it.kind != "use" {
                        continue;
                    }
                    let stmt = src_content[it.full_start_byte..it.end_byte].trim();
                    if existing_use_trimmed.contains(stmt) {
                        continue;
                    }
                    if !dst_prefix_str.is_empty() && stmt.contains(&dst_prefix_str) {
                        continue;
                    }
                    // Also skip use statements importing only a moved symbol back into itself.
                    if moved_name_set.iter().any(|n| stmt.ends_with(&format!("::{n};"))) {
                        continue;
                    }
                    new_uses.push(stmt.to_string());
                }
                if !new_uses.is_empty() {
                    dst_updated = insert_use_lines(&dst_updated, &new_uses, dst_line_ending);
                }
            }

            // Insert moved blocks before first #[cfg(test)] block (or at end of file).
            dst_updated = insert_blocks_into_existing_file(
                &dst_updated,
                &extracted_blocks,
                dst_line_ending,
            );

            originals.push((dst_candidate.clone(), dst_existing));
            prepared.push((dst_candidate.clone(), dst_updated));
        } else {
            // Brand-new sibling / cross-module file.
            let mut dst_content = String::new();
            if copy_imports {
                let use_stmts: Vec<&str> = top_items
                    .iter()
                    .filter(|it| it.kind == "use")
                    .map(|it| &src_content[it.full_start_byte..it.end_byte])
                    .collect();
                if !use_stmts.is_empty() {
                    dst_content.push_str(&use_stmts.join(line_ending));
                    dst_content.push_str(line_ending);
                    dst_content.push_str(line_ending);
                }
            }
            let sep = format!("{line_ending}{line_ending}");
            dst_content.push_str(&extracted_blocks.join(&sep));
            dst_content.push_str(line_ending);

            created_files.push(dst_candidate.clone());
            prepared.push((dst_candidate.clone(), dst_content));

            if register_mod {
                if let Some(parent_mod) = find_parent_mod_file(&dst_candidate) {
                    if let Ok(parent_orig) = tokio::fs::read_to_string(&parent_mod).await {
                        let is_pub = visibility.starts_with("pub");
                        let parent_updated =
                            insert_rust_mod_declaration(&parent_orig, &dst_stem, is_pub);
                        if parent_updated != parent_orig {
                            originals.push((parent_mod.clone(), parent_orig));
                            prepared.push((parent_mod, parent_updated));
                        }
                    }
                }
            }
        }

        // Remove moved spans from source file & add imports/re-exports for remaining references in source.
        let mut src_remaining = remove_byte_spans(&src_content, &selected, line_ending);
        if let Some(ref dm) = dst_mod_segs {
            let dst_mod_path = format_mod_path(dm);
            if re_export && !moved_symbol_names.is_empty() {
                let mut pub_names: Vec<&str> = Vec::new();
                let mut crate_names: Vec<&str> = Vec::new();
                for it in &selected {
                    if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "use") {
                        continue;
                    }
                    if it.visibility == "pub" {
                        pub_names.push(&it.name);
                    } else if it.visibility.starts_with("pub(crate)") {
                        crate_names.push(&it.name);
                    }
                }
                let mut lines_to_add = Vec::new();
                if !pub_names.is_empty() {
                    lines_to_add.push(format_use_group("pub use", &dst_mod_path, &pub_names));
                }
                if !crate_names.is_empty() {
                    lines_to_add.push(format_use_group("pub(crate) use", &dst_mod_path, &crate_names));
                }
                if !lines_to_add.is_empty() {
                    src_remaining = insert_use_lines(&src_remaining, &lines_to_add, line_ending);
                }
            } else if !moved_symbol_names.is_empty() {
                let still_used: Vec<&str> = moved_symbol_names
                    .iter()
                    .filter(|name| contains_whole_word_ident(&src_remaining, name))
                    .map(String::as_str)
                    .collect();
                if !still_used.is_empty() {
                    let import_line = format_use_group("use", &dst_mod_path, &still_used);
                    src_remaining = insert_use_lines(&src_remaining, &[import_line], line_ending);
                }
            }
        }

        originals.push((src_path.clone(), src_content.clone()));
        prepared.push((src_path.clone(), src_remaining));

        // Update caller references across the owning crate!
        let mut updated_ref_files: Vec<String> = Vec::new();
        if update_references && !moved_name_set.is_empty() {
            if let (Some(ref sm), Some(ref dm)) = (&src_mod_segs, &dst_mod_segs) {
                if sm != dm {
                    let all_rs =
                        enumerate_workspace_files(&crate_root, &self.inner.workspace_root, &["rs"]);
                    for fpath in all_rs {
                        if same_path_ci(&fpath, &src_path) || same_path_ci(&fpath, &dst_candidate) {
                            continue;
                        }
                        // If file was already staged (e.g. parent `lib.rs` with new `pub mod`), edit staged copy!
                        let existing_staged_idx =
                            prepared.iter().position(|(p, _)| same_path_ci(p, &fpath));
                        let current_text = if let Some(idx) = existing_staged_idx {
                            prepared[idx].1.clone()
                        } else {
                            match tokio::fs::read_to_string(&fpath).await {
                                Ok(s) => s,
                                Err(_) => continue,
                            }
                        };

                        // Fast pre-filter: skip files that don't mention any moved symbol name.
                        if !moved_symbol_names
                            .iter()
                            .any(|n| current_text.contains(n.as_str()))
                        {
                            continue;
                        }

                        let f_mod_segs = rust_module_segments(&crate_root, &fpath);
                        let is_external_target = f_mod_segs.is_none();
                        let prefixes = compute_src_prefixes_for_file(
                            sm,
                            dm,
                            f_mod_segs.as_deref(),
                            crate_ident.as_deref(),
                            is_external_target,
                        );
                        let f_le = if current_text.contains("\r\n") {
                            "\r\n"
                        } else {
                            "\n"
                        };
                        let mut rewritten = current_text.clone();
                        for (src_pref, dst_pref) in &prefixes {
                            rewritten = rewrite_references_in_file(
                                &rewritten,
                                src_pref,
                                dst_pref,
                                &moved_name_set,
                                f_le,
                            );
                        }
                        if rewritten != current_text {
                            updated_ref_files.push(self.relative_path(&fpath));
                            if let Some(idx) = existing_staged_idx {
                                prepared[idx].1 = rewritten;
                            } else {
                                originals.push((fpath.clone(), current_text));
                                prepared.push((fpath, rewritten));
                            }
                        }
                    }
                }
            }
        }

        let moved_names: Vec<String> = selected
            .iter()
            .map(|it| {
                if it.kind == "impl" {
                    it.name.clone()
                } else {
                    format!("{} {}", it.kind, it.name)
                }
            })
            .collect();
        let rel_files: Vec<String> = prepared
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();
        let diffs = self.build_compact_diffs(&originals, &prepared);
        let label = format!(
            "move_items {} item(s) '{src_rel}' -> '{dst_rel}'{}",
            selected.len(),
            if updated_ref_files.is_empty() {
                String::new()
            } else {
                format!(" (+{} caller file(s) updated)", updated_ref_files.len())
            }
        );

        let is_preview = !matches!(mode, "apply" | "commit");
        if is_preview {
            let tx_id = self.store_module_pending(PendingTransaction {
                label: label.clone(),
                old_name: None,
                new_name: None,
                prepared,
                originals,
                created_files,
                files_to_delete: Vec::new(),
            });
            let warn_note = if warnings.is_empty() {
                String::new()
            } else {
                format!(" Warning: {}", warnings.join(" "))
            };
            return AgentResult::ok(
                format!("Preview {label} (no files written).{warn_note}"),
                json!({
                    "mode": "preview",
                    "transaction": tx_id,
                    "from": src_rel,
                    "to": dst_rel,
                    "destinationExisted": dst_exists,
                    "movedItems": moved_names,
                    "movedCount": selected.len(),
                    "updatedReferenceFiles": updated_ref_files,
                    "files": rel_files,
                    "diffs": diffs,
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
            return AgentResult::error(format!("Failed to write files for move_items: {err}"));
        }
        for (p, _) in &prepared {
            self.record_modified(p);
        }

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
                "destinationExisted": dst_exists,
                "movedItems": moved_names,
                "movedCount": selected.len(),
                "updatedReferenceFiles": updated_ref_files,
                "files": rel_files,
                "diffs": diffs,
                "warnings": warnings,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }
}

/// Checks whether moving `selected` into `dst_existing` would create a duplicate symbol
/// declaration, conflicting `use` import (from an unrelated module), or duplicate `impl`.
fn check_destination_conflicts(
    dst_existing: &str,
    dst_items: &[TopItem],
    selected: &[&TopItem],
    src_content: &str,
    src_mod_segs: Option<&[String]>,
    dst_rel: &str,
) -> Vec<String> {
    let mut conflicts = Vec::new();
    let src_mod_str = src_mod_segs.map(format_mod_path);
    let src_leaf = src_mod_segs.and_then(|s| s.last()).cloned();

    // Collect existing imported names in `dst` from UNRELATED modules (imports from `src_mod`
    // are stale self-imports that we strip automatically rather than treating as conflicts).
    let mut unrelated_imports: Vec<(String, usize, String)> = Vec::new();
    for ex in dst_items {
        if ex.kind != "use" {
            continue;
        }
        let stmt = dst_existing[ex.full_start_byte..ex.end_byte].trim();
        let is_from_src = src_mod_str
            .as_ref()
            .is_some_and(|sm| stmt.contains(sm.as_str()))
            || src_leaf
                .as_ref()
                .is_some_and(|leaf| stmt.contains(&format!("super::{leaf}::")));
        if is_from_src {
            continue;
        }
        for imported in extract_imported_leaf_names(stmt) {
            unrelated_imports.push((imported, ex.start_line, stmt.to_string()));
        }
    }

    for sel in selected {
        if sel.kind == "use" {
            continue;
        }
        if sel.kind == "impl" {
            let sel_hdr = first_signature_line(&src_content[sel.full_start_byte..sel.end_byte]);
            if sel_hdr.contains(" for ") {
                for ex in dst_items {
                    if ex.kind == "impl" && ex.is_cfg_test == sel.is_cfg_test {
                        let ex_hdr =
                            first_signature_line(&dst_existing[ex.full_start_byte..ex.end_byte]);
                        if ex_hdr == sel_hdr {
                            conflicts.push(format!(
                                "duplicate trait impl `{sel_hdr}` already exists in '{dst_rel}' at line {}",
                                ex.start_line
                            ));
                        }
                    }
                }
            }
            continue;
        }

        // Direct declaration collision
        for ex in dst_items {
            if matches!(ex.kind.as_str(), "use" | "impl") {
                continue;
            }
            if ex.is_cfg_test == sel.is_cfg_test && ex.name == sel.name {
                conflicts.push(format!(
                    "{} `{}` already defined in '{dst_rel}' at line {} (existing {})",
                    sel.kind, sel.name, ex.start_line, ex.kind
                ));
            }
        }

        // Unrelated `use` import collision (would trigger rustc E0255)
        if !sel.is_cfg_test {
            for (imp_name, imp_line, imp_stmt) in &unrelated_imports {
                if imp_name == &sel.name {
                    conflicts.push(format!(
                        "`{}` conflicts with existing import `{imp_stmt}` in '{dst_rel}' at line {imp_line}",
                        sel.name
                    ));
                }
            }
        }
    }

    conflicts
}

fn first_signature_line(block: &str) -> String {
    for line in block.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with('#') {
            continue;
        }
        return t
            .split('{')
            .next()
            .unwrap_or(t)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

/// Extracts imported binding names (respecting `as Alias` and `{A, B as C}`) from a `use` statement.
fn extract_imported_leaf_names(stmt: &str) -> Vec<String> {
    let body = stmt
        .trim()
        .trim_end_matches(';')
        .trim();
    let Some(pos) = body.find("use ") else {
        return Vec::new();
    };
    let rest = body[pos + 4..].trim();
    let mut names = Vec::new();
    if let (Some(l), Some(r)) = (rest.find('{'), rest.rfind('}')) {
        if r > l {
            for part in rest[l + 1..r].split(',') {
                let p = part.trim();
                if p.is_empty() || p == "self" || p == "*" {
                    continue;
                }
                let leaf = binding_name_of_use_entry(p);
                if is_valid_ident(&leaf) {
                    names.push(leaf);
                }
            }
            return names;
        }
    }
    let leaf = binding_name_of_use_entry(rest);
    if is_valid_ident(&leaf) {
        names.push(leaf);
    }
    names
}

fn binding_name_of_use_entry(entry: &str) -> String {
    if let Some((_, alias)) = entry.rsplit_once(" as ") {
        alias.trim().to_string()
    } else {
        entry
            .rsplit("::")
            .next()
            .unwrap_or(entry)
            .trim()
            .to_string()
    }
}

fn target_ident_of_use_entry(entry: &str) -> String {
    let before_alias = entry.split(" as ").next().unwrap_or(entry).trim();
    before_alias
        .rsplit("::")
        .next()
        .unwrap_or(before_alias)
        .trim()
        .to_string()
}

/// Computes module path segments relative to `<crate_root>/src`:
/// - `src/lib.rs` / `src/main.rs` -> `Some([])` (represents `crate`)
/// - `src/alpha.rs` or `src/alpha/mod.rs` -> `Some(["alpha"])`
/// - `src/a/b.rs` -> `Some(["a", "b"])`
/// - `tests/foo.rs` (outside `src/`) -> `None`
fn rust_module_segments(crate_root: &Path, file_path: &Path) -> Option<Vec<String>> {
    let src_dir = crate_root.join("src");
    let rel = strip_prefix_ci(&src_dir, file_path)?;
    let mut parts: Vec<String> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(ToString::to_string))
        .collect();
    let last = parts.pop()?;
    let stem = last.strip_suffix(".rs").unwrap_or(&last);
    if matches!(stem, "lib" | "main") && parts.is_empty() {
        return Some(Vec::new());
    }
    if stem != "mod" {
        parts.push(stem.to_string());
    }
    Some(parts)
}

fn format_mod_path(segs: &[String]) -> String {
    if segs.is_empty() {
        "crate".to_string()
    } else {
        format!("crate::{}", segs.join("::"))
    }
}

/// Computes all `(src_prefix, dst_prefix)` spelling pairs valid inside `caller_file`.
fn compute_src_prefixes_for_file(
    src_segs: &[String],
    dst_segs: &[String],
    caller_segs: Option<&[String]>,
    crate_ident: Option<&str>,
    is_external_target: bool,
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut push_pair = |a: String, b: String| {
        if a != b && seen.insert((a.clone(), b.clone())) {
            pairs.push((a, b));
        }
    };

    // 1. Always match `crate::...` when inside `src/`.
    if !is_external_target {
        push_pair(format_mod_path(src_segs), format_mod_path(dst_segs));
    }

    // 2. Inside crate root (`lib.rs` / `main.rs`, empty caller_segs): bare `alpha` -> `beta`.
    if caller_segs.is_some_and(|c| c.is_empty()) && !src_segs.is_empty() && !dst_segs.is_empty() {
        push_pair(src_segs.join("::"), dst_segs.join("::"));
    }

    // 3. Sibling relative `super::<src_leaf>` -> `super::<dst_leaf>` when sharing exact parent module.
    if let Some(c_segs) = caller_segs {
        if !c_segs.is_empty() && !src_segs.is_empty() && !dst_segs.is_empty() {
            let c_parent = &c_segs[..c_segs.len() - 1];
            let s_parent = &src_segs[..src_segs.len() - 1];
            let d_parent = &dst_segs[..dst_segs.len() - 1];
            if c_parent == s_parent && s_parent == d_parent {
                push_pair(
                    format!("super::{}", src_segs.last().unwrap()),
                    format!("super::{}", dst_segs.last().unwrap()),
                );
            }
        }
    }

    // 4. Integration tests / examples / benches (`tests/*.rs`): `<crate_ident>::alpha` -> `<crate_ident>::beta`.
    if is_external_target {
        if let Some(ident) = crate_ident {
            let s = if src_segs.is_empty() {
                ident.to_string()
            } else {
                format!("{ident}::{}", src_segs.join("::"))
            };
            let d = if dst_segs.is_empty() {
                ident.to_string()
            } else {
                format!("{ident}::{}", dst_segs.join("::"))
            };
            push_pair(s, d);
        }
    }

    pairs
}

/// Rewrites `use` statements (single, aliased, and grouped `{...}`) and direct qualified path
/// references `<src_prefix>::<Sym>` -> `<dst_prefix>::<Sym>` in a caller file.
fn rewrite_references_in_file(
    source: &str,
    src_prefix: &str,
    dst_prefix: &str,
    moved: &HashSet<String>,
    line_ending: &str,
) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let is_use_line = trimmed.starts_with("use ")
            || trimmed.starts_with("pub use ")
            || trimmed.starts_with("pub(") && trimmed.contains(" use ");
        if is_use_line && trimmed.ends_with(';') {
            if let Some(rewritten_lines) =
                rewrite_use_line(line, src_prefix, dst_prefix, moved, false)
            {
                out_lines.extend(rewritten_lines);
                continue;
            }
        }
        // Rewrite qualified references `<src_prefix>::<Sym>` on normal code lines.
        let mut updated = line.to_string();
        for sym in moved {
            let needle = format!("{src_prefix}::{sym}");
            let repl = format!("{dst_prefix}::{sym}");
            updated = replace_qualified_ident(&updated, &needle, &repl);
        }
        out_lines.push(updated);
    }
    let mut joined = out_lines.join(line_ending);
    if source.ends_with('\n') && !joined.ends_with('\n') {
        joined.push_str(line_ending);
    }
    joined
}

/// Strips stale `use <src_prefix>::<MovedSym>;` imports inside the destination file itself
/// (removing moved entries from grouped `use` lines) and replaces `<src_prefix>::<MovedSym>`
/// calls with bare `<MovedSym>`.
fn strip_moved_imports_and_qualifiers_in_dst(
    source: &str,
    src_prefix: &str,
    moved: &HashSet<String>,
    line_ending: &str,
) -> String {
    let mut out_lines: Vec<String> = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let is_use_line = trimmed.starts_with("use ")
            || trimmed.starts_with("pub use ")
            || trimmed.starts_with("pub(") && trimmed.contains(" use ");
        if is_use_line && trimmed.ends_with(';') {
            if let Some(rewritten_lines) =
                rewrite_use_line(line, src_prefix, "", moved, true)
            {
                out_lines.extend(rewritten_lines);
                continue;
            }
        }
        let mut updated = line.to_string();
        for sym in moved {
            let needle = format!("{src_prefix}::{sym}");
            updated = replace_qualified_ident(&updated, &needle, sym);
        }
        out_lines.push(updated);
    }
    let mut joined = out_lines.join(line_ending);
    if source.ends_with('\n') && !joined.ends_with('\n') {
        joined.push_str(line_ending);
    }
    joined
}

/// Rewrites one single-line `use` statement matching `src_prefix::...`.
/// When `drop_moved == true`, moved entries are dropped (used inside destination file itself).
fn rewrite_use_line(
    line: &str,
    src_prefix: &str,
    dst_prefix: &str,
    moved: &HashSet<String>,
    drop_moved: bool,
) -> Option<Vec<String>> {
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let trimmed = line.trim();
    let use_pos = trimmed.find("use ")?;
    let vis_prefix = &trimmed[..use_pos + 4]; // e.g. "use " or "pub use "
    let body = trimmed[use_pos + 4..].trim_end_matches(';').trim();

    let expected_head = format!("{src_prefix}::");
    let rest = body.strip_prefix(&expected_head)?;

    // Case 1: Grouped `use src_prefix::{A, B as C, D};`
    if rest.starts_with('{') && rest.ends_with('}') {
        let inner = &rest[1..rest.len() - 1];
        let mut keep: Vec<String> = Vec::new();
        let mut moved_entries: Vec<String> = Vec::new();
        for part in inner.split(',') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let ident = target_ident_of_use_entry(p);
            if moved.contains(&ident) {
                moved_entries.push(p.to_string());
            } else {
                keep.push(p.to_string());
            }
        }
        if moved_entries.is_empty() {
            return None;
        }
        let mut result = Vec::new();
        if !keep.is_empty() {
            let keep_str = if keep.len() == 1 {
                keep[0].clone()
            } else {
                format!("{{{}}}", keep.join(", "))
            };
            result.push(format!("{indent}{vis_prefix}{src_prefix}::{keep_str};"));
        }
        if !drop_moved && !moved_entries.is_empty() {
            let mv_str = if moved_entries.len() == 1 {
                moved_entries[0].clone()
            } else {
                format!("{{{}}}", moved_entries.join(", "))
            };
            result.push(format!("{indent}{vis_prefix}{dst_prefix}::{mv_str};"));
        }
        return Some(result);
    }

    // Case 2: Simple `use src_prefix::MovedSym;` or `use src_prefix::MovedSym as Alias;`
    let ident = target_ident_of_use_entry(rest);
    if !moved.contains(&ident) {
        return None;
    }
    if drop_moved {
        Some(Vec::new())
    } else {
        Some(vec![format!("{indent}{vis_prefix}{dst_prefix}::{rest};")])
    }
}

fn replace_qualified_ident(line: &str, needle: &str, replacement: &str) -> String {
    if !line.contains(needle) {
        return line.to_string();
    }
    let bytes = line.as_bytes();
    let nlen = needle.len();
    let mut out = String::with_capacity(line.len());
    let mut cursor = 0usize;
    while let Some(rel_pos) = line[cursor..].find(needle) {
        let abs = cursor + rel_pos;
        let left_ok = abs == 0 || !(is_ident_byte(bytes[abs - 1]) || bytes[abs - 1] == b':');
        let right_ok = abs + nlen >= bytes.len() || !is_ident_byte(bytes[abs + nlen]);
        if left_ok && right_ok {
            out.push_str(&line[cursor..abs]);
            out.push_str(replacement);
            cursor = abs + nlen;
        } else {
            out.push_str(&line[cursor..abs + 1]);
            cursor = abs + 1;
        }
    }
    out.push_str(&line[cursor..]);
    out
}

fn contains_whole_word_ident(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let wlen = word.len();
    let mut start = 0usize;
    while let Some(pos) = text[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = abs + wlen >= bytes.len() || !is_ident_byte(bytes[abs + wlen]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn format_use_group(prefix: &str, mod_path: &str, names: &[&str]) -> String {
    if names.len() == 1 {
        format!("{prefix} {mod_path}::{};", names[0])
    } else {
        format!("{prefix} {mod_path}::{{{}}};", names.join(", "))
    }
}

/// Inserts `use_lines` cleanly after the last top-level `use` statement (or after inner `//!` docs).
fn insert_use_lines(source: &str, use_lines: &[String], line_ending: &str) -> String {
    if use_lines.is_empty() {
        return source.to_string();
    }
    let items = parse_top_level_rust_items(source);
    let block = use_lines.join(line_ending);
    if let Some(last_use) = items.iter().rev().find(|it| it.kind == "use") {
        let insert_at = last_use.end_byte;
        let mut out = String::with_capacity(source.len() + block.len() + 4);
        out.push_str(&source[..insert_at]);
        out.push_str(line_ending);
        out.push_str(&block);
        out.push_str(&source[insert_at..]);
        return out;
    }

    // No existing `use` -> insert after leading `//!` / `#![...]` header comments.
    let mut offset = 0usize;
    for line in source.split_inclusive('\n') {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//!") || t.starts_with("#![") {
            offset += line.len();
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(source.len() + block.len() + 8);
    out.push_str(&source[..offset]);
    out.push_str(&block);
    out.push_str(line_ending);
    out.push_str(line_ending);
    out.push_str(&source[offset..]);
    out
}

/// Inserts moved item blocks byte-for-byte before the first `#[cfg(test)]` top-level block
/// in `dst_existing` (or at the end of the file when no `#[cfg(test)]` block exists).
fn insert_blocks_into_existing_file(
    dst_existing: &str,
    blocks: &[&str],
    line_ending: &str,
) -> String {
    let sep = format!("{line_ending}{line_ending}");
    let joined_blocks = blocks.join(&sep);

    let items = parse_top_level_rust_items(dst_existing);
    if let Some(first_test) = items.iter().find(|it| it.is_cfg_test) {
        let before = dst_existing[..first_test.full_start_byte].trim_end();
        let after = &dst_existing[first_test.full_start_byte..];
        let mut out = String::with_capacity(dst_existing.len() + joined_blocks.len() + 8);
        if !before.is_empty() {
            out.push_str(before);
            out.push_str(&sep);
        }
        out.push_str(&joined_blocks);
        out.push_str(&sep);
        out.push_str(after);
        return out;
    }

    let trimmed = dst_existing.trim_end();
    let mut out = String::with_capacity(dst_existing.len() + joined_blocks.len() + 8);
    if !trimmed.is_empty() {
        out.push_str(trimmed);
        out.push_str(&sep);
    }
    out.push_str(&joined_blocks);
    out.push_str(line_ending);
    out
}

fn find_nearest_cargo_dir(file_path: &Path, workspace_root: &Path) -> Option<PathBuf> {
    let mut cur = file_path.parent()?;
    loop {
        if cur.join("Cargo.toml").is_file() {
            return Some(cur.to_path_buf());
        }
        if same_path_ci(cur, workspace_root) {
            break;
        }
        cur = cur.parent()?;
    }
    None
}

fn read_package_name_ident(crate_root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(crate_root.join("Cargo.toml")).ok()?;
    let mut in_pkg = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_pkg = t == "[package]";
            continue;
        }
        if in_pkg {
            if let Some((k, v)) = t.split_once('=') {
                if k.trim() == "name" {
                    let clean = v.trim().trim_matches('"').trim_matches('\'');
                    if !clean.is_empty() {
                        return Some(clean.replace('-', "_"));
                    }
                }
            }
        }
    }
    None
}

fn same_path_ci(a: &Path, b: &Path) -> bool {
    let sa = a.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let sb = b.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    sa == sb
}

fn strip_prefix_ci(prefix: &Path, path: &Path) -> Option<PathBuf> {
    let p_str = prefix.to_string_lossy().replace('\\', "/");
    let f_str = path.to_string_lossy().replace('\\', "/");
    let p_low = p_str.trim_end_matches('/').to_ascii_lowercase();
    let f_low = f_str.to_ascii_lowercase();
    if f_low.starts_with(&p_low) {
        let rest = &f_str[p_low.len()..];
        if rest.is_empty() {
            return Some(PathBuf::new());
        }
        if let Some(stripped) = rest.strip_prefix('/') {
            return Some(PathBuf::from(stripped));
        }
    }
    None
}
