//! Generalized AST-based Rust item mover (`refactor(operation="move_items")`).
//!
//! Decomposed cleanly by single responsibility:
//! - `plan.rs`      — path/module resolution, visibility inference, private-helper analysis
//! - `conflicts.rs` — AST declaration, unrelated `use`, and trait-`impl` conflict checks
//! - `insert.rs`    — byte-exact insertion, minimal visibility promotion, used-only `use` copying/pruning
//! - `use_ast.rs`   — tree-sitter AST `use_declaration` flattening & rewriting
//! - `refs.rs`      — workspace-wide caller discovery and code/macro path rewriting
//! - `tx.rs`        — preview transaction & atomic apply/undo commit

mod conflicts;
mod insert;
mod plan;
mod refs;
mod tx;
mod use_ast;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::backend::{get_arg_str, RustWorkspaceBackend};
use crate::extract_module::{
    classify_relation, find_parent_mod_file, is_valid_ident, parse_bool_opt, parse_line_ranges,
    parse_str_list, parse_top_level_rust_items, remove_byte_spans, select_items, TopItem,
};
use crate::semantic_edit::insert_rust_mod_declaration;
use crate::uri::{is_inside_workspace, normalize_path, resolve_existing_file};
use crate::AgentResult;

use self::conflicts::check_destination_conflicts;
use self::insert::{
    add_source_back_imports, build_existing_destination_content, build_new_destination_content,
    promote_item_visibility, prune_unused_copied_uses_in_src,
};
use self::plan::{
    check_external_module_visibility, contains_whole_word_ident, find_nearest_cargo_dir,
    find_private_helper_dependencies, find_sibling_impl_warnings, infer_new_mod_is_pub,
    minimal_cross_module_visibility, read_package_name_ident, rust_module_segments, same_path_ci,
};
use self::refs::plan_workspace_reference_updates;
use self::tx::MoveOutcome;

struct MoveOptions {
    copy_imports: bool,
    re_export: bool,
    register_mod: bool,
    update_references: bool,
    explicit_visibility: Option<String>,
    wanted_items: Vec<String>,
    wanted_ranges: Vec<(usize, usize)>,
}

impl RustWorkspaceBackend {
    pub(crate) async fn refactor_move_items(
        &self,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        let (src_path, dst_candidate) = match self.validate_move_paths(target, params) {
            Ok(pair) => pair,
            Err(err) => return AgentResult::error(err),
        };

        let dst_exists = dst_candidate.exists();
        if !dst_exists && classify_relation(&src_path, &dst_candidate).is_child() {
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

        let opts = match parse_move_options(params, dst_exists) {
            Ok(o) => o,
            Err(err) => return AgentResult::error(err),
        };

        let src_content = match tokio::fs::read_to_string(&src_path).await {
            Ok(s) => s,
            Err(e) => return AgentResult::error(format!("Failed to read '{target}': {e}")),
        };
        let line_ending = if src_content.contains("\r\n") { "\r\n" } else { "\n" };

        let top_items = parse_top_level_rust_items(&src_content);
        if top_items.is_empty() {
            return AgentResult::error(format!(
                "No top-level Rust items parsed in '{}'.",
                self.relative_path(&src_path)
            ));
        }
        let selected_indices =
            match select_items(&top_items, &opts.wanted_items, &opts.wanted_ranges) {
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

        let moved_symbol_names: Vec<String> = selected
            .iter()
            .filter(|it| !it.is_cfg_test && !matches!(it.kind.as_str(), "impl" | "use"))
            .map(|it| it.name.clone())
            .collect();
        let moved_name_set: HashSet<String> = moved_symbol_names.iter().cloned().collect();

        let mut warnings =
            find_sibling_impl_warnings(&selected, &remaining_items, &src_rel, &dst_rel);
        let private_deps = find_private_helper_dependencies(&src_content, &selected, &remaining_items);
        for dep in &private_deps {
            warnings.push(format!(
                "Moved item '{}' references private {} '{}' (line {}) remaining in '{}'; move '{}' together or widen its visibility (e.g. pub(crate)).",
                dep.moved_item, dep.helper_kind, dep.helper_name, dep.helper_line, src_rel, dep.helper_name
            ));
        }

        // Compute stripped source FIRST so we can detect private moved items still called by source
        // and promote them automatically to minimal cross-module visibility (`pub(super)` / `pub(crate)`).
        let src_stripped = remove_byte_spans(&src_content, &selected, line_ending);
        let promo_vis = minimal_cross_module_visibility(
            src_mod_segs.as_deref(),
            dst_mod_segs.as_deref(),
        );
        let mut promoted_visibility: Vec<(String, String)> = Vec::new();
        let moved_blocks: Vec<String> = selected
            .iter()
            .map(|it| {
                let raw = &src_content[it.full_start_byte..it.end_byte];
                let is_promotable_kind = matches!(
                    it.kind.as_str(),
                    "fn" | "struct" | "enum" | "trait" | "type" | "const" | "static"
                );
                if !it.is_cfg_test
                    && it.visibility.is_empty()
                    && is_promotable_kind
                    && contains_whole_word_ident(&src_stripped, &it.name)
                {
                    let promoted = promote_item_visibility(raw, promo_vis);
                    if promoted != raw {
                        promoted_visibility.push((it.name.clone(), promo_vis.to_string()));
                    }
                    promoted
                } else {
                    raw.to_string()
                }
            })
            .collect();

        let mut prepared: Vec<(PathBuf, String)> = Vec::new();
        let mut originals: Vec<(PathBuf, String)> = Vec::new();
        let mut created_files: Vec<PathBuf> = Vec::new();

        let (copied_bindings, effective_new_mod_vis) = match self
            .stage_destination(
                &dst_candidate,
                &dst_rel,
                &dst_stem,
                dst_exists,
                &src_content,
                &top_items,
                &selected,
                &moved_blocks,
                &moved_name_set,
                src_mod_segs.as_deref(),
                dst_mod_segs.as_deref(),
                crate_ident.as_deref(),
                &opts,
                line_ending,
                &mut prepared,
                &mut originals,
                &mut created_files,
            )
            .await
        {
            Ok(res) => res,
            Err(err) => return AgentResult::error(err),
        };

        let src_pruned = prune_unused_copied_uses_in_src(&src_stripped, &copied_bindings, line_ending);
        let src_remaining = add_source_back_imports(
            &src_pruned,
            &selected,
            &moved_symbol_names,
            dst_mod_segs.as_deref(),
            opts.re_export,
            line_ending,
        );
        originals.push((src_path.clone(), src_content.clone()));
        prepared.push((src_path.clone(), src_remaining));

        let updated_ref_files = match self
            .apply_workspace_reference_updates(
                &crate_root,
                crate_ident.as_deref(),
                &src_path,
                &src_rel,
                &dst_candidate,
                &dst_rel,
                dst_exists,
                src_mod_segs.as_deref(),
                dst_mod_segs.as_deref(),
                &moved_symbol_names,
                &moved_name_set,
                &opts,
                &effective_new_mod_vis,
                &mut prepared,
                &mut originals,
                &mut warnings,
            )
            .await
        {
            Ok(files) => files,
            Err(err) => return AgentResult::error(err),
        };

        self.finalize_move_outcome(MoveOutcome {
            mode: mode.to_string(),
            src_rel,
            dst_rel,
            dst_exists,
            moved_names: MoveOutcome::format_moved_names(&selected),
            moved_count: selected.len(),
            prepared,
            originals,
            created_files,
            updated_ref_files,
            warnings,
            private_deps,
            promoted_visibility,
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn stage_destination(
        &self,
        dst_candidate: &Path,
        dst_rel: &str,
        dst_stem: &str,
        dst_exists: bool,
        src_content: &str,
        top_items: &[TopItem],
        selected: &[&TopItem],
        moved_blocks: &[String],
        moved_name_set: &HashSet<String>,
        src_mod_segs: Option<&[String]>,
        dst_mod_segs: Option<&[String]>,
        crate_ident: Option<&str>,
        opts: &MoveOptions,
        line_ending: &str,
        prepared: &mut Vec<(PathBuf, String)>,
        originals: &mut Vec<(PathBuf, String)>,
        created_files: &mut Vec<PathBuf>,
    ) -> Result<(HashSet<String>, String), String> {
        if dst_exists {
            let dst_existing = tokio::fs::read_to_string(dst_candidate)
                .await
                .map_err(|e| format!("Failed to read destination '{dst_rel}': {e}"))?;
            let dst_items = parse_top_level_rust_items(&dst_existing);
            let conflicts = check_destination_conflicts(
                &dst_existing,
                &dst_items,
                selected,
                src_content,
                src_mod_segs,
                dst_rel,
            );
            if !conflicts.is_empty() {
                return Err(format!(
                    "Name conflict(s) in destination '{dst_rel}' (no files modified):\n  - {}",
                    conflicts.join("\n  - ")
                ));
            }
            let (dst_updated, copied_bindings) = build_existing_destination_content(
                &dst_existing,
                src_content,
                top_items,
                moved_blocks,
                moved_name_set,
                src_mod_segs,
                dst_mod_segs,
                crate_ident,
                opts.copy_imports,
            );
            originals.push((dst_candidate.to_path_buf(), dst_existing));
            prepared.push((dst_candidate.to_path_buf(), dst_updated));
            return Ok((copied_bindings, String::new()));
        }

        let (dst_content, copied_bindings) = build_new_destination_content(
            src_content,
            top_items,
            moved_blocks,
            moved_name_set,
            dst_mod_segs,
            opts.copy_imports,
            line_ending,
        );
        created_files.push(dst_candidate.to_path_buf());
        prepared.push((dst_candidate.to_path_buf(), dst_content));

        let mut effective_vis = opts
            .explicit_visibility
            .clone()
            .unwrap_or_else(|| "pub".to_string());
        if opts.register_mod {
            if let Some(parent_mod) = find_parent_mod_file(dst_candidate) {
                if let Ok(parent_orig) = tokio::fs::read_to_string(&parent_mod).await {
                    let is_pub = infer_new_mod_is_pub(
                        &parent_mod,
                        &parent_orig,
                        opts.explicit_visibility.as_deref(),
                    );
                    effective_vis = if is_pub {
                        "pub".to_string()
                    } else {
                        String::new()
                    };
                    let parent_updated =
                        insert_rust_mod_declaration(&parent_orig, dst_stem, is_pub);
                    if parent_updated != parent_orig {
                        originals.push((parent_mod.clone(), parent_orig));
                        prepared.push((parent_mod, parent_updated));
                    }
                }
            }
        }
        Ok((copied_bindings, effective_vis))
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_workspace_reference_updates(
        &self,
        crate_root: &Path,
        crate_ident: Option<&str>,
        src_path: &Path,
        src_rel: &str,
        dst_candidate: &Path,
        dst_rel: &str,
        dst_exists: bool,
        src_mod_segs: Option<&[String]>,
        dst_mod_segs: Option<&[String]>,
        moved_symbol_names: &[String],
        moved_name_set: &HashSet<String>,
        opts: &MoveOptions,
        effective_new_mod_vis: &str,
        prepared: &mut Vec<(PathBuf, String)>,
        originals: &mut Vec<(PathBuf, String)>,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<String>, String> {
        let mut updated_ref_files = Vec::new();
        let (Some(sm), Some(dm)) = (src_mod_segs, dst_mod_segs) else {
            return Ok(updated_ref_files);
        };
        if !opts.update_references || moved_name_set.is_empty() || sm == dm {
            return Ok(updated_ref_files);
        }

        let ref_plan = plan_workspace_reference_updates(
            &self.inner.workspace_root,
            crate_root,
            crate_ident,
            src_path,
            dst_candidate,
            sm,
            dm,
            moved_symbol_names,
            moved_name_set,
            prepared,
            |p| self.relative_path(p),
        )
        .await;

        let external_files: Vec<String> = ref_plan
            .rewrites
            .iter()
            .filter(|r| r.is_external)
            .map(|r| r.rel_path.clone())
            .collect();

        if !external_files.is_empty() {
            if let Err((blocked_seg, decl_file)) = check_external_module_visibility(
                crate_root,
                &self.inner.workspace_root,
                dm,
                dst_exists,
                opts.register_mod,
                effective_new_mod_vis,
            ) {
                return Err(format!(
                    "Cannot rewrite external caller(s) [{}] to destination '{}': module '{}' declared in '{}' is not `pub` (inaccessible outside crate '{}'). Make '{}' `pub mod` or pass arguments.reExport=true to keep a `pub use` re-export at '{}'.",
                    external_files.join(", "),
                    dst_rel,
                    blocked_seg,
                    decl_file,
                    crate_ident.unwrap_or("crate"),
                    blocked_seg,
                    src_rel,
                ));
            }
        }

        warnings.extend(ref_plan.warnings);
        for rw in ref_plan.rewrites {
            updated_ref_files.push(rw.rel_path);
            if let Some(idx) = prepared.iter().position(|(p, _)| same_path_ci(p, &rw.path)) {
                prepared[idx].1 = rw.rewritten;
            } else {
                originals.push((rw.path.clone(), rw.original));
                prepared.push((rw.path, rw.rewritten));
            }
        }
        Ok(updated_ref_files)
    }

    fn validate_move_paths(&self, target: &str, params: &Value) -> Result<(PathBuf, PathBuf), String> {
        if target.trim().is_empty() {
            return Err("move_items requires a source `.rs` file in `target`.".to_string());
        }
        let Some(src_path) = resolve_existing_file(&self.inner.workspace_root, target) else {
            return Err(format!("Source file not found for move_items: '{target}'."));
        };
        if !src_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return Err("move_items only applies to `.rs` files.".to_string());
        }
        let Some(raw_to) = get_arg_str(params, "to")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Err(
                "move_items requires arguments.to (destination `.rs` file path).".to_string(),
            );
        };
        let normalized_to = raw_to.replace('\\', "/");
        let p = Path::new(&normalized_to);
        let dst_candidate = if p.is_absolute() {
            normalize_path(p)
        } else {
            normalize_path(&self.inner.workspace_root.join(p))
        };
        if !is_inside_workspace(&self.inner.workspace_root, &dst_candidate) {
            return Err(format!("Destination '{raw_to}' is outside the workspace."));
        }
        if !dst_candidate
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return Err("move_items destination `arguments.to` must end with `.rs`.".to_string());
        }
        if same_path_ci(&src_path, &dst_candidate) {
            return Err("move_items source and destination refer to the same file.".to_string());
        }
        Ok((src_path, dst_candidate))
    }
}

fn parse_move_options(params: &Value, dst_exists: bool) -> Result<MoveOptions, String> {
    let wanted_items = parse_str_list(params, &["items", "symbols", "names"]);
    let wanted_ranges = parse_line_ranges(params)?;
    if wanted_items.is_empty() && wanted_ranges.is_empty() {
        return Err(
            "move_items requires arguments.items (symbol names) and/or arguments.ranges (e.g. [\"120-210\"])."
                .to_string(),
        );
    }
    let copy_imports = parse_bool_opt(params, "copyImports").unwrap_or(true);
    let re_export = parse_bool_opt(params, "reExport").unwrap_or(false);
    let register_mod = parse_bool_opt(params, "registerMod").unwrap_or(!dst_exists);
    let update_references = parse_bool_opt(params, "updateReferences").unwrap_or(!re_export);
    let explicit_visibility = get_arg_str(params, "visibility")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    Ok(MoveOptions {
        copy_imports,
        re_export,
        register_mod,
        update_references,
        explicit_visibility,
        wanted_items,
        wanted_ranges,
    })
}
