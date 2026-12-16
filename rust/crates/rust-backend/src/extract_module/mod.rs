//! AST-based Rust module extraction (`refactor(operation="extract_module")`).
//!
//! Decomposed by single responsibility:
//! - `mod.rs`        — orchestration, `mod` registration, re-exports, preview/apply/undo
//! - `parse.rs`      — tree-sitter parsing, selection, relation detection, comment-safe scanning
//! - `visibility.rs` — minimal/`explicit` visibility policy and item/struct-field promotion
//! - `imports.rs`    — used-only import extraction, path relocation, and unused `use` pruning

mod imports;
mod mod_reg;
mod parse;
mod struct_fields;
pub(crate) mod visibility;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::{get_arg_str, PendingTransaction, RustWorkspaceBackend};
use crate::move_items::plan::{
    find_nearest_cargo_dir, find_private_helper_dependencies, format_mod_path,
    read_package_name_ident, rust_module_segments, same_path_ci,
};
use crate::move_items::refs::plan_workspace_reference_updates;
use crate::semantic_edit::insert_rust_mod_declaration;
use crate::uri::{enumerate_workspace_files, is_inside_workspace, normalize_path, resolve_existing_file};
use crate::AgentResult;

pub(crate) use self::imports::{
    compute_src_back_import_lines, extract_needed_imports, prune_unused_uses_in_src,
};
pub(crate) use self::mod_reg::{format_change_summary_note, strip_top_level_uses};
use self::mod_reg::{
    format_reexport, insert_lines_after_uses, insert_macro_use_mod_decl,
    register_child_mod_and_reexports,
};
pub(crate) use self::parse::{
    classify_relation, find_parent_mod_file, is_valid_ident, parse_bool_opt, parse_line_ranges,
    parse_str_list, parse_top_level_rust_items, parse_top_level_rust_items_with_status,
    remove_byte_spans, select_items,
};
use self::visibility::{
    parse_visibility_arg, plan_and_promote_moved_items, ExternalCallerSource, TargetVisibility,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtractRelation {
    AutoSplitChild,
    DirectChild,
    Sibling,
}

impl ExtractRelation {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AutoSplitChild => "auto_split_child",
            Self::DirectChild => "child",
            Self::Sibling => "sibling",
        }
    }

    pub(crate) fn is_child(self) -> bool {
        matches!(self, Self::AutoSplitChild | Self::DirectChild)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct TopItem {
    pub(crate) kind: String,
    pub(crate) name: String,
    pub(crate) impl_target_type: Option<String>,
    pub(crate) visibility: String, // "", "pub", "pub(crate)", "pub(super)", ...
    pub(crate) is_cfg_test: bool,
    pub(crate) full_start_byte: usize,
    pub(crate) end_byte: usize,
    pub(crate) start_line: usize, // 1-based inclusive
    pub(crate) end_line: usize,   // 1-based inclusive
}

impl RustWorkspaceBackend {
    pub(crate) async fn refactor_extract_module(
        &self,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        if target.trim().is_empty() {
            return AgentResult::error("extract_module requires a source `.rs` file in `target`.");
        }
        let Some(src_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return AgentResult::error(format!("Source file not found for extract_module: '{target}'."));
        };
        if !src_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return AgentResult::error("extract_module only applies to `.rs` files.");
        }

        let Some(raw_to) = get_arg_str(params, "to")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return AgentResult::error(
                "extract_module requires arguments.to (destination `.rs` file path).",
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
            return AgentResult::error("extract_module destination `arguments.to` must end with `.rs`.");
        }
        let overwrite = parse_bool_opt(params, "overwrite").unwrap_or(false);
        if dst_candidate.exists() && !overwrite {
            return AgentResult::error(format!(
                "Destination '{}' already exists; choose a new path or pass overwrite=true.",
                self.relative_path(&dst_candidate)
            ));
        }

        let Some(dst_stem) = dst_candidate
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| is_valid_ident(s) && !matches!(*s, "mod" | "lib" | "main"))
            .map(ToString::to_string)
        else {
            return AgentResult::error(format!(
                "Destination '{}' must have a valid Rust module filename (not mod/lib/main).",
                self.relative_path(&dst_candidate)
            ));
        };

        let explicit_vis = match parse_visibility_arg(params) {
            Ok(v) => v,
            Err(err) => return AgentResult::error(err),
        };
        let wanted_items = parse_str_list(params, &["items", "symbols", "names"]);
        let wanted_ranges = match parse_line_ranges(params) {
            Ok(r) => r,
            Err(e) => return AgentResult::error(e),
        };
        if wanted_items.is_empty() && wanted_ranges.is_empty() {
            return AgentResult::error(
                "extract_module requires arguments.items (symbol names) and/or arguments.ranges (e.g. [\"40-120\"]).",
            );
        }

        let Ok(src_content) = tokio::fs::read_to_string(&src_path).await else {
            return AgentResult::error(format!(
                "Failed to read '{}'.",
                self.relative_path(&src_path)
            ));
        };
        let line_ending = if src_content.contains("\r\n") { "\r\n" } else { "\n" };

        let (top_items, src_has_parse_error) = parse_top_level_rust_items_with_status(&src_content);
        let selected_indices = match select_items(&top_items, &wanted_items, &wanted_ranges) {
            Ok(idxs) => idxs,
            Err(e) => return AgentResult::error(e),
        };
        if selected_indices.is_empty() {
            return AgentResult::error("No matching top-level Rust items found to extract.");
        }

        let relation = classify_relation(&src_path, &dst_candidate);
        let copy_imports = parse_bool_opt(params, "copyImports").unwrap_or(true);
        let re_export = parse_bool_opt(params, "reExport").unwrap_or(relation.is_child());
        let register_mod = parse_bool_opt(params, "registerMod").unwrap_or(true);
        let pub_mod = parse_bool_opt(params, "pubMod").unwrap_or_else(|| {
            if relation.is_child() {
                false
            } else {
                explicit_vis != Some(TargetVisibility::Private)
            }
        });
        let update_references = parse_bool_opt(params, "updateReferences").unwrap_or(!re_export);

        let selected: Vec<&TopItem> = selected_indices.iter().map(|&i| &top_items[i]).collect();
        let remaining_items: Vec<&TopItem> = top_items
            .iter()
            .enumerate()
            .filter(|(i, _)| !selected_indices.contains(i))
            .map(|(_, it)| it)
            .collect();

        let src_rel = self.relative_path(&src_path);
        let dst_rel = self.relative_path(&dst_candidate);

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

        // Collect warnings (relative includes on auto-split, sibling privacy, private helpers).
        let mut warnings: Vec<String> = Vec::new();
        if relation == ExtractRelation::AutoSplitChild {
            for needle in ["include_str!(", "include_bytes!(", "#[path ="] {
                if src_content.contains(needle) {
                    warnings.push(format!(
                        "Source contains `{needle}` — verify relative paths after auto-splitting into `mod.rs`."
                    ));
                }
            }
        }
        if relation == ExtractRelation::Sibling {
            let remaining_type_names: Vec<&str> = remaining_items
                .iter()
                .filter(|it| matches!(it.kind.as_str(), "struct" | "enum"))
                .map(|it| it.name.as_str())
                .collect();
            for it in &selected {
                if it.kind == "impl" {
                    if let Some(ref ty) = it.impl_target_type {
                        if remaining_type_names.iter().any(|&rt| rt == ty) {
                            warnings.push(format!(
                                "Sibling extract_module: '{dst_rel}' is a sibling of '{src_rel}', not a child module; moving `impl {ty}` into a sibling loses access to private fields of `{ty}`."
                            ));
                        }
                    }
                }
            }
            for dep in find_private_helper_dependencies(&src_content, &selected, &remaining_items) {
                warnings.push(format!(
                    "Moved item '{}' references private {} '{}' (line {}) remaining in '{src_rel}'; move '{}' together or widen its visibility (e.g. pub(crate)).",
                    dep.moved_item, dep.helper_kind, dep.helper_name, dep.helper_line, dep.helper_name
                ));
            }
        }

        // Remove extracted spans first so we can inspect remaining code and outside callers.
        let src_stripped = remove_byte_spans(&src_content, &selected, line_ending);
        let src_stripped_non_use = strip_top_level_uses(&src_stripped);

        let moved_symbol_names: Vec<String> = selected
            .iter()
            .filter(|it| !it.is_cfg_test && !matches!(it.kind.as_str(), "impl" | "use"))
            .map(|it| it.name.clone())
            .collect();
        let moved_name_set: HashSet<String> = moved_symbol_names.iter().cloned().collect();

        // Discover workspace callers when rewriting references (sibling or reExport=false).
        let ref_plan = if update_references && !re_export && !moved_name_set.is_empty() {
            if let (Some(sm), Some(dm)) = (src_mod_segs.as_deref(), dst_mod_segs.as_deref()) {
                Some(
                    plan_workspace_reference_updates(
                        &self.inner.workspace_root,
                        &crate_root,
                        crate_ident.as_deref(),
                        &src_path,
                        &dst_candidate,
                        sm,
                        dm,
                        &moved_symbol_names,
                        &moved_name_set,
                        &[],
                        |p| self.relative_path(p),
                    )
                    .await,
                )
            } else {
                None
            }
        } else {
            None
        };

        let mut callers: Vec<ExternalCallerSource<'_>> = vec![ExternalCallerSource {
            non_use_code: &src_stripped_non_use,
            mod_segs: src_mod_segs.as_deref(),
            is_external_crate: false,
            is_direct_child_of_src: relation.is_child(),
        }];
        let mut rewritten_caller_bodies: Vec<(String, Option<Vec<String>>, bool)> = Vec::new();
        if let Some(ref plan) = ref_plan {
            for rw in &plan.rewrites {
                rewritten_caller_bodies.push((
                    strip_top_level_uses(&rw.rewritten),
                    rw.caller_mod_segs.clone(),
                    rw.is_external,
                ));
            }
        }
        for (body, mod_segs, is_ext) in &rewritten_caller_bodies {
            callers.push(ExternalCallerSource {
                non_use_code: body,
                mod_segs: mod_segs.as_deref(),
                is_external_crate: *is_ext,
                is_direct_child_of_src: false,
            });
        }

        // Preserve external re-export requirements on child extraction when `pub` / `pub(crate)`
        // (or `pub(super)` with callers outside `src`) items are re-exported from parent.
        let mut extra_min_needed = vec![TargetVisibility::Private; selected.len()];
        if re_export && relation.is_child() {
            let has_super_items = src_mod_segs.as_deref().is_some_and(|sm| !sm.is_empty())
                && selected
                    .iter()
                    .any(|it| !it.is_cfg_test && it.visibility.starts_with("pub(super)"));
            let outside_src_texts: Vec<String> = if has_super_items {
                let sm = src_mod_segs.as_deref().unwrap_or(&[]);
                enumerate_workspace_files(&crate_root, &crate_root, &["rs"])
                    .into_iter()
                    .filter(|p| !same_path_ci(p, &src_path) && !same_path_ci(p, &dst_candidate))
                    .filter(|p| {
                        rust_module_segments(&crate_root, p)
                            .is_some_and(|cm| !(cm.len() >= sm.len() && cm[..sm.len()] == *sm))
                    })
                    .filter_map(|p| std::fs::read_to_string(p).ok())
                    .collect()
            } else {
                Vec::new()
            };
            for (i, it) in selected.iter().enumerate() {
                if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "use" | "macro_rules") {
                    continue;
                }
                if it.visibility == "pub" {
                    extra_min_needed[i] = TargetVisibility::Pub;
                } else if it.visibility.starts_with("pub(crate)")
                    || (it.visibility.starts_with("pub(super)")
                        && outside_src_texts
                            .iter()
                            .any(|txt| txt.contains(it.name.as_str())))
                {
                    extra_min_needed[i] = TargetVisibility::PubCrate;
                }
            }
        }

        let promo = plan_and_promote_moved_items(
            &src_content,
            &selected,
            dst_mod_segs.as_deref(),
            explicit_vis,
            &callers,
            &extra_min_needed,
        );
        warnings.extend(promo.warnings);
        if !promo.skipped_fields.is_empty() {
            warnings.push(format!(
                "Skipped visibility promotion on accessed struct field(s) [{}].",
                promo.skipped_fields.join(", ")
            ));
        }

        // Determine macro_rules! placement requirements.
        let extracted_has_macro = selected.iter().any(|it| it.kind == "macro_rules");
        let remaining_macros: Vec<&TopItem> = remaining_items
            .iter()
            .copied()
            .filter(|it| it.kind == "macro_rules")
            .collect();
        let extracted_uses_parent_macro = !extracted_has_macro
            && remaining_macros.iter().any(|m| {
                let call = format!("{}!", m.name);
                promo.moved_blocks.iter().any(|blk| blk.contains(&call))
            });

        // Build needed imports for destination and prune now-unused imports in source.
        let mut dst_content = String::new();
        let mut import_fallback: Option<String> = None;
        let mut used_by_moved_bindings = HashSet::new();

        if copy_imports {
            let import_plan = extract_needed_imports(
                &src_content,
                src_has_parse_error,
                &top_items,
                &remaining_items,
                &selected,
                &promo.moved_blocks,
                &moved_name_set,
                src_mod_segs.as_deref(),
                dst_mod_segs.as_deref(),
                Some(&dst_stem),
                relation.is_child(),
                &HashSet::new(),
                line_ending,
            );
            used_by_moved_bindings = import_plan.used_by_moved_bindings;
            if let Some(reason) = import_plan.fallback_reason {
                warnings.push(reason.clone());
                import_fallback = Some(reason);
                dst_content.push_str("use super::*;");
                dst_content.push_str(line_ending);
                dst_content.push_str(line_ending);
            } else if !import_plan.use_lines.is_empty() {
                dst_content.push_str(&import_plan.use_lines.join(line_ending));
                dst_content.push_str(line_ending);
                dst_content.push_str(line_ending);
            }
        }
        let sep = format!("{line_ending}{line_ending}");
        dst_content.push_str(&promo.moved_blocks.join(&sep));
        dst_content.push_str(line_ending);

        let (mut src_remaining, removed_imports) =
            prune_unused_uses_in_src(&src_stripped, &used_by_moved_bindings, line_ending);

        // Build optional re-exports and needed source back-imports.
        let mut reexport_lines: Vec<String> = Vec::new();
        let mut already_exported: HashSet<String> = HashSet::new();
        let back_prefix = if relation.is_child() {
            dst_stem.clone()
        } else if let Some(ref dm) = dst_mod_segs {
            if let Some(ref sm) = src_mod_segs {
                if !sm.is_empty()
                    && sm.len() == dm.len()
                    && sm[..sm.len() - 1] == dm[..dm.len() - 1]
                {
                    format!("super::{dst_stem}")
                } else {
                    format_mod_path(dm)
                }
            } else {
                format_mod_path(dm)
            }
        } else {
            dst_stem.clone()
        };

        if re_export {
            let mut pub_names: Vec<&str> = Vec::new();
            let mut pub_crate_names: Vec<&str> = Vec::new();
            let mut pub_super_names: Vec<&str> = Vec::new();
            for (it, eff_vis) in selected.iter().zip(promo.effective_visibilities.iter()) {
                if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "macro_rules" | "use") {
                    continue;
                }
                if it.visibility == "pub" {
                    pub_names.push(&it.name);
                    already_exported.insert(it.name.clone());
                } else if it.visibility.starts_with("pub(crate)") {
                    pub_crate_names.push(&it.name);
                    already_exported.insert(it.name.clone());
                } else if it.visibility.starts_with("pub(super)")
                    && (eff_vis == "pub" || eff_vis.starts_with("pub(crate)"))
                {
                    pub_super_names.push(&it.name);
                    already_exported.insert(it.name.clone());
                }
            }
            if !pub_names.is_empty() {
                reexport_lines.push(format_reexport("pub use", &back_prefix, &pub_names));
            }
            if !pub_crate_names.is_empty() {
                reexport_lines.push(format_reexport(
                    "pub(crate) use",
                    &back_prefix,
                    &pub_crate_names,
                ));
            }
            if !pub_super_names.is_empty() {
                reexport_lines.push(format_reexport(
                    "pub(super) use",
                    &back_prefix,
                    &pub_super_names,
                ));
            }
        }

        let back_import_lines = compute_src_back_import_lines(
            &src_remaining,
            &selected,
            &back_prefix,
            re_export,
            &already_exported,
            line_ending,
        );

        let mut prepared: Vec<(PathBuf, String)> = Vec::new();
        let mut originals: Vec<(PathBuf, String)> = Vec::new();
        let mut created_files: Vec<PathBuf> = Vec::new();
        let mut files_to_delete: Vec<PathBuf> = Vec::new();

        match relation {
            ExtractRelation::AutoSplitChild => {
                let stem = src_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                let mod_rs = src_path
                    .parent()
                    .unwrap_or(&self.inner.workspace_root)
                    .join(stem)
                    .join("mod.rs");
                if mod_rs.exists() {
                    return AgentResult::error(format!(
                        "Auto-split target '{}' already exists.",
                        self.relative_path(&mod_rs)
                    ));
                }
                let mut follow_lines = reexport_lines;
                follow_lines.extend(back_import_lines);
                if register_mod {
                    src_remaining = register_child_mod_and_reexports(
                        &src_remaining,
                        &dst_stem,
                        pub_mod,
                        extracted_has_macro,
                        extracted_uses_parent_macro,
                        &follow_lines,
                        line_ending,
                    );
                } else if !follow_lines.is_empty() {
                    src_remaining =
                        insert_lines_after_uses(&src_remaining, &follow_lines, line_ending);
                }
                originals.push((src_path.clone(), src_content.clone()));
                prepared.push((mod_rs.clone(), src_remaining));
                prepared.push((dst_candidate.clone(), dst_content));
                created_files.push(mod_rs);
                created_files.push(dst_candidate.clone());
                files_to_delete.push(src_path.clone());
            }
            ExtractRelation::DirectChild => {
                let mut follow_lines = reexport_lines;
                follow_lines.extend(back_import_lines);
                if register_mod {
                    src_remaining = register_child_mod_and_reexports(
                        &src_remaining,
                        &dst_stem,
                        pub_mod,
                        extracted_has_macro,
                        extracted_uses_parent_macro,
                        &follow_lines,
                        line_ending,
                    );
                } else if !follow_lines.is_empty() {
                    src_remaining =
                        insert_lines_after_uses(&src_remaining, &follow_lines, line_ending);
                }
                originals.push((src_path.clone(), src_content.clone()));
                prepared.push((src_path.clone(), src_remaining));
                prepared.push((dst_candidate.clone(), dst_content));
                if !dst_candidate.exists() {
                    created_files.push(dst_candidate.clone());
                } else {
                    match tokio::fs::read_to_string(&dst_candidate).await {
                        Ok(prev) => originals.push((dst_candidate.clone(), prev)),
                        Err(e) => {
                            return AgentResult::error(format!(
                                "Failed to read existing destination '{}': {e}",
                                dst_rel
                            ));
                        }
                    }
                }
            }
            ExtractRelation::Sibling => {
                let mut follow_lines = reexport_lines;
                follow_lines.extend(back_import_lines);
                if !follow_lines.is_empty() {
                    src_remaining =
                        insert_lines_after_uses(&src_remaining, &follow_lines, line_ending);
                }
                originals.push((src_path.clone(), src_content.clone()));
                prepared.push((src_path.clone(), src_remaining));
                prepared.push((dst_candidate.clone(), dst_content));
                if !dst_candidate.exists() {
                    created_files.push(dst_candidate.clone());
                } else {
                    match tokio::fs::read_to_string(&dst_candidate).await {
                        Ok(prev) => originals.push((dst_candidate.clone(), prev)),
                        Err(e) => {
                            return AgentResult::error(format!(
                                "Failed to read existing destination '{}': {e}",
                                dst_rel
                            ));
                        }
                    }
                }
                if register_mod {
                    if let Some(parent_mod_file) = find_parent_mod_file(&dst_candidate) {
                        if parent_mod_file != src_path {
                            if let Ok(parent_orig) = tokio::fs::read_to_string(&parent_mod_file).await {
                                let updated_parent = if extracted_has_macro {
                                    insert_macro_use_mod_decl(&parent_orig, &dst_stem, pub_mod)
                                } else {
                                    insert_rust_mod_declaration(&parent_orig, &dst_stem, pub_mod)
                                };
                                if updated_parent != parent_orig {
                                    originals.push((parent_mod_file.clone(), parent_orig));
                                    prepared.push((parent_mod_file, updated_parent));
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut updated_ref_files: Vec<String> = Vec::new();
        if let Some(plan) = ref_plan {
            warnings.extend(plan.warnings);
            for rw in plan.rewrites {
                updated_ref_files.push(rw.rel_path);
                if let Some(idx) = prepared.iter().position(|(p, _)| same_path_ci(p, &rw.path)) {
                    prepared[idx].1 = rw.rewritten;
                } else {
                    originals.push((rw.path.clone(), rw.original));
                    prepared.push((rw.path, rw.rewritten));
                }
            }
        }

        let diffs = self.build_compact_diffs(&originals, &prepared);
        let extracted_names: Vec<String> = selected.iter().map(|it| it.name.clone()).collect();
        let label = format!(
            "extract_module {} item(s) '{src_rel}' -> '{dst_rel}'",
            selected.len()
        );
        let rel_files: Vec<String> = prepared
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();
        let promo_json: Vec<Value> = promo
            .promoted_entries
            .iter()
            .map(|(item, vis)| json!({ "item": item, "visibility": vis }))
            .collect();
        let details_note = format_change_summary_note(
            &promo.promoted_entries,
            &removed_imports,
            &promo.skipped_fields,
            import_fallback.as_deref(),
        );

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
            let mut data = build_extract_response_data(
                "preview",
                &src_rel,
                &dst_rel,
                relation,
                &extracted_names,
                selected.len(),
                &rel_files,
                &diffs,
                &promo_json,
                &removed_imports,
                &warnings,
                &updated_ref_files,
                &promo.skipped_fields,
                import_fallback.as_deref(),
            );
            data["transaction"] = json!(tx_id);
            return AgentResult::ok(
                format!("Preview {label} (no files written).{details_note}"),
                data,
            )
            .with_next(vec![format!(
                "refactor(operation=\"commit\", target=\"{tx_id}\") to apply"
            )]);
        }

        let client = self.current_lsp();
        if let Err(err) = self
            .write_files_and_deletes_atomically(
                &prepared,
                &originals,
                &files_to_delete,
                client.as_ref(),
            )
            .await
        {
            return AgentResult::error(format!("Failed to write files for extract_module: {err}"));
        }

        let undo_id = self.store_undo_with_created(label.clone(), originals, created_files);
        let warn_note = if warnings.is_empty() {
            String::new()
        } else {
            format!(" Warning: {}", warnings.join(" "))
        };
        let mut data = build_extract_response_data(
            "applied",
            &src_rel,
            &dst_rel,
            relation,
            &extracted_names,
            selected.len(),
            &rel_files,
            &diffs,
            &promo_json,
            &removed_imports,
            &warnings,
            &updated_ref_files,
            &promo.skipped_fields,
            import_fallback.as_deref(),
        );
        data["undoId"] = json!(undo_id);
        AgentResult::ok(
            format!("Applied {label}.{details_note}{warn_note}"),
            data,
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }
}

#[allow(clippy::too_many_arguments)]
fn build_extract_response_data(
    mode: &str,
    src_rel: &str,
    dst_rel: &str,
    relation: ExtractRelation,
    extracted_names: &[String],
    extracted_count: usize,
    rel_files: &[String],
    diffs: &[Value],
    promo_json: &[Value],
    removed_imports: &[String],
    warnings: &[String],
    updated_ref_files: &[String],
    skipped_fields: &[String],
    import_fallback: Option<&str>,
) -> Value {
    let mut data = json!({
        "mode": mode,
        "from": src_rel,
        "to": dst_rel,
        "relation": relation.as_str(),
        "extractedItems": extracted_names,
        "extractedCount": extracted_count,
        "files": rel_files,
        "diffs": diffs,
        "promotedVisibility": promo_json,
        "removedImports": removed_imports,
        "warnings": warnings,
    });
    if !updated_ref_files.is_empty() {
        data["updatedReferenceFiles"] = json!(updated_ref_files);
    }
    if !skipped_fields.is_empty() {
        data["skippedStructFields"] = json!(skipped_fields);
    }
    if let Some(fb) = import_fallback {
        data["importFallback"] = json!("use super::*;");
        data["importFallbackReason"] = json!(fb);
    }
    data
}
