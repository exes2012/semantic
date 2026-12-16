mod lsp_budget;
mod patch;
mod patch_diag;
mod post_edit;
mod spec;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use crate::backend::{PendingTransaction, RustWorkspaceBackend};
use crate::diag_enrich::enrich_rust_diagnostics;
use crate::syntax::{extract_block_range_at_line, parse_declarations};
use crate::uri::{is_inside_workspace, normalize_path, path_key, resolve_existing_file};
use crate::AgentResult;

pub(crate) use self::post_edit::CargoCheckOutcome;
pub(crate) use self::spec::insert_rust_mod_declaration;
use self::lsp_budget::{resolve_edit_lsp_budget, LspEditBudget};
use self::patch::{append_to_file, apply_line_range_replace, apply_rust_node_edit};
use self::patch_diag::apply_scoped_text_patch_enhanced;
use self::post_edit::collect_changed_line_numbers;
use crate::lsp::LspError;
use crate::protocol::RustDiagnostic;
use self::spec::{
    is_valid_rust_mod_ident, parse_bool_arg, parse_edit_line_range, parse_semantic_edit_specs,
    parse_verify_mode, ResolvedRustEditTarget, SemanticEditSpec, VerifyMode, WorkingFile,
};

impl RustWorkspaceBackend {
    /// Surgical symbol/range semantic editing for Rust (`refactor(operation="edit"|"apply_patch"|"add_member"|"create_file")`),
    /// supporting single, new-file creation (`create: true`, auto `pub mod` wiring), or atomic multi-file batch
    /// (`arguments.edits: [...]`), automatic unambiguous `use` imports via `rust-analyzer`, indent-tolerant
    /// `oldText` matching, optional formatting, undo support, and immediate post-edit `rust-analyzer` + `rustc` diagnostics + `HINTS`.
    pub(crate) async fn refactor_semantic_edit(
        &self,
        op: &str,
        target: &str,
        params: &Value,
        mode: &str,
    ) -> AgentResult {
        let specs = match parse_semantic_edit_specs(op, target, params) {
            Ok(s) => s,
            Err(msg) => return AgentResult::error(msg),
        };

        let auto_import = parse_bool_arg(params, "autoImport", true);
        let format_doc = parse_bool_arg(params, "format", false);
        let verify_mode = parse_verify_mode(params);

        let mut working: HashMap<String, WorkingFile> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut batch_errors: Vec<String> = Vec::new();
        let total_specs = specs.len();

        for (idx, spec) in specs.iter().enumerate() {
            let prefix = if total_specs > 1 {
                format!("Edit [{}/{total_specs}] ({}): ", idx + 1, spec.target)
            } else {
                String::new()
            };

            if spec.create {
                if let Err(msg) = self
                    .stage_new_rust_file(spec, &mut working, &mut order)
                    .await
                {
                    batch_errors.push(format!("{prefix}{msg}"));
                }
                continue;
            }

            let resolved = match self.resolve_rust_edit_target(&spec.target, &working).await {
                Ok(r) => r,
                Err(msg) => {
                    batch_errors.push(format!("{prefix}{msg}"));
                    continue;
                }
            };

            let key = path_key(&resolved.full_path);
            if !working.contains_key(&key) {
                let original = match tokio::fs::read_to_string(&resolved.full_path).await {
                    Ok(s) => s,
                    Err(e) => {
                        batch_errors.push(format!(
                            "{prefix}Failed to read '{}': {e}",
                            resolved.rel_path
                        ));
                        continue;
                    }
                };
                working.insert(
                    key.clone(),
                    WorkingFile {
                        full_path: resolved.full_path.clone(),
                        rel_path: resolved.rel_path.clone(),
                        original: original.clone(),
                        current: original,
                        is_new: false,
                    },
                );
                order.push(key.clone());
            }

            let wf = working.get_mut(&key).expect("inserted above");
            let line_ending = if wf.current.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };

            let updated = if let Some(ref old_snippet) = spec.old_text {
                match apply_scoped_text_patch_enhanced(
                    &wf.current,
                    resolved.span_lines,
                    old_snippet,
                    spec.code.as_deref().unwrap_or(""),
                    spec.occurrence,
                    spec.line_hint,
                ) {
                    Ok(u) => u,
                    Err(msg) => {
                        batch_errors.push(format!("{prefix}{msg}"));
                        continue;
                    }
                }
            } else if let Some((start_line, end_line)) = resolved.explicit_range {
                match apply_line_range_replace(
                    &wf.current,
                    start_line,
                    end_line,
                    spec.code.as_deref().unwrap_or(""),
                    line_ending,
                ) {
                    Ok(u) => u,
                    Err(msg) => {
                        batch_errors.push(format!("{prefix}{msg}"));
                        continue;
                    }
                }
            } else if let Some((start_line, end_line)) = resolved.span_lines {
                let kind = resolved.kind.as_deref().unwrap_or("");
                let position = spec.explicit_pos.as_deref().unwrap_or(
                    if matches!(kind, "struct" | "enum" | "trait" | "impl" | "mod") {
                        "add_member"
                    } else {
                        "replace"
                    },
                );
                match apply_rust_node_edit(
                    &wf.current,
                    start_line,
                    end_line,
                    kind,
                    resolved.symbol_name.as_deref().unwrap_or(""),
                    position,
                    spec.code.as_deref().unwrap_or(""),
                    line_ending,
                ) {
                    Ok(u) => u,
                    Err(msg) => {
                        batch_errors.push(format!("{prefix}{msg}"));
                        continue;
                    }
                }
            } else {
                let pos = spec.explicit_pos.as_deref().unwrap_or("");
                if matches!(pos, "append" | "add_member" | "insert_after") {
                    append_to_file(&wf.current, spec.code.as_deref().unwrap_or(""), line_ending)
                } else {
                    batch_errors.push(format!(
                        "{prefix}Target '{}' resolved to a file; pass arguments.oldText + arguments.newText, position='append', a line range 'file:start-end', or a symbol target.",
                        spec.target
                    ));
                    continue;
                }
            };

            wf.current = updated;
        }

        if !batch_errors.is_empty() {
            let msg = if batch_errors.len() == 1 {
                batch_errors.remove(0)
            } else {
                let shown: Vec<String> = batch_errors.iter().take(10).cloned().collect();
                let extra = if batch_errors.len() > 10 {
                    format!("\n... (+{} more edit error(s))", batch_errors.len() - 10)
                } else {
                    String::new()
                };
                format!(
                    "Batch edit failed ({} error(s); no files written):\n{}{extra}",
                    batch_errors.len(),
                    shown.join("\n")
                )
            };
            return AgentResult::error(msg);
        }

        let changed_keys: Vec<String> = order
            .into_iter()
            .filter(|k| working.get(k).is_some_and(|w| w.current != w.original))
            .collect();

        if changed_keys.is_empty() {
            return AgentResult::error("edit produced no source changes.");
        }

        let rel_files: Vec<String> = changed_keys
            .iter()
            .map(|k| working[k].rel_path.clone())
            .collect();
        let label = if rel_files.len() == 1 {
            format!("edit '{}'", rel_files[0])
        } else {
            format!("edit {} file(s)", rel_files.len())
        };
        let orig_pairs: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .map(|k| (working[k].full_path.clone(), working[k].original.clone()))
            .collect();
        let undo_originals: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .filter(|k| !working[*k].is_new)
            .map(|k| (working[k].full_path.clone(), working[k].original.clone()))
            .collect();
        let created_files: Vec<PathBuf> = changed_keys
            .iter()
            .filter(|k| working[*k].is_new)
            .map(|k| working[k].full_path.clone())
            .collect();
        let prepared: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .map(|k| (working[k].full_path.clone(), working[k].current.clone()))
            .collect();

        // Preview mode strictly never touches disk (AGENTS.md Preview Isolation).
        if !matches!(mode, "apply" | "commit") {
            let diffs = self.build_compact_diffs(&orig_pairs, &prepared);
            let seq = self.inner.tx_counter.fetch_add(1, Ordering::Relaxed);
            let tx_id = format!("tx:{seq:04}");
            if let Ok(mut map) = self.inner.pending_transactions.lock() {
                map.insert(
                    tx_id.clone(),
                    PendingTransaction {
                        label: label.clone(),
                        old_name: None,
                        new_name: None,
                        prepared,
                        originals: undo_originals,
                        created_files,
                        files_to_delete: Vec::new(),
                    },
                );
            }
            return AgentResult::ok(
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
            )]);
        }

        // Apply mode: atomic multi-file write -> budgeted warm auto-import & format -> bounded post-edit diagnostics + HINTS.
        let client = self
            .try_get_warm_lsp_for_edit(verify_mode == VerifyMode::LspOnly)
            .await;
        if let Err(err) = self
            .write_files_atomically(&prepared, &undo_originals, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Failed to write edited file(s): {err}"));
        }

        let lsp_budget = LspEditBudget::start(resolve_edit_lsp_budget());
        let mut added_imports: Vec<String> = Vec::new();
        let mut ambiguous_imports: Vec<String> = Vec::new();
        let mut checks_skipped: Vec<String> = Vec::new();
        let mut seen_added = HashSet::new();
        let mut seen_ambig = HashSet::new();
        let push_skipped = |reason: String, list: &mut Vec<String>| {
            if !list.iter().any(|s| s == &reason) {
                list.push(reason);
            }
        };
        let mut reusable_lsp_diags: HashMap<String, Vec<RustDiagnostic>> = HashMap::new();

        if let Some(ref c) = client {
            for k in &changed_keys {
                let (full_path, orig_snapshot, mut current_text) = {
                    let wf = &working[k];
                    (wf.full_path.clone(), wf.original.clone(), wf.current.clone())
                };
                if auto_import {
                    let changed_line_nums = collect_changed_line_numbers(&orig_snapshot, &current_text);
                    let outcome = self
                        .bounded_auto_import_in_file(
                            c,
                            &full_path,
                            &current_text,
                            &changed_line_nums,
                            lsp_budget,
                        )
                        .await;
                    if let Some(reason) = outcome.skipped_reason {
                        push_skipped(reason, &mut checks_skipped);
                    }
                    if outcome.text != current_text {
                        match self
                            .write_files_atomically(
                                &[(full_path.clone(), outcome.text.clone())],
                                &[(full_path.clone(), current_text.clone())],
                                Some(c),
                            )
                            .await
                        {
                            Ok(()) => {
                                current_text = outcome.text;
                                for a in outcome.added {
                                    if seen_added.insert(a.clone()) {
                                        added_imports.push(a);
                                    }
                                }
                            }
                            Err(err) => {
                                eprintln!(
                                    "[rust-backend] auto-import write failed for '{}': {err}",
                                    full_path.display()
                                );
                                if let Some(diags) = outcome.fresh_diags {
                                    reusable_lsp_diags.insert(k.clone(), diags);
                                }
                            }
                        }
                    } else if let Some(diags) = outcome.fresh_diags {
                        reusable_lsp_diags.insert(k.clone(), diags);
                    }
                    for amb in outcome.ambiguous {
                        if seen_ambig.insert(amb.clone()) {
                            ambiguous_imports.push(amb);
                        }
                    }
                }

                if format_doc {
                    if let Some(rem) = lsp_budget.remaining() {
                        if let Some(formatted) = self
                            .try_lsp_format_file_timeout(c, &full_path, &current_text, rem)
                            .await
                        {
                            if formatted != current_text {
                                match self
                                    .write_files_atomically(
                                        &[(full_path.clone(), formatted.clone())],
                                        &[(full_path.clone(), current_text.clone())],
                                        Some(c),
                                    )
                                    .await
                                {
                                    Ok(()) => {
                                        current_text = formatted;
                                        reusable_lsp_diags.remove(k);
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "[rust-backend] format write failed for '{}': {err}",
                                            full_path.display()
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        push_skipped("format skipped (LSP busy)".to_string(), &mut checks_skipped);
                    }
                }

                if let Some(wf) = working.get_mut(k) {
                    wf.current = current_text;
                }
            }
        } else if auto_import {
            push_skipped(
                "auto-import skipped (LSP warming)".to_string(),
                &mut checks_skipped,
            );
        }

        let undo_id = self.store_undo_with_created(label.clone(), undo_originals, created_files);
        let final_pairs: Vec<(PathBuf, String)> = changed_keys
            .iter()
            .map(|k| (working[k].full_path.clone(), working[k].current.clone()))
            .collect();
        let diffs = self.build_compact_diffs(&orig_pairs, &final_pairs);

        let mut diag_items: Vec<Value> = Vec::new();
        let mut seen_diags: HashSet<(String, u64, String, String)> = HashSet::new();
        let mut error_count = 0usize;
        let mut warning_count = 0usize;
        let mut other_file_errors = 0usize;
        let mut hints: Vec<String> = Vec::new();
        let mut verified = false;
        let mut lsp_diag_skipped_busy = false;
        let mut cargo_timed_out = false;

        if verify_mode != VerifyMode::None {
            if let Some(ref c) = client {
                for k in &changed_keys {
                    let full_path = &working[k].full_path;
                    let fetched = if let Some(cached) = reusable_lsp_diags.remove(k) {
                        Ok(cached)
                    } else if let Some(rem) = lsp_budget.remaining() {
                        c.get_diagnostics_timeout(full_path, rem).await
                    } else {
                        Err(LspError::Timeout("textDocument/diagnostic".to_string()))
                    };
                    match fetched {
                        Ok(diags) => {
                            verified = true;
                            for d in diags {
                                if d.severity != "Error" && d.severity != "Warning" {
                                    continue;
                                }
                                let rel = self.relative_path(Path::new(&d.file));
                                let code_str = d.code.clone().unwrap_or_default();
                                let dedup_key = (
                                    rel.to_ascii_lowercase(),
                                    d.line as u64,
                                    code_str.clone(),
                                    d.message.clone(),
                                );
                                if !seen_diags.insert(dedup_key) {
                                    continue;
                                }
                                if d.severity == "Error" {
                                    error_count += 1;
                                } else {
                                    warning_count += 1;
                                }
                                diag_items.push(json!({
                                    "file": rel,
                                    "line": d.line,
                                    "col": d.column,
                                    "severity": d.severity,
                                    "code": d.code,
                                    "message": d.message,
                                }));
                            }
                        }
                        Err(LspError::Timeout(_)) => {
                            lsp_diag_skipped_busy = true;
                            push_skipped(
                                "LSP diagnostics skipped (LSP busy)".to_string(),
                                &mut checks_skipped,
                            );
                        }
                        Err(_) => {
                            push_skipped(
                                "LSP diagnostics skipped (LSP unavailable)".to_string(),
                                &mut checks_skipped,
                            );
                        }
                    }
                }
            } else {
                push_skipped(
                    "LSP diagnostics skipped (LSP warming)".to_string(),
                    &mut checks_skipped,
                );
            }

            // Honest rustc verification: rust-analyzer pull diagnostics omit borrow-checker / E0308 / trait-bound errors.
            // Run bounded `cargo check -p <touched_crate>` (default 22s cap, configurable via verifyTimeoutSec).
            let verify_timeout_secs = params
                .get("verifyTimeoutSec")
                .or_else(|| params.get("arguments").and_then(|a| a.get("verifyTimeoutSec")))
                .and_then(Value::as_u64)
                .map(|s| s.clamp(5, 120))
                .unwrap_or(22);
            let mut cargo_completed = false;
            if verify_mode == VerifyMode::Full {
                let changed_rel_set: HashSet<String> = changed_keys
                    .iter()
                    .map(|k| working[k].rel_path.replace('\\', "/").to_ascii_lowercase())
                    .collect();
                match self
                    .run_bounded_cargo_check_for_changed_timeout(
                        &rel_files,
                        &changed_rel_set,
                        verify_timeout_secs,
                    )
                    .await
                {
                    CargoCheckOutcome::Completed { changed_diags, other_errors } => {
                        verified = true;
                        cargo_completed = true;
                        other_file_errors = other_errors;
                        for d in changed_diags {
                            let sev = d.get("severity").and_then(Value::as_str).unwrap_or("Error");
                            if !sev.eq_ignore_ascii_case("error") && !sev.eq_ignore_ascii_case("warning") {
                                continue;
                            }
                            let file = d.get("file").and_then(Value::as_str).unwrap_or("").to_string();
                            let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
                            let code = d.get("code").and_then(Value::as_str).unwrap_or("").to_string();
                            let msg = d.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                            let dedup_key = (file.to_ascii_lowercase(), line, code, msg);
                            if !seen_diags.insert(dedup_key) {
                                continue;
                            }
                            if sev.eq_ignore_ascii_case("error") {
                                error_count += 1;
                            } else {
                                warning_count += 1;
                            }
                            diag_items.push(d);
                        }
                    }
                    CargoCheckOutcome::TimedOut => {
                        cargo_timed_out = true;
                    }
                    CargoCheckOutcome::Unavailable => {}
                }
            }

            if error_count > 0 {
                hints = enrich_rust_diagnostics(&self.inner.workspace_root, &diag_items);
            }

            let _ = cargo_completed;
        }

        let compile_checked = verify_mode == VerifyMode::Full && verified && !cargo_timed_out;
        let verify_mode_str = match verify_mode {
            VerifyMode::None => "none",
            VerifyMode::LspOnly => "lsp-only",
            VerifyMode::Full => "cargo",
        };
        let import_note = if added_imports.is_empty() {
            String::new()
        } else {
            format!(" Auto-imported: {}.", added_imports.join(", "))
        };
        let other_note = if other_file_errors > 0 {
            format!(" (+{other_file_errors} error(s) in other files of the crate)")
        } else {
            String::new()
        };
        let verify_timeout_secs_note = params
            .get("verifyTimeoutSec")
            .or_else(|| params.get("arguments").and_then(|a| a.get("verifyTimeoutSec")))
            .and_then(Value::as_u64)
            .map(|s| s.clamp(5, 120))
            .unwrap_or(22);
        let skipped_note = if checks_skipped.is_empty() {
            String::new()
        } else {
            format!(" [{}]", checks_skipped.join("; "))
        };
        let verify_note = if verify_mode == VerifyMode::None {
            String::new()
        } else if verify_mode == VerifyMode::LspOnly {
            let lsp_status = if verified && !lsp_diag_skipped_busy {
                format!("LSP: {error_count} error(s), {warning_count} warning(s)")
            } else if lsp_diag_skipped_busy {
                "LSP busy (>1.5s budget); deferred to bg cargo check".to_string()
            } else {
                "rust-analyzer warming".to_string()
            };
            format!(
                " VERIFY: lsp-only, compile not checked ({lsp_status}; run verify(scope=\"changed\") or build(action=\"clippy_test\") for rustc check)."
            )
        } else if cargo_timed_out {
            format!(
                " VERIFY: lsp-only, compile not checked (cargo check timed out >{verify_timeout_secs_note}s; LSP: {error_count} error(s), {warning_count} warning(s); run build(action=\"check\"))."
            )
        } else if verified {
            format!(" Diagnostics: {error_count} error(s), {warning_count} warning(s).{other_note}")
        } else {
            " VERIFY: lsp-only, compile not checked (rust-analyzer warming; run verify(scope=\"changed\")).".to_string()
        };

        let mut touched_packages: Vec<String> = Vec::new();
        for rel in &rel_files {
            if let Some(c) = self.find_owning_crate(rel).await {
                if !touched_packages.contains(&c.name) {
                    touched_packages.push(c.name);
                }
            }
        }

        let mut data = json!({
            "mode": "applied",
            "undoId": undo_id,
            "files": rel_files,
            "diffs": diffs,
            "errors": error_count,
            "warnings": warning_count,
            "verifyMode": verify_mode_str,
            "compileChecked": compile_checked,
            "verified": compile_checked,
        });
        if !touched_packages.is_empty() {
            data["touchedPackages"] = json!(touched_packages);
        }
        if cargo_timed_out {
            data["cargoTimedOut"] = json!(true);
            data["verifyIncomplete"] = json!(true);
        }
        if other_file_errors > 0 {
            data["otherFileErrors"] = json!(other_file_errors);
        }
        if !added_imports.is_empty() {
            data["addedImports"] = json!(added_imports);
        }
        if !ambiguous_imports.is_empty() {
            data["ambiguousImports"] = json!(ambiguous_imports);
        }
        if !diag_items.is_empty() {
            data["diagnostics"] = json!(diag_items.into_iter().take(25).collect::<Vec<_>>());
        }
        if !checks_skipped.is_empty() {
            data["checksSkipped"] = json!(checks_skipped);
        }
        if !hints.is_empty() {
            data["hints"] = json!(hints);
        }

        AgentResult::ok(
            format!("Applied {label}.{import_note}{skipped_note}{verify_note}"),
            data,
        )
        .with_next(vec![format!(
            "refactor(operation=\"undo\", target=\"{undo_id}\") to revert"
        )])
    }

    async fn stage_new_rust_file(
        &self,
        spec: &SemanticEditSpec,
        working: &mut HashMap<String, WorkingFile>,
        order: &mut Vec<String>,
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
                rel_path,
                original: orig,
                current: content,
                is_new: !existed,
            },
        );

        // Auto-register `pub mod <stem>;` (or `mod <stem>;`) in sibling `mod.rs` / `lib.rs` / `main.rs`.
        if spec.register_mod {
            if let Some(stem) = full_path.file_stem().and_then(|s| s.to_str()) {
                if !matches!(stem, "lib" | "main" | "mod" | "build")
                    && is_valid_rust_mod_ident(stem)
                {
                    if let Some(parent_dir) = full_path.parent() {
                        let parent_mod = ["mod.rs", "lib.rs", "main.rs"]
                            .iter()
                            .map(|name| parent_dir.join(name))
                            .find(|p| p.is_file())
                            .or_else(|| {
                                // Rust 2018+ sibling module root: `src/model/expression.rs` -> `src/model.rs`.
                                let sibling = parent_dir.with_extension("rs");
                                sibling.is_file().then_some(sibling)
                            });
                        if let Some(mod_file) = parent_mod {
                            let mod_key = path_key(&mod_file);
                            if !working.contains_key(&mod_key) {
                                if let Ok(orig_mod) = tokio::fs::read_to_string(&mod_file).await {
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
                            }
                            if let Some(wf) = working.get_mut(&mod_key) {
                                let updated_mod = insert_rust_mod_declaration(&wf.current, stem, spec.pub_mod);
                                wf.current = updated_mod;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn resolve_rust_edit_target(
        &self,
        target: &str,
        working: &HashMap<String, WorkingFile>,
    ) -> Result<ResolvedRustEditTarget, String> {
        // 1. Line range `file.rs:10-25` or `file.rs:10` (not `rs:...` and not `file::sym`).
        if !target.starts_with("rs:") && !target.contains("::") {
            if let Some((file_part, start, end)) = parse_edit_line_range(target) {
                if let Some(full) = resolve_existing_file(&self.inner.workspace_root, file_part) {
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
            // 2. Plain existing `.rs` file path.
            if let Some(full) = resolve_existing_file(&self.inner.workspace_root, target) {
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

        // 3. Symbol target (`rs:...`, `file.rs::Symbol`, `Type::method`, bare symbol).
        let Some(sym) = self.resolve_symbol_target(target).await else {
            return Err(format!("Edit target not found: '{target}'."));
        };
        let key = path_key(&sym.full_path);
        let (start_line, end_line, kind) = if let Some(wf) = working.get(&key) {
            // Re-parse in-memory edited text so batch edits to the same file see updated line spans.
            let decls = parse_declarations(&wf.current);
            let want_kind = sym.syntax_decl.as_ref().map(|d| d.kind.as_str());
            if let Some(d) = decls.iter().find(|d| {
                d.name == sym.name && want_kind.is_none_or(|k| d.kind == k)
            }) {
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
}
