use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::backend::RustWorkspaceBackend;
use crate::syntax::{extract_block_range_at_line, find_by_name, parse_declarations};
use crate::uri::{is_inside_workspace, normalize_path, path_key, resolve_existing_file};

use super::spec::{
    insert_rust_mod_declaration, is_valid_rust_mod_ident, parse_edit_line_range,
    ResolvedRustEditTarget, SemanticEditSpec, WorkingFile,
};

pub(super) struct PendingModRegistration {
    pub(super) child_full_path: PathBuf,
    pub(super) child_rel_path: String,
    pub(super) stem: String,
    pub(super) pub_mod: bool,
}

impl RustWorkspaceBackend {
    pub(super) async fn stage_new_rust_file(
        &self,
        spec: &SemanticEditSpec,
        working: &mut HashMap<String, WorkingFile>,
        order: &mut Vec<String>,
        pending_mods: &mut Vec<PendingModRegistration>,
        checks_skipped: &mut Vec<String>,
        hints: &mut Vec<String>,
    ) -> Result<(), String> {
        let raw = spec.target.trim();
        if raw.is_empty() || raw.contains("::") {
            return Err(format!("create requires a '.rs' file path, got '{raw}'."));
        }
        if !raw.to_ascii_lowercase().ends_with(".rs") {
            return Err(format!("create target '{raw}' must end with '.rs'."));
        }
        let candidate = Path::new(raw);
        let full_path = if candidate.is_absolute() {
            normalize_path(candidate)
        } else {
            normalize_path(&self.inner.workspace_root.join(candidate))
        };
        if !is_inside_workspace(&self.inner.workspace_root, &full_path) {
            return Err(format!("Access denied: create target '{raw}' is outside workspace."));
        }
        if full_path.exists() && !spec.overwrite {
            return Err(format!(
                "File '{}' already exists; omit create=true to edit it or pass overwrite=true.",
                self.relative_path(&full_path)
            ));
        }

        let mut content = spec
            .code
            .as_deref()
            .unwrap_or("")
            .replace("\r\n", "\n");
        if !content.ends_with('\n') {
            content.push('\n');
        }

        let key = path_key(&full_path);
        let rel_path = self.relative_path(&full_path);
        let existed = full_path.exists();
        let orig = if existed {
            tokio::fs::read_to_string(&full_path)
                .await
                .map_err(|e| format!("Failed to read '{}': {e}", self.relative_path(&full_path)))?
        } else {
            String::new()
        };
        if !working.contains_key(&key) {
            order.push(key.clone());
        }
        working.insert(
            key,
            WorkingFile {
                full_path: full_path.clone(),
                rel_path: rel_path.clone(),
                original: orig,
                current: content,
                is_new: !existed,
            },
        );

        if spec.register_mod {
            if let Some(stem) = full_path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(ToString::to_string)
            {
                if !matches!(stem.as_str(), "lib" | "main" | "mod" | "build") {
                    if is_valid_rust_mod_ident(&stem) {
                        pending_mods.push(PendingModRegistration {
                            child_full_path: full_path,
                            child_rel_path: rel_path,
                            stem,
                            pub_mod: spec.pub_mod,
                        });
                    } else {
                        push_unique(
                            checks_skipped,
                            format!(
                                "registerMod skipped for '{rel_path}' (invalid module identifier '{stem}')"
                            ),
                        );
                        push_unique(
                            hints,
                            format!(
                                "registerMod: '{rel_path}' stem '{stem}' is not a valid Rust module identifier; declare manually with #[path = ...] if needed."
                            ),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn apply_pending_mod_registrations(
        &self,
        pending_mods: &[PendingModRegistration],
        working: &mut HashMap<String, WorkingFile>,
        order: &mut Vec<String>,
        checks_skipped: &mut Vec<String>,
        hints: &mut Vec<String>,
    ) {
        for reg in pending_mods {
            let Some(mod_file) =
                find_parent_mod_in_working_or_disk(&reg.child_full_path, working)
            else {
                push_unique(
                    checks_skipped,
                    format!(
                        "registerMod skipped for '{}' (no parent module file found)",
                        reg.child_rel_path
                    ),
                );
                let vis = if reg.pub_mod { "pub " } else { "" };
                push_unique(
                    hints,
                    format!(
                        "registerMod: no parent module file (mod.rs, lib.rs, main.rs, or <dir>.rs) found for '{}'; declare '{vis}mod {};' manually if needed.",
                        reg.child_rel_path, reg.stem
                    ),
                );
                continue;
            };

            let mod_key = path_key(&mod_file);
            if !working.contains_key(&mod_key) {
                match tokio::fs::read_to_string(&mod_file).await {
                    Ok(orig_mod) => {
                        working.insert(
                            mod_key.clone(),
                            WorkingFile {
                                full_path: mod_file.clone(),
                                rel_path: self.relative_path(&mod_file),
                                original: orig_mod.clone(),
                                current: orig_mod,
                                is_new: false,
                            },
                        );
                        order.push(mod_key.clone());
                    }
                    Err(e) => {
                        let parent_rel = self.relative_path(&mod_file);
                        eprintln!(
                            "[rust-backend] registerMod failed to read parent '{parent_rel}': {e}"
                        );
                        push_unique(
                            checks_skipped,
                            format!(
                                "registerMod skipped for '{}' (failed to read '{parent_rel}')",
                                reg.child_rel_path
                            ),
                        );
                        continue;
                    }
                }
            }
            if let Some(wf) = working.get_mut(&mod_key) {
                let updated_mod = insert_rust_mod_declaration(&wf.current, &reg.stem, reg.pub_mod);
                wf.current = updated_mod;
            }
        }
    }

    pub(super) async fn resolve_rust_edit_target(
        &self,
        target: &str,
        working: &HashMap<String, WorkingFile>,
    ) -> Result<ResolvedRustEditTarget, String> {
        // 1. Line range `file.rs:10-25` or `file.rs:10` (not `rs:...` and not `file::sym`).
        if !target.starts_with("rs:") && !target.contains("::") {
            if let Some((file_part, start, end)) = parse_edit_line_range(target) {
                if let Some(full) = self.resolve_working_or_disk_file(file_part, working) {
                    let rel = self.relative_path(&full);
                    return Ok(ResolvedRustEditTarget {
                        full_path: full,
                        rel_path: rel,
                        explicit_range: Some((start, end)),
                        span_lines: Some((start, end)),
                        kind: None,
                        symbol_name: None,
                    });
                }
            }
            // 2. Plain existing `.rs` file path (or created earlier in this batch).
            if let Some(full) = self.resolve_working_or_disk_file(target, working) {
                let rel = self.relative_path(&full);
                return Ok(ResolvedRustEditTarget {
                    full_path: full,
                    rel_path: rel,
                    explicit_range: None,
                    span_lines: None,
                    kind: None,
                    symbol_name: None,
                });
            }
        }

        // 3a. In-memory `<file>::<Symbol>` from an earlier edit/create in the same batch.
        if !target.starts_with("rs:") {
            if let Some((file_part, sym_part)) = target.split_once("::") {
                if let Some(full) = self.resolve_working_or_disk_file(file_part, working) {
                    let key = path_key(&full);
                    if let Some(wf) = working.get(&key) {
                        let sym_q = sym_part.trim();
                        let decls = parse_declarations(&wf.current);
                        let found = find_by_name(&decls, sym_q).cloned().ok_or_else(|| {
                            format!("Edit target not found: '{target}'.")
                        })?;
                        return Ok(ResolvedRustEditTarget {
                            full_path: full,
                            rel_path: wf.rel_path.clone(),
                            explicit_range: None,
                            span_lines: Some((found.start_line, found.end_line)),
                            kind: Some(found.kind),
                            symbol_name: Some(found.name),
                        });
                    }
                }
            }
        }

        // 3b. Symbol target (`rs:...`, `file.rs::Symbol`, `Type::method`, bare symbol).
        let Some(sym) = self.resolve_symbol_target(target).await else {
            return Err(format!("Edit target not found: '{target}'."));
        };
        let key = path_key(&sym.full_path);
        let (start_line, end_line, kind) = if let Some(wf) = working.get(&key) {
            // Re-parse in-memory edited text so batch edits to the same file see updated line spans.
            let decls = parse_declarations(&wf.current);
            let want_kind = sym.syntax_decl.as_ref().map(|d| d.kind.as_str());
            let qualified = sym
                .syntax_decl
                .as_ref()
                .and_then(|d| d.container.as_deref())
                .map(|c| format!("{c}::{}", sym.name));
            if let Some(d) = qualified
                .as_deref()
                .and_then(|q| find_by_name(&decls, q))
                .or_else(|| {
                    decls
                        .iter()
                        .find(|d| d.name == sym.name && want_kind.is_none_or(|k| d.kind == k))
                })
            {
                (d.start_line, d.end_line, Some(d.kind.clone()))
            } else {
                let (s, e) = extract_block_range_at_line(&wf.current, sym.line);
                (s, e, want_kind.map(ToString::to_string))
            }
        } else {
            let content = tokio::fs::read_to_string(&sym.full_path)
                .await
                .unwrap_or_default();
            if let Some(ref decl) = sym.syntax_decl {
                (decl.start_line, decl.end_line, Some(decl.kind.clone()))
            } else {
                let (s, e) = extract_block_range_at_line(&content, sym.line);
                (s, e, None)
            }
        };
        Ok(ResolvedRustEditTarget {
            full_path: sym.full_path,
            rel_path: sym.rel_path,
            explicit_range: None,
            span_lines: Some((start_line, end_line)),
            kind,
            symbol_name: Some(sym.name),
        })
    }

    fn resolve_working_or_disk_file(
        &self,
        raw: &str,
        working: &HashMap<String, WorkingFile>,
    ) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = Path::new(trimmed);
        let full = if candidate.is_absolute() {
            normalize_path(candidate)
        } else {
            normalize_path(&self.inner.workspace_root.join(candidate))
        };
        if is_inside_workspace(&self.inner.workspace_root, &full)
            && working.contains_key(&path_key(&full))
        {
            return Some(full);
        }
        resolve_existing_file(&self.inner.workspace_root, trimmed)
    }
}

fn find_parent_mod_in_working_or_disk(
    child_full_path: &Path,
    working: &HashMap<String, WorkingFile>,
) -> Option<PathBuf> {
    let parent_dir = child_full_path.parent()?;
    let child_key = path_key(child_full_path);
    let has_file = |cand: &Path| {
        let key = path_key(cand);
        key != child_key && (working.contains_key(&key) || cand.is_file())
    };
    ["mod.rs", "lib.rs", "main.rs"]
        .iter()
        .map(|name| parent_dir.join(name))
        .find(|p| has_file(p))
        .or_else(|| {
            // Rust 2018+ sibling module root: `src/model/expression.rs` -> `src/model.rs`.
            let sibling = parent_dir.with_extension("rs");
            has_file(&sibling).then_some(sibling)
        })
}

fn push_unique(list: &mut Vec<String>, item: String) {
    if !list.iter().any(|s| s == &item) {
        list.push(item);
    }
}
