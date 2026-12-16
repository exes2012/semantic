//! Generalized AST-based Rust item mover (`refactor(operation="move_items")`).
//!
//! Decomposed cleanly by single responsibility:
//! - `plan.rs`      — path/module resolution, visibility inference, private-helper analysis
//! - `conflicts.rs` — AST declaration, unrelated `use`, and trait-`impl` conflict checks
//! - `insert.rs`    — byte-exact insertion and destination/source `use` wiring
//! - `use_ast.rs`   — tree-sitter AST `use_declaration` flattening & rewriting
//! - `refs.rs`      — workspace-wide caller discovery and code/macro path rewriting
//! - `tx.rs`        — preview transaction & atomic apply/undo commit

mod conflicts;
pub(crate) mod insert;
pub(crate) mod plan;
pub(crate) mod refs;
mod tx;
pub(crate) mod use_ast;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::{get_arg_str, RustWorkspaceBackend};
use crate::extract_module::visibility::{
    min_visibility_for_caller, parse_visibility_arg, plan_and_promote_moved_items,
    ExternalCallerSource, TargetVisibility,
};
use crate::extract_module::{
    classify_relation, find_parent_mod_file, format_change_summary_note, is_valid_ident,
    parse_bool_opt, parse_line_ranges, parse_str_list, parse_top_level_rust_items,
    parse_top_level_rust_items_with_status, prune_unused_uses_in_src, remove_byte_spans,
    select_items, strip_top_level_uses, TopItem,
};
use crate::semantic_edit::insert_rust_mod_declaration;
use crate::uri::{is_inside_workspace, normalize_path, resolve_existing_file};
use crate::AgentResult;

use self::conflicts::check_destination_conflicts;
use self::insert::{
    add_source_back_imports, build_existing_destination_content, build_new_destination_content,
};
use self::plan::{
    check_external_module_visibility, find_nearest_cargo_dir, find_private_helper_dependencies,
    find_sibling_impl_warnings, infer_new_mod_is_pub, read_package_name_ident,
    rust_module_segments, same_path_ci,
};
use self::refs::{plan_workspace_reference_updates, WorkspaceRefPlan};
use self::tx::MoveOutcome;

struct MoveOptions {
    copy_imports: bool,
    re_export: bool,
    register_mod: bool,
    update_references: bool,
    explicit_visibility: Option<TargetVisibility>,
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

        let (top_items, src_has_parse_error) = parse_top_level_rust_items_with_status(&src_content);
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

        // Check destination conflicts before staging any edits.
        let dst_existing_opt = if dst_exists {
            let dst_existing = match tokio::fs::read_to_string(&dst_candidate).await {
                Ok(s) => s,
                Err(e) => {
                    return AgentResult::error(format!(
                        "Failed to read destination '{dst_rel}': {e}"
                    ))
                }
            };
            let dst_items = parse_top_level_rust_items(&dst_existing);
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
            Some(dst_existing)
        } else {
            None
        };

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

        let mut prepared: Vec<(PathBuf, String)> = Vec::new();
        let mut originals: Vec<(PathBuf, String)> = Vec::new();
        let mut created_files: Vec<PathBuf> = Vec::new();

        // Reserve slot 0 for destination so diff order stays predictable.
        prepared.push((dst_candidate.clone(), String::new()));

        let effective_new_mod_vis = if dst_exists {
            String::new()
        } else {
            let mut effective_vis = opts
                .explicit_visibility
                .map(|v| v.display_name().to_string())
                .unwrap_or_else(|| "pub".to_string());
            if opts.register_mod {
                if let Some(parent_mod) = find_parent_mod_file(&dst_candidate) {
                    if let Ok(parent_orig) = tokio::fs::read_to_string(&parent_mod).await {
                        let is_pub = infer_new_mod_is_pub(
                            &parent_mod,
                            &parent_orig,
                            opts.explicit_visibility.map(|v| v.display_name()),
                        );
                        effective_vis = if is_pub {
                            "pub".to_string()
                        } else {
                            String::new()
                        };
                        let parent_updated =
                            insert_rust_mod_declaration(&parent_orig, &dst_stem, is_pub);
                        if parent_updated != parent_orig {
                            originals.push((parent_mod.clone(), parent_orig));
                            prepared.push((parent_mod, parent_updated));
                        }
                    }
                }
            }
            effective_vis
        };

        // Plan workspace reference updates and verify external module visibility gate.
        let ref_plan = match self
            .plan_and_check_workspace_refs(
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
                &prepared,
            )
            .await
        {
            Ok(plan) => plan,
            Err(err) => return AgentResult::error(err),
        };

        // Strip moved spans FIRST so we inspect remaining code & workspace callers for visibility.
        let src_stripped = remove_byte_spans(&src_content, &selected, line_ending);
        let src_stripped_non_use = strip_top_level_uses(&src_stripped);

        let mut callers: Vec<ExternalCallerSource<'_>> = vec![ExternalCallerSource {
            non_use_code: &src_stripped_non_use,
            mod_segs: src_mod_segs.as_deref(),
            is_external_crate: false,
            is_direct_child_of_src: false,
        }];
        let mut rewritten_caller_bodies: Vec<(String, Option<Vec<String>>, bool)> = Vec::new();
        for rw in &ref_plan.rewrites {
            rewritten_caller_bodies.push((
                strip_top_level_uses(&rw.rewritten),
                rw.caller_mod_segs.clone(),
                rw.is_external,
            ));
        }
        for (body, mod_segs, is_ext) in &rewritten_caller_bodies {
            callers.push(ExternalCallerSource {
                non_use_code: body,
                mod_segs: mod_segs.as_deref(),
                is_external_crate: *is_ext,
                is_direct_child_of_src: false,
            });
        }

        let mut extra_min_needed = vec![TargetVisibility::Private; selected.len()];
        if opts.re_export {
            let src_parent_segs = src_mod_segs
                .as_deref()
                .filter(|sm| !sm.is_empty())
                .map(|sm| &sm[..sm.len() - 1]);
            for (i, it) in selected.iter().enumerate() {
                if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "use" | "macro_rules") {
                    continue;
                }
                if it.visibility == "pub" {
                    extra_min_needed[i] = TargetVisibility::Pub;
                } else if it.visibility.starts_with("pub(crate)") {
                    extra_min_needed[i] = TargetVisibility::PubCrate;
                } else if it.visibility.starts_with("pub(super)") {
                    extra_min_needed[i] = min_visibility_for_caller(
                        dst_mod_segs.as_deref(),
                        src_parent_segs,
                        false,
                        false,
                    );
                }
            }
        }

        let promo = plan_and_promote_moved_items(
            &src_content,
            &selected,
            dst_mod_segs.as_deref(),
            opts.explicit_visibility,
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

        let used_by_moved_bindings = if let Some(dst_existing) = dst_existing_opt {
            let (dst_updated, used_bindings) = build_existing_destination_content(
                &dst_existing,
                &src_content,
                src_has_parse_error,
                &top_items,
                &remaining_items,
                &selected,
                &promo.moved_blocks,
                &moved_name_set,
                src_mod_segs.as_deref(),
                dst_mod_segs.as_deref(),
                &dst_stem,
                crate_ident.as_deref(),
                opts.copy_imports,
            );
            originals.push((dst_candidate.clone(), dst_existing));
            prepared[0].1 = dst_updated;
            used_bindings
        } else {
            let (dst_content, used_bindings) = build_new_destination_content(
                &src_content,
                src_has_parse_error,
                &top_items,
                &remaining_items,
                &selected,
                &promo.moved_blocks,
                &moved_name_set,
                src_mod_segs.as_deref(),
                dst_mod_segs.as_deref(),
                &dst_stem,
                opts.copy_imports,
                line_ending,
            );
            created_files.push(dst_candidate.clone());
            prepared[0].1 = dst_content;
            used_bindings
        };

        let (src_pruned, removed_imports) =
            prune_unused_uses_in_src(&src_stripped, &used_by_moved_bindings, line_ending);
        let src_remaining = add_source_back_imports(
            &src_pruned,
            &selected,
            &promo.effective_visibilities,
            dst_mod_segs.as_deref(),
            opts.re_export,
            line_ending,
        );
        originals.push((src_path.clone(), src_content.clone()));
        prepared.push((src_path.clone(), src_remaining));

        warnings.extend(ref_plan.warnings);
        let mut updated_ref_files = Vec::new();
        for rw in ref_plan.rewrites {
            updated_ref_files.push(rw.rel_path);
            if let Some(idx) = prepared.iter().position(|(p, _)| same_path_ci(p, &rw.path)) {
                prepared[idx].1 = rw.rewritten;
            } else {
                originals.push((rw.path.clone(), rw.original));
                prepared.push((rw.path, rw.rewritten));
            }
        }

        let mut res = self
            .finalize_move_outcome(MoveOutcome {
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
                promoted_visibility: promo.promoted_entries.clone(),
            })
            .await;

        if res.status == "ok" {
            if let Some(Value::Object(ref mut map)) = res.data {
                map.insert("removedImports".to_string(), json!(removed_imports));
                if !promo.skipped_fields.is_empty() {
                    map.insert(
                        "skippedStructFields".to_string(),
                        json!(promo.skipped_fields),
                    );
                }
            }
            let note = format_change_summary_note(
                &promo.promoted_entries,
                &removed_imports,
                &promo.skipped_fields,
                None,
            );
            if !note.is_empty() {
                res.summary.push_str(&note);
            }
        }

        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn plan_and_check_workspace_refs(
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
        prepared: &[(PathBuf, String)],
    ) -> Result<WorkspaceRefPlan, String> {
        let (Some(sm), Some(dm)) = (src_mod_segs, dst_mod_segs) else {
            return Ok(WorkspaceRefPlan {
                rewrites: Vec::new(),
                warnings: Vec::new(),
            });
        };
        if !opts.update_references || moved_name_set.is_empty() || sm == dm {
            return Ok(WorkspaceRefPlan {
                rewrites: Vec::new(),
                warnings: Vec::new(),
            });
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

        Ok(ref_plan)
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
    let explicit_visibility = parse_visibility_arg(params)?;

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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::extract_module::visibility::{
        min_visibility_for_caller, resolve_target_visibility, TargetVisibility,
    };
    use crate::extract_module::{parse_top_level_rust_items, prune_unused_uses_in_src};

    use super::use_ast::collect_flat_use_entries_in_snippet;

    #[test]
    fn use_ast_self_binding_resolves_parent_segment() {
        let entries = collect_flat_use_entries_in_snippet("use symphonia::core::{self, probe::Hint};");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].binding_name(), "core");
        assert_eq!(entries[1].binding_name(), "Hint");
    }

    #[test]
    fn target_visibility_never_lowers_and_applies_explicit_to_private() {
        let (vis_pub, _) = resolve_target_visibility(
            "pub",
            TargetVisibility::PubSuper,
            Some(TargetVisibility::PubSuper),
            "f",
        );
        assert!(vis_pub.is_none(), "must never lower existing pub");

        let (vis_priv_explicit, _) = resolve_target_visibility(
            "",
            TargetVisibility::Private,
            Some(TargetVisibility::PubSuper),
            "g",
        );
        assert_eq!(vis_priv_explicit, Some(TargetVisibility::PubSuper));

        let (vis_priv_omitted, _) =
            resolve_target_visibility("", TargetVisibility::Private, None, "h");
        assert!(vis_priv_omitted.is_none());
    }

    #[test]
    fn min_visibility_handles_root_and_cross_branch_callers() {
        assert_eq!(
            min_visibility_for_caller(Some(&["math".into()]), Some(&[]), false, true),
            TargetVisibility::PubSuper
        );
        assert_eq!(
            min_visibility_for_caller(
                Some(&["b".into(), "y".into()]),
                Some(&["a".into(), "x".into()]),
                false,
                false
            ),
            TargetVisibility::PubCrate
        );
    }

    #[test]
    fn prune_grouped_use_keeps_pub_use_and_cfg_untouched() {
        let src = "\
use a::{X, Y};
pub use a::Z;
#[cfg(unix)]
use a::UnixOnly;

fn stay() {
    let _ = X;
}
";
        let mut used_by_moved = HashSet::new();
        used_by_moved.insert("Y".to_string());
        let (pruned, removed) = prune_unused_uses_in_src(src, &used_by_moved, "\n");
        assert!(pruned.contains("use a::X;") && !pruned.contains("use a::{X, Y};"));
        assert!(pruned.contains("pub use a::Z;"));
        assert!(pruned.contains("#[cfg(unix)]\nuse a::UnixOnly;"));
        assert_eq!(removed, vec!["a::Y".to_string()]);
        assert!(!parse_top_level_rust_items(&pruned).is_empty());
    }
}
