//! AST-based Rust module extraction (`refactor(operation="extract_module")`).
//!
//! Moves selected top-level Rust items (by name or line range) byte-for-byte into a target
//! submodule without forcing the caller to re-emit unchanged source lines. Supports:
//! - Automatic `foo.rs` -> `foo/mod.rs` conversion when extracting into `foo/<child>.rs`;
//! - Leading attributes (`#[derive]`, `#[cfg]`, `#[allow]`) and `///` doc comments preserved byte-for-byte;
//! - `#[cfg(test)] mod tests` extraction;
//! - `macro_rules!` textual visibility ordering (both extracting a macro with `#[macro_use]`
//!   and placing `mod child;` after remaining parent macros);
//! - Child vs sibling relation detection with explicit privacy warnings for sibling `impl` moves;
//! - Preview isolation (`mode="preview"`) and full atomic `undo`.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::{get_arg_str, PendingTransaction, RustWorkspaceBackend};
use crate::semantic_edit::insert_rust_mod_declaration;
use crate::uri::{is_inside_workspace, normalize_path, resolve_existing_file};
use crate::AgentResult;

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

        let wanted_items = parse_str_list(params, &["items", "symbols"]);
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

        let top_items = parse_top_level_rust_items(&src_content);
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
        let pub_mod = parse_bool_opt(params, "pubMod").unwrap_or(!relation.is_child());

        let selected: Vec<&TopItem> = selected_indices.iter().map(|&i| &top_items[i]).collect();
        let remaining_items: Vec<&TopItem> = top_items
            .iter()
            .enumerate()
            .filter(|(i, _)| !selected_indices.contains(i))
            .map(|(_, it)| it)
            .collect();

        // Collect warnings (sibling privacy, relative includes on auto-split, etc.).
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
                                "Sibling extract_module: '{}' is a sibling of '{}', not a child module; moving `impl {ty}` into a sibling loses access to private fields of `{ty}`.",
                                self.relative_path(&dst_candidate),
                                self.relative_path(&src_path),
                            ));
                        }
                    }
                }
            }
        }

        // Build extracted destination file content preserving every selected block byte-for-byte.
        let mut extracted_blocks: Vec<&str> = Vec::with_capacity(selected.len());
        for it in &selected {
            extracted_blocks.push(&src_content[it.full_start_byte..it.end_byte]);
        }

        let mut dst_content = String::new();
        if copy_imports {
            if relation.is_child() {
                dst_content.push_str("use super::*;");
                dst_content.push_str(line_ending);
                dst_content.push_str(line_ending);
            } else {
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
        }
        let sep = format!("{line_ending}{line_ending}");
        dst_content.push_str(&extracted_blocks.join(&sep));
        dst_content.push_str(line_ending);

        // Remove extracted byte ranges from source content cleanly.
        let mut src_remaining = remove_byte_spans(&src_content, &selected, line_ending);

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
                extracted_blocks.iter().any(|blk| blk.contains(&call))
            });

        // Build optional re-export statements for child extraction.
        let mut reexport_lines: Vec<String> = Vec::new();
        if re_export && relation.is_child() {
            let mut pub_names: Vec<&str> = Vec::new();
            let mut pub_crate_names: Vec<&str> = Vec::new();
            let mut pub_super_names: Vec<&str> = Vec::new();
            for it in &selected {
                if it.is_cfg_test || matches!(it.kind.as_str(), "impl" | "macro_rules" | "use") {
                    continue;
                }
                if it.visibility == "pub" {
                    pub_names.push(&it.name);
                } else if it.visibility.starts_with("pub(crate)") {
                    pub_crate_names.push(&it.name);
                } else if it.visibility.starts_with("pub(super)") {
                    pub_super_names.push(&it.name);
                }
            }
            if !pub_names.is_empty() {
                reexport_lines.push(format_reexport("pub use", &dst_stem, &pub_names));
            }
            if !pub_crate_names.is_empty() {
                reexport_lines.push(format_reexport("pub(crate) use", &dst_stem, &pub_crate_names));
            }
            if !pub_super_names.is_empty() {
                reexport_lines.push(format_reexport("use", &dst_stem, &pub_super_names));
            }
        }

        // Prepare file writes, originals, created files, and deletions.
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
                if register_mod {
                    src_remaining = register_child_mod_and_reexports(
                        &src_remaining,
                        &dst_stem,
                        pub_mod,
                        extracted_has_macro,
                        extracted_uses_parent_macro,
                        &reexport_lines,
                        line_ending,
                    );
                }
                originals.push((src_path.clone(), src_content.clone()));
                prepared.push((mod_rs.clone(), src_remaining));
                prepared.push((dst_candidate.clone(), dst_content));
                created_files.push(mod_rs);
                created_files.push(dst_candidate.clone());
                files_to_delete.push(src_path.clone());
            }
            ExtractRelation::DirectChild => {
                if register_mod {
                    src_remaining = register_child_mod_and_reexports(
                        &src_remaining,
                        &dst_stem,
                        pub_mod,
                        extracted_has_macro,
                        extracted_uses_parent_macro,
                        &reexport_lines,
                        line_ending,
                    );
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
                                self.relative_path(&dst_candidate)
                            ));
                        }
                    }
                }
            }
            ExtractRelation::Sibling => {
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
                                self.relative_path(&dst_candidate)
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

        let src_rel = self.relative_path(&src_path);
        let dst_rel = self.relative_path(&dst_candidate);
        let extracted_names: Vec<String> = selected.iter().map(|it| it.name.clone()).collect();
        let label = format!(
            "extract_module {} item(s) '{src_rel}' -> '{dst_rel}'",
            selected.len()
        );
        let rel_files: Vec<String> = prepared
            .iter()
            .map(|(p, _)| self.relative_path(p))
            .collect();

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
                    "relation": relation.as_str(),
                    "extractedItems": extracted_names,
                    "extractedCount": selected.len(),
                    "files": rel_files,
                    "warnings": warnings,
                }),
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
        AgentResult::ok(
            format!("Applied {label}.{warn_note}"),
            json!({
                "mode": "applied",
                "undoId": undo_id,
                "from": src_rel,
                "to": dst_rel,
                "relation": relation.as_str(),
                "extractedItems": extracted_names,
                "extractedCount": selected.len(),
                "files": rel_files,
                "warnings": warnings,
            }),
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }
}

pub(crate) fn parse_top_level_rust_items(source: &str) -> Vec<TopItem> {
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let root = tree.root_node();
    let bytes = source.as_bytes();
    let mut cursor = root.walk();
    let children: Vec<tree_sitter::Node<'_>> = root.children(&mut cursor).collect();

    let mut out = Vec::new();
    let mut pending_trivia_start: Option<usize> = None;
    let mut prev_trivia_end: Option<usize> = None;
    let mut pending_cfg_test = false;

    for child in children {
        let kind = child.kind();
        // Keep file-level inner attributes `#![...]` and inner docs `//!` / `/*!` out of item trivia.
        if kind == "inner_attribute_item" {
            pending_trivia_start = None;
            prev_trivia_end = None;
            pending_cfg_test = false;
            continue;
        }
        if kind == "line_comment" || kind == "block_comment" {
            let txt = child.utf8_text(bytes).unwrap_or("");
            if txt.starts_with("//!") || txt.starts_with("/*!") {
                pending_trivia_start = None;
                prev_trivia_end = None;
                pending_cfg_test = false;
                continue;
            }
            if let Some(prev_end) = prev_trivia_end {
                if has_blank_line_between(&source[prev_end..child.start_byte()]) {
                    pending_trivia_start = Some(child.start_byte());
                    pending_cfg_test = false;
                }
            } else {
                pending_trivia_start = Some(child.start_byte());
            }
            prev_trivia_end = Some(child.end_byte());
            continue;
        }
        if kind == "attribute_item" {
            let txt = child.utf8_text(bytes).unwrap_or("");
            let compact: String = txt.chars().filter(|c| !c.is_whitespace()).collect();
            let is_ct = compact.contains("cfg(test)")
                || compact.contains("cfg(all(test,")
                || compact.contains(",test))");
            if let Some(prev_end) = prev_trivia_end {
                if has_blank_line_between(&source[prev_end..child.start_byte()]) {
                    pending_trivia_start = Some(child.start_byte());
                    pending_cfg_test = is_ct;
                } else {
                    pending_cfg_test |= is_ct;
                }
            } else {
                pending_trivia_start = Some(child.start_byte());
                pending_cfg_test = is_ct;
            }
            prev_trivia_end = Some(child.end_byte());
            continue;
        }

        let trivia_start = match (pending_trivia_start.take(), prev_trivia_end.take()) {
            (Some(ts), Some(pe)) if !has_blank_line_between(&source[pe..child.start_byte()]) => ts,
            _ => {
                pending_cfg_test = false;
                child.start_byte()
            }
        };
        let is_cfg_test = std::mem::take(&mut pending_cfg_test);

        let Some((norm_kind, name, impl_target_type)) = extract_item_identity(child, bytes) else {
            continue;
        };
        let visibility = extract_visibility(child, bytes);
        let start_line = byte_to_line_1based(source, trivia_start);
        let end_line = child.end_position().row + 1;
        out.push(TopItem {
            kind: norm_kind,
            name,
            impl_target_type,
            visibility,
            is_cfg_test,
            full_start_byte: trivia_start,
            end_byte: child.end_byte(),
            start_line,
            end_line,
        });
    }
    out
}

fn extract_item_identity(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
) -> Option<(String, String, Option<String>)> {
    let kind = node.kind();
    let norm = match kind {
        "function_item" => "fn",
        "struct_item" => "struct",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "impl_item" => "impl",
        "const_item" => "const",
        "static_item" => "static",
        "type_item" => "type",
        "mod_item" => "mod",
        "macro_definition" => "macro_rules",
        "use_declaration" => "use",
        _ => return None,
    };

    if norm == "use" {
        let raw = node.utf8_text(bytes).unwrap_or("").trim().to_string();
        return Some(("use".to_string(), raw, None));
    }
    if norm == "impl" {
        let ty = node
            .child_by_field_name("type")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(|s| s.split('<').next().unwrap_or(s).trim().to_string());
        let tr = node
            .child_by_field_name("trait")
            .and_then(|n| n.utf8_text(bytes).ok())
            .map(|s| s.trim().to_string());
        let name = match (tr, ty.as_deref()) {
            (Some(t), Some(target)) => format!("impl {t} for {target}"),
            (None, Some(target)) => format!("impl {target}"),
            _ => "impl".to_string(),
        };
        return Some(("impl".to_string(), name, ty));
    }

    let name = node
        .child_by_field_name("name")
        .and_then(|n| n.utf8_text(bytes).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    Some((norm.to_string(), name, None))
}

fn extract_visibility(node: tree_sitter::Node<'_>, bytes: &[u8]) -> String {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        if ch.kind() == "visibility_modifier" {
            return ch.utf8_text(bytes).unwrap_or("").trim().to_string();
        }
    }
    String::new()
}

pub(crate) fn select_items(
    items: &[TopItem],
    wanted_names: &[String],
    wanted_ranges: &[(usize, usize)],
) -> Result<Vec<usize>, String> {
    let mut selected = Vec::new();
    let mut missing_names = Vec::new();

    for name in wanted_names {
        let q = name.trim();
        let q_lower = q.to_ascii_lowercase();
        let mut matched_any = false;
        for (idx, it) in items.iter().enumerate() {
            if it.kind == "use" {
                continue;
            }
            let exact = it.name == q || it.name.to_ascii_lowercase() == q_lower;
            let impl_match = it.kind == "impl"
                && q_lower.starts_with("impl ")
                && it.name.to_ascii_lowercase() == q_lower;
            if exact || impl_match {
                if !selected.contains(&idx) {
                    selected.push(idx);
                }
                matched_any = true;
            }
        }
        if !matched_any {
            missing_names.push(q.to_string());
        }
    }

    for &(rs, re) in wanted_ranges {
        for (idx, it) in items.iter().enumerate() {
            if it.kind == "use" {
                continue;
            }
            if it.end_line >= rs && it.start_line <= re && !selected.contains(&idx) {
                selected.push(idx);
            }
        }
    }

    if !missing_names.is_empty() {
        return Err(format!(
            "extract_module could not find item(s): {}.",
            missing_names.join(", ")
        ));
    }
    selected.sort_unstable();
    Ok(selected)
}

pub(crate) fn classify_relation(src_path: &Path, dst_path: &Path) -> ExtractRelation {
    let src_parent = src_path.parent();
    let dst_parent = dst_path.parent();
    let src_stem = src_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");

    if matches!(src_stem, "mod" | "lib" | "main") {
        if src_parent == dst_parent {
            return ExtractRelation::DirectChild;
        }
    } else if let Some(sp) = src_parent {
        let auto_dir = sp.join(src_stem);
        if dst_parent == Some(auto_dir.as_path()) {
            return ExtractRelation::AutoSplitChild;
        }
    }
    ExtractRelation::Sibling
}

pub(crate) fn find_parent_mod_file(dst_path: &Path) -> Option<PathBuf> {
    let dir = dst_path.parent()?;
    for candidate in ["mod.rs", "lib.rs", "main.rs"] {
        let p = dir.join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    let dir_as_rs = dir.with_extension("rs");
    if dir_as_rs.is_file() {
        return Some(dir_as_rs);
    }
    None
}

pub(crate) fn remove_byte_spans(source: &str, selected: &[&TopItem], line_ending: &str) -> String {
    let mut ranges: Vec<(usize, usize)> = selected
        .iter()
        .map(|it| (it.full_start_byte, it.end_byte))
        .collect();
    ranges.sort_by_key(|&(s, _)| s);

    let mut out = String::with_capacity(source.len());
    let mut cursor = 0usize;
    let bytes = source.as_bytes();
    for (s, mut e) in ranges {
        if s < cursor {
            continue;
        }
        // Consume trailing newline right after removed block so we don't leave triple blank lines.
        if e < bytes.len() && bytes[e] == b'\r' && e + 1 < bytes.len() && bytes[e + 1] == b'\n' {
            e += 2;
        } else if e < bytes.len() && bytes[e] == b'\n' {
            e += 1;
        }
        out.push_str(&source[cursor..s]);
        cursor = e;
    }
    out.push_str(&source[cursor..]);

    // Collapse runs of 3+ consecutive newlines down to 2.
    let triple = format!("{line_ending}{line_ending}{line_ending}");
    let double = format!("{line_ending}{line_ending}");
    while out.contains(&triple) {
        out = out.replace(&triple, &double);
    }
    let trimmed_end = out.trim_end();
    if trimmed_end.is_empty() {
        String::new()
    } else {
        format!("{trimmed_end}{line_ending}")
    }
}

fn register_child_mod_and_reexports(
    src_remaining: &str,
    mod_name: &str,
    is_pub: bool,
    extracted_has_macro: bool,
    extracted_uses_parent_macro: bool,
    reexport_lines: &[String],
    line_ending: &str,
) -> String {
    let mut updated = if extracted_has_macro {
        insert_macro_use_mod_decl(src_remaining, mod_name, is_pub)
    } else if extracted_uses_parent_macro {
        insert_mod_after_last_macro(src_remaining, mod_name, is_pub, line_ending)
    } else {
        insert_rust_mod_declaration(src_remaining, mod_name, is_pub)
    };

    if !reexport_lines.is_empty() {
        let needle = format!("mod {mod_name};");
        let lines: Vec<String> = updated
            .replace("\r\n", "\n")
            .lines()
            .map(ToString::to_string)
            .collect();
        let mut out_lines = Vec::with_capacity(lines.len() + reexport_lines.len());
        let mut inserted = false;
        for l in lines {
            let is_target = !inserted && l.trim().ends_with(&needle);
            out_lines.push(l);
            if is_target {
                for r in reexport_lines {
                    out_lines.push(r.clone());
                }
                inserted = true;
            }
        }
        if !inserted {
            for r in reexport_lines {
                out_lines.push(r.clone());
            }
        }
        updated = out_lines.join(line_ending);
        updated.push_str(line_ending);
    }
    updated
}

fn insert_macro_use_mod_decl(parent_src: &str, mod_name: &str, is_pub: bool) -> String {
    let base = insert_rust_mod_declaration(parent_src, mod_name, is_pub);
    let decl = if is_pub {
        format!("pub mod {mod_name};")
    } else {
        format!("mod {mod_name};")
    };
    let line_ending = if parent_src.contains("\r\n") { "\r\n" } else { "\n" };
    let replacement = format!("#[macro_use]{line_ending}{decl}");
    if base.contains(&replacement) {
        base
    } else {
        base.replacen(&decl, &replacement, 1)
    }
}

fn insert_mod_after_last_macro(
    parent_src: &str,
    mod_name: &str,
    is_pub: bool,
    line_ending: &str,
) -> String {
    let decl = if is_pub {
        format!("pub mod {mod_name};")
    } else {
        format!("mod {mod_name};")
    };
    let items = parse_top_level_rust_items(parent_src);
    let last_macro_end = items
        .iter()
        .filter(|it| it.kind == "macro_rules")
        .map(|it| it.end_byte)
        .max();
    let Some(pos) = last_macro_end else {
        return insert_rust_mod_declaration(parent_src, mod_name, is_pub);
    };
    let mut out = String::with_capacity(parent_src.len() + decl.len() + 8);
    out.push_str(&parent_src[..pos]);
    out.push_str(line_ending);
    out.push_str(line_ending);
    out.push_str(&decl);
    out.push_str(&parent_src[pos..]);
    out
}

fn format_reexport(prefix: &str, mod_name: &str, names: &[&str]) -> String {
    if names.len() == 1 {
        format!("{prefix} {mod_name}::{};", names[0])
    } else {
        format!("{prefix} {mod_name}::{{{}}};", names.join(", "))
    }
}

fn has_blank_line_between(gap: &str) -> bool {
    gap.bytes().filter(|&b| b == b'\n').count() >= 2
}

fn byte_to_line_1based(source: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(source.len());
    source[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

pub(crate) fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn parse_bool_opt(params: &Value, key: &str) -> Option<bool> {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn parse_str_list(params: &Value, keys: &[&str]) -> Vec<String> {
    for &key in keys {
        let raw = params
            .get(key)
            .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
        if let Some(Value::Array(arr)) = raw {
            let list: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            if !list.is_empty() {
                return list;
            }
        }
    }
    Vec::new()
}

pub(crate) fn parse_line_ranges(params: &Value) -> Result<Vec<(usize, usize)>, String> {
    let raw_list = parse_str_list(params, &["ranges"]);
    let mut out = Vec::new();
    for spec in raw_list {
        let clean = spec.trim().trim_start_matches(['L', 'l']);
        if let Some((a, b)) = clean.split_once('-') {
            let s: usize = a
                .trim()
                .trim_start_matches(['L', 'l'])
                .parse()
                .map_err(|_| format!("Invalid range '{spec}' in arguments.ranges."))?;
            let e: usize = b
                .trim()
                .trim_start_matches(['L', 'l'])
                .parse()
                .map_err(|_| format!("Invalid range '{spec}' in arguments.ranges."))?;
            if s == 0 || e < s {
                return Err(format!("Invalid range '{spec}': start must be >= 1 and <= end."));
            }
            out.push((s, e));
        } else {
            let s: usize = clean
                .parse()
                .map_err(|_| format!("Invalid range '{spec}' in arguments.ranges."))?;
            if s == 0 {
                return Err(format!("Invalid range '{spec}': line must be >= 1."));
            }
            out.push((s, s));
        }
    }
    Ok(out)
}
