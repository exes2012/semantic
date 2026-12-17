//! Syntax-index auto-import fallback for Rust edits while `rust-analyzer` is warming, unavailable, or busy.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::backend::RustWorkspaceBackend;
use crate::diff::collect_inserted_line_numbers;
use crate::lsp::RustLspClient;
use crate::move_items::insert::insert_use_lines;
use crate::protocol::RustDiagnostic;
use crate::uri::path_key;

use super::crate_def_index::{crate_module_segments_for_file, find_crate_root, CrateDefIndex};
use super::lsp_budget::{
    LspEditBudget, AUTO_IMPORT_PARTIAL_BUSY, AUTO_IMPORT_SKIPPED_BUSY,
    AUTO_IMPORT_SKIPPED_UNAVAILABLE,
};
use super::post_edit::collect_changed_line_numbers;
use super::rust_scope_walk::collect_unresolved_changed_line_idents;
use super::spec::WorkingFile;

/// Standard Rust prelude types, variants, traits, functions, primitive types, and macros.
/// Standard-library items outside the prelude (e.g. `HashMap`) are deliberately omitted so they
/// are only treated as in-scope when explicitly imported via `use`.
const PRELUDE_IDENTS: &[&str] = &[
    // Language keywords & primitive types
    "Self", "bool", "char", "str", "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16",
    "u32", "u64", "u128", "usize", "f16", "f32", "f64", "f128", "crate", "self", "super",
    "std", "core", "alloc",
    // Prelude v1 + rust_2021 items
    "Vec", "String", "Option", "Some", "None", "Result", "Ok", "Err", "Box", "Copy", "Clone",
    "Send", "Sync", "Sized", "Unpin", "Drop", "Fn", "FnMut", "FnOnce", "drop", "Default",
    "From", "Into", "TryFrom", "TryInto", "FromIterator", "AsRef", "AsMut", "ToOwned",
    "ToString", "PartialEq", "Eq", "PartialOrd", "Ord", "Iterator", "IntoIterator",
    "ExactSizeIterator", "DoubleEndedIterator", "Extend",
    // Prelude / core macros
    "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne",
    "cfg", "column", "compile_error", "concat", "dbg", "env", "eprint", "eprintln", "file",
    "format", "format_args", "include", "include_bytes", "include_str", "line", "matches",
    "module_path", "option_env", "panic", "print", "println", "stringify", "thread_local",
    "todo", "unimplemented", "unreachable", "vec", "write", "writeln",
];

/// Planned syntax-index auto-import result for one edited `.rs` file.
#[derive(Debug, Default)]
pub(super) struct SyntaxAutoImportPlan {
    pub(super) updated_text: String,
    pub(super) added_imports: Vec<String>,
    pub(super) ambiguous_hints: Vec<String>,
    pub(super) ambiguous_candidates: Vec<String>,
    pub(super) unresolved_external: Vec<String>,
}

/// Computes (without writing to disk) any unambiguous `use crate::<mod>::Name;` imports
/// and ambiguous candidate hints for the changed lines of `edited_file`.
pub(super) fn plan_syntax_auto_import(
    workspace_root: &Path,
    edited_file: &Path,
    before_text: &str,
    after_text: &str,
    file_overrides: Option<&HashMap<String, String>>,
) -> SyntaxAutoImportPlan {
    let mut plan = SyntaxAutoImportPlan {
        updated_text: after_text.to_string(),
        ..Default::default()
    };
    if !edited_file
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
    {
        return plan;
    }

    let Some(crate_root) = find_crate_root(edited_file, workspace_root) else {
        return plan;
    };
    let Some(current_mod) = crate_module_segments_for_file(&crate_root, edited_file) else {
        return plan;
    };

    let changed_nums = collect_inserted_line_numbers(before_text, after_text);
    if changed_nums.is_empty() {
        return plan;
    }
    let changed_set: HashSet<usize> = changed_nums.into_iter().collect();

    let index = CrateDefIndex::build(&crate_root, file_overrides);
    let unresolved = collect_unresolved_changed_line_idents(
        after_text,
        &changed_set,
        &current_mod,
        &index,
        PRELUDE_IDENTS,
    );
    if unresolved.is_empty() {
        return plan;
    }

    let mut use_lines_to_insert: Vec<String> = Vec::new();
    let mut seen_use_lines: HashSet<String> = HashSet::new();

    for ident in unresolved {
        let candidates = index.candidates_for(&ident, &current_mod);
        match candidates.len() {
            0 => {
                plan.unresolved_external.push(ident);
            }
            1 => {
                let stmt = format!("use {};", candidates[0].use_path);
                if seen_use_lines.insert(stmt.clone()) {
                    plan.added_imports.push(format!("use {}", candidates[0].use_path));
                    use_lines_to_insert.push(stmt);
                }
            }
            _ => {
                let paths: Vec<&str> = candidates.iter().map(|c| c.use_path.as_str()).collect();
                plan.ambiguous_hints
                    .push(format!("Unresolved {ident}: candidates {}", paths.join(", ")));
                for p in paths {
                    if !plan.ambiguous_candidates.iter().any(|existing| existing == p) {
                        plan.ambiguous_candidates.push(p.to_string());
                    }
                }
            }
        }
    }

    if !use_lines_to_insert.is_empty() {
        let line_ending = if after_text.contains("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        plan.updated_text = insert_use_lines(after_text, &use_lines_to_insert, line_ending);
    }
    plan
}

/// Result of running syntax-index auto-import fallback in `apply` mode for one `.rs` file.
pub(super) struct SyntaxAutoImportApplyStats {
    pub(super) text: String,
    pub(super) added: Vec<String>,
    pub(super) ambiguous_hints: Vec<String>,
    pub(super) ambiguous_candidates: Vec<String>,
    pub(super) unresolved_external: Vec<String>,
}

/// Why the syntax-index auto-import fallback ran for this edit batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyntaxFallbackReason {
    Warming,
    Busy,
}

impl SyntaxFallbackReason {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Warming => "RA warming",
            Self::Busy => "RA busy",
        }
    }
}

pub(super) fn syntax_fallback_reason(skipped_reason: Option<&str>) -> Option<SyntaxFallbackReason> {
    match skipped_reason {
        Some(AUTO_IMPORT_SKIPPED_UNAVAILABLE) => Some(SyntaxFallbackReason::Warming),
        Some(AUTO_IMPORT_SKIPPED_BUSY) | Some(AUTO_IMPORT_PARTIAL_BUSY) => {
            Some(SyntaxFallbackReason::Busy)
        }
        _ => None,
    }
}

/// Mutable post-edit batch context shared across per-file RA + syntax auto-import runs.
pub(super) struct PostEditImportTargets<'a> {
    pub(super) lsp_budget: LspEditBudget,
    pub(super) import_state: &'a mut AutoImportBatchState,
    pub(super) reusable_lsp_diags: &'a mut HashMap<String, Vec<RustDiagnostic>>,
    pub(super) checks_skipped: &'a mut Vec<String>,
    pub(super) hints: &'a mut Vec<String>,
}

/// Shared accumulator for RA and syntax-index auto-import results across edited files.
#[derive(Default)]
pub(super) struct AutoImportBatchState {
    pub(super) added_imports: Vec<String>,
    pub(super) ra_added_imports: Vec<String>,
    pub(super) syntax_added_imports: Vec<String>,
    pub(super) ambiguous_imports: Vec<String>,
    pub(super) unresolved_external: Vec<String>,
    fallback_reason: Option<SyntaxFallbackReason>,
    seen_added: HashSet<String>,
    seen_ambig: HashSet<String>,
}

impl AutoImportBatchState {
    pub(super) fn record_ra(&mut self, added: Vec<String>, ambiguous: Vec<String>) {
        for a in added {
            if self.seen_added.insert(a.clone()) {
                self.added_imports.push(a.clone());
            }
            if !self.ra_added_imports.contains(&a) {
                self.ra_added_imports.push(a);
            }
        }
        for amb in ambiguous {
            if self.seen_ambig.insert(amb.clone()) {
                self.ambiguous_imports.push(amb);
            }
        }
    }

    pub(super) fn record_syntax(
        &mut self,
        stats: &SyntaxAutoImportApplyStats,
        reason: SyntaxFallbackReason,
        hints: &mut Vec<String>,
    ) {
        if self.fallback_reason.is_none() || reason == SyntaxFallbackReason::Busy {
            self.fallback_reason = Some(reason);
        }
        for a in &stats.added {
            if self.seen_added.insert(a.clone()) {
                self.added_imports.push(a.clone());
            }
            if !self.syntax_added_imports.contains(a) {
                self.syntax_added_imports.push(a.clone());
            }
        }
        for h in &stats.ambiguous_hints {
            if !hints.contains(h) {
                hints.push(h.clone());
            }
        }
        for amb in &stats.ambiguous_candidates {
            if self.seen_ambig.insert(amb.clone()) {
                self.ambiguous_imports.push(amb.clone());
            }
        }
        for ext in &stats.unresolved_external {
            if !self.unresolved_external.contains(ext) {
                self.unresolved_external.push(ext.clone());
            }
        }
    }

    pub(super) fn fallback_label(&self) -> &'static str {
        self.fallback_reason
            .unwrap_or(SyntaxFallbackReason::Warming)
            .label()
    }

    pub(super) fn format_import_note(&self) -> String {
        let label = self.fallback_label();
        if !self.syntax_added_imports.is_empty() && self.ra_added_imports.is_empty() {
            format!(
                " auto-import (syntax index, {label}): added {}.",
                self.syntax_added_imports.join(", ")
            )
        } else if !self.syntax_added_imports.is_empty() {
            format!(
                " Auto-imported: {} (syntax index, {label}: added {}).",
                self.ra_added_imports.join(", "),
                self.syntax_added_imports.join(", ")
            )
        } else if !self.added_imports.is_empty() {
            format!(" Auto-imported: {}.", self.added_imports.join(", "))
        } else {
            String::new()
        }
    }

    pub(super) fn unresolved_skipped_note(&self) -> Option<String> {
        if self.unresolved_external.is_empty() {
            None
        } else {
            Some(format!(
                "auto-import (syntax index, {}): external symbol(s) not indexed ({})",
                self.fallback_label(),
                self.unresolved_external.join(", ")
            ))
        }
    }
}

impl RustWorkspaceBackend {
    /// Read-only syntax-index auto-import preview (strictly never writes disk or mutates `prepared`).
    pub(super) fn preview_syntax_auto_imports(
        &self,
        working: &HashMap<String, WorkingFile>,
        changed_keys: &[String],
        checks_skipped: &mut Vec<String>,
        hints: &mut Vec<String>,
    ) {
        let overrides: HashMap<String, String> = working
            .values()
            .map(|wf| (path_key(&wf.full_path), wf.current.clone()))
            .collect();
        let mut would_add: Vec<String> = Vec::new();
        for k in changed_keys {
            let wf = &working[k];
            let plan = plan_syntax_auto_import(
                &self.inner.workspace_root,
                &wf.full_path,
                &wf.original,
                &wf.current,
                Some(&overrides),
            );
            for a in plan.added_imports {
                if !would_add.contains(&a) {
                    would_add.push(a);
                }
            }
            for h in plan.ambiguous_hints {
                if !hints.contains(&h) {
                    hints.push(h);
                }
            }
        }
        if !would_add.is_empty() {
            checks_skipped.push(format!(
                "auto-import (syntax index, {}): would add {}",
                SyntaxFallbackReason::Warming.label(),
                would_add.join(", ")
            ));
        }
    }

    /// Runs budgeted RA auto-import for one file and falls back to the syntax index on unavailable/busy outcomes.
    pub(super) async fn auto_import_edited_file(
        &self,
        client: &RustLspClient,
        file_key: &str,
        wf: &WorkingFile,
        current_text: &mut String,
        ctx: &mut PostEditImportTargets<'_>,
    ) {
        let changed_line_nums = collect_changed_line_numbers(&wf.original, current_text);
        let outcome = self
            .bounded_auto_import_in_file(
                client,
                &wf.full_path,
                current_text,
                &changed_line_nums,
                ctx.lsp_budget,
            )
            .await;

        let fallback_reason = syntax_fallback_reason(outcome.skipped_reason.as_deref());
        if fallback_reason.is_none() {
            if let Some(ref reason) = outcome.skipped_reason {
                if !ctx.checks_skipped.iter().any(|s| s == reason) {
                    ctx.checks_skipped.push(reason.clone());
                }
            }
        }

        if outcome.text != *current_text {
            match self
                .write_files_atomically(
                    &[(wf.full_path.clone(), outcome.text.clone())],
                    &[(wf.full_path.clone(), current_text.clone())],
                    Some(client),
                )
                .await
            {
                Ok(()) => {
                    *current_text = outcome.text;
                    ctx.import_state.record_ra(outcome.added, outcome.ambiguous);
                }
                Err(err) => {
                    eprintln!(
                        "[rust-backend] auto-import write failed for '{}': {err}",
                        wf.full_path.display()
                    );
                    if let Some(diags) = outcome.fresh_diags {
                        ctx.reusable_lsp_diags.insert(file_key.to_string(), diags);
                    }
                    ctx.import_state.record_ra(Vec::new(), outcome.ambiguous);
                }
            }
        } else {
            if let Some(diags) = outcome.fresh_diags {
                ctx.reusable_lsp_diags.insert(file_key.to_string(), diags);
            }
            ctx.import_state.record_ra(Vec::new(), outcome.ambiguous);
        }

        if let Some(reason) = fallback_reason {
            let stats = self
                .apply_syntax_auto_import_in_file(
                    &wf.full_path,
                    &wf.original,
                    current_text,
                    Some(client),
                )
                .await;
            if !stats.added.is_empty() {
                *current_text = stats.text.clone();
                ctx.reusable_lsp_diags.remove(file_key);
            }
            ctx.import_state.record_syntax(&stats, reason, ctx.hints);
        }
    }

    pub(super) async fn apply_syntax_auto_import_in_file(
        &self,
        full_path: &Path,
        orig_snapshot: &str,
        current_text: &str,
        client: Option<&RustLspClient>,
    ) -> SyntaxAutoImportApplyStats {
        let plan = plan_syntax_auto_import(
            &self.inner.workspace_root,
            full_path,
            orig_snapshot,
            current_text,
            None,
        );
        let mut final_text = current_text.to_string();
        let mut added = Vec::new();
        if plan.updated_text != current_text {
            match self
                .write_files_atomically(
                    &[(full_path.to_path_buf(), plan.updated_text.clone())],
                    &[(full_path.to_path_buf(), current_text.to_string())],
                    client,
                )
                .await
            {
                Ok(()) => {
                    final_text = plan.updated_text;
                    added = plan.added_imports;
                }
                Err(err) => {
                    eprintln!(
                        "[rust-backend] syntax auto-import write failed for '{}': {err}",
                        full_path.display()
                    );
                }
            }
        }
        SyntaxAutoImportApplyStats {
            text: final_text,
            added,
            ambiguous_hints: plan.ambiguous_hints,
            ambiguous_candidates: plan.ambiguous_candidates,
            unresolved_external: plan.unresolved_external,
        }
    }
}
