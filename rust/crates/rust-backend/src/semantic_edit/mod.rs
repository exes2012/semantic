mod crate_def_index;
mod lsp_budget;
mod patch;
mod patch_diag;
mod post_edit;
mod rust_scope_bindings;
mod rust_scope_walk;
mod spec;
mod stage;
mod syntax_auto_import;
#[cfg(test)]
mod syntax_auto_import_tests;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use serde_json::{json, Value};

use crate::backend::{PendingTransaction, RustWorkspaceBackend};
use crate::diag_enrich::enrich_rust_diagnostics;
use crate::uri::path_key;
use crate::AgentResult;

pub(crate) use self::post_edit::CargoCheckOutcome;
#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub use self::post_edit::scope_test_verify_timeout_ms;
pub(crate) use self::spec::insert_rust_mod_declaration;
use self::lsp_budget::{resolve_edit_lsp_budget, LspEditBudget};
use self::patch::{append_to_file, apply_line_range_edit, apply_rust_node_edit};
use self::patch_diag::apply_scoped_text_patch_with_context;
use self::post_edit::{collect_changed_line_numbers, parse_verify_timeout_secs};
use crate::lsp::LspError;
use crate::protocol::RustDiagnostic;
use self::spec::{
    parse_bool_arg, parse_semantic_edit_specs, parse_verify_mode, VerifyMode, WorkingFile,
};
use self::stage::PendingModRegistration;
use self::syntax_auto_import::AutoImportBatchState;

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
        let mut pending_mods: Vec<PendingModRegistration> = Vec::new();
        let mut checks_skipped: Vec<String> = Vec::new();
        let mut hints: Vec<String> = Vec::new();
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
                    .stage_new_rust_file(
                        spec,
                        &mut working,
                        &mut order,
                        &mut pending_mods,
                        &mut checks_skipped,
                        &mut hints,
                    )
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
                match apply_scoped_text_patch_with_context(
                    &wf.current,
                    Some(&wf.rel_path),
                    resolved.span_lines,
                    resolved.symbol_name.as_deref(),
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
                match apply_line_range_edit(
                    &wf.current,
                    start_line,
                    end_line,
                    spec.explicit_pos.as_deref(),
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

        self.apply_pending_mod_registrations(
            &pending_mods,
            &mut working,
            &mut order,
            &mut checks_skipped,
            &mut hints,
        )
        .await;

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
            if auto_import && self.current_lsp().is_none_or(|c| !c.is_warm()) {
                self.preview_syntax_auto_imports(
                    &working,
                    &changed_keys,
                    &mut checks_skipped,
                    &mut hints,
                );
            }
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
            let preview_skipped_note = if checks_skipped.is_empty() {
                String::new()
            } else {
                format!(" [{}]", checks_skipped.join("; "))
            };
            let mut preview_data = json!({
                "mode": "preview",
                "transaction": tx_id,
                "files": rel_files,
                "diffs": diffs,
            });
            if !checks_skipped.is_empty() {
                preview_data["checksSkipped"] = json!(checks_skipped);
            }
            if !hints.is_empty() {
                preview_data["hints"] = json!(hints);
            }
            return AgentResult::ok(
                format!(
                    "Preview {label}: {} file(s) would change (no files written).{preview_skipped_note}",
                    rel_files.len()
                ),
                preview_data,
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
        let mut import_state = AutoImportBatchState::default();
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
                    if outcome.skipped_reason.as_deref() == Some("auto-import skipped (LSP unavailable)")
                        && outcome.added.is_empty()
                    {
                        let stats = self
                            .apply_syntax_auto_import_in_file(
                                &full_path,
                                &orig_snapshot,
                                &current_text,
                                Some(c),
                            )
                            .await;
                        current_text = stats.text.clone();
                        if !stats.added.is_empty() {
                            reusable_lsp_diags.remove(k);
                        }
                        import_state.record_syntax(&stats, &mut hints);
                    } else {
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
                                    import_state.record_ra(outcome.added, outcome.ambiguous);
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[rust-backend] auto-import write failed for '{}': {err}",
                                        full_path.display()
                                    );
                                    if let Some(diags) = outcome.fresh_diags {
                                        reusable_lsp_diags.insert(k.clone(), diags);
                                    }
                                    import_state.record_ra(Vec::new(), outcome.ambiguous);
                                }
                            }
                        } else {
                            if let Some(diags) = outcome.fresh_diags {
                                reusable_lsp_diags.insert(k.clone(), diags);
                            }
                            import_state.record_ra(Vec::new(), outcome.ambiguous);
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
            for k in &changed_keys {
                let (full_path, orig_snapshot, current_text) = {
                    let wf = &working[k];
                    (wf.full_path.clone(), wf.original.clone(), wf.current.clone())
                };
                let stats = self
                    .apply_syntax_auto_import_in_file(&full_path, &orig_snapshot, &current_text, None)
                    .await;
                if let Some(wf) = working.get_mut(k) {
                    wf.current = stats.text.clone();
                }
                import_state.record_syntax(&stats, &mut hints);
            }
            if import_state.syntax_added_imports.is_empty()
                && !import_state.unresolved_external.is_empty()
            {
                push_skipped(
                    format!(
                        "auto-import (syntax index, RA warming): external symbol(s) not indexed ({})",
                        import_state.unresolved_external.join(", ")
                    ),
                    &mut checks_skipped,
                );
            }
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
        let mut verified = false;
        let mut lsp_diag_skipped_busy = false;
        let mut cargo_timed_out = false;
        let verify_timeout_secs = parse_verify_timeout_secs(params);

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
                for h in enrich_rust_diagnostics(&self.inner.workspace_root, &diag_items) {
                    if !hints.iter().any(|existing| existing == &h) {
                        hints.push(h);
                    }
                }
            }

            let _ = cargo_completed;
        }

        let compile_checked = verify_mode == VerifyMode::Full && verified && !cargo_timed_out;
        let verify_mode_str = match verify_mode {
            VerifyMode::None => "none",
            VerifyMode::LspOnly => "lsp-only",
            VerifyMode::Full => "cargo",
        };
        let import_note = import_state.format_import_note();
        let other_note = if other_file_errors > 0 {
            format!(" (+{other_file_errors} error(s) in other files of the crate)")
        } else {
            String::new()
        };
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
            let lsp_note = if verified && (error_count > 0 || warning_count > 0) {
                format!(" LSP: {error_count} error(s), {warning_count} warning(s).")
            } else {
                String::new()
            };
            format!(
                " VERIFY: cargo check still running after {verify_timeout_secs}s; result will attach to your next call (edit is applied).{lsp_note}"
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
        if !import_state.added_imports.is_empty() {
            data["addedImports"] = json!(import_state.added_imports);
        }
        if !import_state.ambiguous_imports.is_empty() {
            data["ambiguousImports"] = json!(import_state.ambiguous_imports);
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
}
