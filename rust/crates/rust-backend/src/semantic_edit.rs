use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;

use crate::backend::{get_arg_str, PendingTransaction, RustWorkspaceBackend};
use crate::cargo::parse_cargo_json_diagnostics;
use crate::diag_enrich::enrich_rust_diagnostics;
use crate::lsp::RustLspClient;
use crate::protocol::{apply_lsp_edits, extract_workspace_edits, parse_lsp_text_edit, LspTextEdit};
use crate::syntax::{extract_block_range_at_line, parse_declarations};
use crate::uri::{is_inside_workspace, normalize_path, path_key, resolve_existing_file};
use crate::AgentResult;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyMode {
    None,
    LspOnly,
    Full,
}

struct SemanticEditSpec {
    target: String,
    old_text: Option<String>,
    code: Option<String>,
    explicit_pos: Option<String>,
    create: bool,
    overwrite: bool,
    register_mod: bool,
    pub_mod: bool,
}

struct WorkingFile {
    full_path: PathBuf,
    rel_path: String,
    original: String,
    current: String,
    is_new: bool,
}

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
                    return AgentResult::error(format!("{prefix}{msg}"));
                }
                continue;
            }

            let resolved = match self.resolve_rust_edit_target(&spec.target, &working).await {
                Ok(r) => r,
                Err(msg) => return AgentResult::error(format!("{prefix}{msg}")),
            };

            let key = path_key(&resolved.full_path);
            if !working.contains_key(&key) {
                let original = match tokio::fs::read_to_string(&resolved.full_path).await {
                    Ok(s) => s,
                    Err(e) => {
                        return AgentResult::error(format!(
                            "{prefix}Failed to read '{}': {e}",
                            resolved.rel_path
                        ))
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
                match apply_scoped_text_patch(
                    &wf.current,
                    resolved.span_lines,
                    old_snippet,
                    spec.code.as_deref().unwrap_or(""),
                ) {
                    Ok(u) => u,
                    Err(msg) => return AgentResult::error(format!("{prefix}{msg}")),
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
                    Err(msg) => return AgentResult::error(format!("{prefix}{msg}")),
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
                    Err(msg) => return AgentResult::error(format!("{prefix}{msg}")),
                }
            } else {
                let pos = spec.explicit_pos.as_deref().unwrap_or("");
                if matches!(pos, "append" | "add_member" | "insert_after") {
                    append_to_file(&wf.current, spec.code.as_deref().unwrap_or(""), line_ending)
                } else {
                    return AgentResult::error(format!(
                        "{prefix}Target '{}' resolved to a file; pass arguments.oldText + arguments.newText, position='append', a line range 'file:start-end', or a symbol target.",
                        spec.target
                    ));
                }
            };

            wf.current = updated;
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

        // Apply mode: atomic multi-file write -> optional warm auto-import & format -> post-edit diagnostics + HINTS.
        let client = self.try_get_warm_lsp_briefly().await;
        if let Err(err) = self
            .write_files_atomically(&prepared, client.as_ref())
            .await
        {
            return AgentResult::error(format!("Failed to write edited file(s): {err}"));
        }

        let mut added_imports: Vec<String> = Vec::new();
        let mut ambiguous_imports: Vec<String> = Vec::new();
        let mut seen_added = HashSet::new();
        let mut seen_ambig = HashSet::new();

        if let Some(ref c) = client {
            for k in &changed_keys {
                let (full_path, orig_snapshot, mut current_text) = {
                    let wf = &working[k];
                    (wf.full_path.clone(), wf.original.clone(), wf.current.clone())
                };
                if auto_import {
                    let changed_line_nums = collect_changed_line_numbers(&orig_snapshot, &current_text);
                    let (next_text, added, ambig) = self
                        .auto_import_unresolved_in_file(
                            c,
                            &full_path,
                            &current_text,
                            &changed_line_nums,
                        )
                        .await;
                    if next_text != current_text
                        && self
                            .write_files_atomically(
                                &[(full_path.clone(), next_text.clone())],
                                Some(c),
                            )
                            .await
                            .is_ok()
                    {
                        current_text = next_text;
                        for a in added {
                            if seen_added.insert(a.clone()) {
                                added_imports.push(a);
                            }
                        }
                    }
                    for amb in ambig {
                        if seen_ambig.insert(amb.clone()) {
                            ambiguous_imports.push(amb);
                        }
                    }
                }

                if format_doc {
                    if let Some(formatted) = self.try_lsp_format_file(c, &full_path, &current_text).await {
                        if formatted != current_text
                            && self
                                .write_files_atomically(
                                    &[(full_path.clone(), formatted.clone())],
                                    Some(c),
                                )
                                .await
                                .is_ok()
                        {
                            current_text = formatted;
                        }
                    }
                }

                if let Some(wf) = working.get_mut(k) {
                    wf.current = current_text;
                }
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
        let mut hints: Vec<String> = Vec::new();
        let mut verified = false;
        let mut cargo_timed_out = false;

        if verify_mode != VerifyMode::None {
            if let Some(ref c) = client {
                for k in &changed_keys {
                    let full_path = &working[k].full_path;
                    if let Ok(diags) = c.get_diagnostics(full_path).await {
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
                }
            }

            // Honest rustc verification: rust-analyzer pull diagnostics omit borrow-checker / E0308 / trait-bound errors.
            // Run bounded `cargo check -p <touched_crate>` (default 22s cap, configurable via verifyTimeoutSec).
            let verify_timeout_secs = params
                .get("verifyTimeoutSec")
                .or_else(|| params.get("arguments").and_then(|a| a.get("verifyTimeoutSec")))
                .and_then(Value::as_u64)
                .map(|s| s.clamp(5, 120))
                .unwrap_or(22);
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
        }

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
        let verify_note = if verify_mode == VerifyMode::None {
            String::new()
        } else if cargo_timed_out {
            format!(
                " Diagnostics (LSP-only on touched files — incomplete; cargo check timed out >{verify_timeout_secs_note}s; run build(action=\"check\") for cross-file/test checks): {error_count} error(s), {warning_count} warning(s)."
            )
        } else if verified {
            format!(" Diagnostics: {error_count} error(s), {warning_count} warning(s).{other_note}")
        } else {
            " (rust-analyzer warming; run verify(scope=\"changed\") to check diagnostics)".to_string()
        };

        let mut data = json!({
            "mode": "applied",
            "undoId": undo_id,
            "files": rel_files,
            "diffs": diffs,
            "errors": error_count,
            "warnings": warning_count,
            "verified": verified && !cargo_timed_out,
        });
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
        if !hints.is_empty() {
            data["hints"] = json!(hints);
        }

        AgentResult::ok(
            format!("Applied {label}.{import_note}{verify_note}"),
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
            tokio::fs::read_to_string(&full_path).await.unwrap_or_default()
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
                            .find(|p| p.is_file());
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

    pub(crate) async fn run_bounded_cargo_check_for_changed(
        &self,
        rel_files: &[String],
        changed_rel_set: &HashSet<String>,
    ) -> CargoCheckOutcome {
        self.run_bounded_cargo_check_for_changed_timeout(rel_files, changed_rel_set, 22)
            .await
    }

    pub(crate) async fn run_bounded_cargo_check_for_changed_timeout(
        &self,
        rel_files: &[String],
        changed_rel_set: &HashSet<String>,
        timeout_secs: u64,
    ) -> CargoCheckOutcome {
        if !self.inner.workspace_root.join("Cargo.toml").is_file() {
            return CargoCheckOutcome::Unavailable;
        }
        let mut crate_names: Vec<String> = Vec::new();
        let mut seen_crates: HashSet<String> = HashSet::new();
        for rf in rel_files {
            if let Some(cr) = self.find_owning_crate(rf).await {
                if seen_crates.insert(cr.name.clone()) {
                    crate_names.push(cr.name);
                }
            }
        }

        let mut args = vec!["check".to_string(), "--message-format=json".to_string()];
        if rel_files.iter().any(|rf| {
            let norm = rf.replace('\\', "/");
            norm.starts_with("tests/") || norm.contains("/tests/")
        }) {
            args.push("--tests".to_string());
        }
        for name in &crate_names {
            args.push("-p".to_string());
            args.push(name.clone());
        }

        let mut cmd = Command::new("cargo");
        cmd.current_dir(&self.inner.workspace_root)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let output = match tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(_)) => return CargoCheckOutcome::Unavailable,
            Err(_) => return CargoCheckOutcome::TimedOut,
        };

        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed = parse_cargo_json_diagnostics(&stdout);
        let mut changed_diags = Vec::new();
        let mut other_errors = 0usize;
        for d in parsed {
            let file_norm = d
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .replace('\\', "/")
                .to_ascii_lowercase();
            let in_changed = changed_rel_set
                .iter()
                .any(|c| file_norm == *c || file_norm.ends_with(&format!("/{c}")) || c.ends_with(&format!("/{file_norm}")));
            if in_changed {
                changed_diags.push(d);
            } else if d
                .get("severity")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("error"))
            {
                other_errors += 1;
            }
        }
        CargoCheckOutcome::Completed {
            changed_diags,
            other_errors,
        }
    }

    async fn try_get_warm_lsp_briefly(&self) -> Option<RustLspClient> {
        if let Some(c) = self.current_lsp_or_respawn() {
            if c.is_warm() {
                return Some(c);
            }
            if c.wait_for_warm(Duration::from_secs(4)).await {
                return Some(c);
            }
        }
        None
    }

    /// Queries `rust-analyzer` for unresolved types/symbols on edited lines (and any reported diagnostics)
    /// and applies ONLY unambiguous single-candidate `"Import ..."` code actions (max 6 passes).
    async fn auto_import_unresolved_in_file(
        &self,
        client: &RustLspClient,
        full_path: &Path,
        initial_text: &str,
        initial_changed_lines: &[usize],
    ) -> (String, Vec<String>, Vec<String>) {
        let mut text = initial_text.to_string();
        let mut added = Vec::new();
        let mut ambiguous = Vec::new();
        let mut seen_ambig = HashSet::new();
        let mut probed_idents = HashSet::new();
        let mut line_shift: isize = 0;

        for _pass in 0..6 {
            let Ok((uri, _)) = client.sync_document(full_path).await else {
                break;
            };
            let raw_diags = client
                .get_raw_diagnostics(full_path)
                .await
                .unwrap_or_default();

            // Build candidate probe ranges: (1) unresolved diagnostics, (2) UpperCamelCase type/trait
            // identifiers on newly edited lines (rust-analyzer pull diagnostics omit rustc E0412/E0425,
            // while textDocument/codeAction resolves `Import ...` assists in ~5ms from the AST!).
            let mut probes: Vec<(Value, Vec<Value>, Option<String>)> = Vec::new();
            for diag in raw_diags.iter().filter(|d| is_unresolved_rust_diag(d)) {
                if let Some(range) = diag.get("range") {
                    probes.push((range.clone(), vec![diag.clone()], None));
                }
            }
            let text_lines: Vec<&str> = text.lines().collect();
            for &orig_line_1 in initial_changed_lines {
                let shifted = (orig_line_1 as isize + line_shift).max(1) as usize;
                let Some(line_str) = text_lines.get(shifted.saturating_sub(1)) else {
                    continue;
                };
                for (start_col, end_col, ident) in extract_import_candidate_idents(line_str) {
                    if !probed_idents.insert(ident.clone()) {
                        continue;
                    }
                    let zero_line = shifted.saturating_sub(1);
                    probes.push((
                        json!({
                            "start": { "line": zero_line, "character": start_col },
                            "end": { "line": zero_line, "character": end_col },
                        }),
                        Vec::new(),
                        Some(ident),
                    ));
                }
            }

            if probes.is_empty() {
                break;
            }

            let mut applied_this_pass = false;
            for (range, diag_ctx, _ident) in probes {
                let Ok(resp) = client
                    .send_request(
                        "textDocument/codeAction",
                        Some(json!({
                            "textDocument": { "uri": uri },
                            "range": range,
                            "context": { "diagnostics": diag_ctx },
                        })),
                    )
                    .await
                else {
                    continue;
                };
                let Some(actions) = resp.as_array() else {
                    continue;
                };
                let import_actions: Vec<&Value> = actions
                    .iter()
                    .filter(|a| {
                        a.get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|t| t.starts_with("Import "))
                    })
                    .collect();

                if import_actions.len() > 1 {
                    for a in import_actions {
                        if let Some(t) = a.get("title").and_then(Value::as_str) {
                            if seen_ambig.insert(t.to_string()) {
                                ambiguous.push(t.to_string());
                            }
                        }
                    }
                    continue;
                }

                if let Some(&chosen) = import_actions.first() {
                    let title = chosen
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Import")
                        .to_string();
                    let edit_val = match chosen.get("edit") {
                        Some(e) if !e.is_null() => e.clone(),
                        _ => match client
                            .send_request("codeAction/resolve", Some(chosen.clone()))
                            .await
                        {
                            Ok(r) => r.get("edit").cloned().unwrap_or(Value::Null),
                            Err(_) => Value::Null,
                        },
                    };
                    let by_file = extract_workspace_edits(&edit_val);
                    if let Some((_, edits)) = by_file.iter().find(|(p, _)| {
                        crate::uri::path_key(p) == crate::uri::path_key(full_path)
                    }) {
                        let prev_line_count = text.lines().count() as isize;
                        let next = apply_lsp_edits(&text, edits);
                        if next != text {
                            line_shift += next.lines().count() as isize - prev_line_count;
                            text = next;
                            added.push(title);
                            if self
                                .write_files_atomically(&[(full_path.to_path_buf(), text.clone())], Some(client))
                                .await
                                .is_ok()
                            {
                                applied_this_pass = true;
                                break;
                            }
                        }
                    }
                }
            }

            if !applied_this_pass {
                break;
            }
        }

        (text, added, ambiguous)
    }

    async fn try_lsp_format_file(
        &self,
        client: &RustLspClient,
        full_path: &Path,
        current_text: &str,
    ) -> Option<String> {
        let (uri, _) = client.sync_document(full_path).await.ok()?;
        let resp = client
            .send_request(
                "textDocument/formatting",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "options": { "tabSize": 4, "insertSpaces": true },
                })),
            )
            .await
            .ok()?;
        let edits: Vec<LspTextEdit> = resp
            .as_array()?
            .iter()
            .filter_map(parse_lsp_text_edit)
            .collect();
        if edits.is_empty() {
            return None;
        }
        Some(apply_lsp_edits(current_text, &edits))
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

fn parse_semantic_edit_specs(
    op: &str,
    default_target: &str,
    params: &Value,
) -> Result<Vec<SemanticEditSpec>, String> {
    if let Some(edits_arr) = params
        .get("edits")
        .or_else(|| params.get("arguments").and_then(|a| a.get("edits")))
        .and_then(Value::as_array)
    {
        if edits_arr.is_empty() {
            let has_single_payload = get_arg_str(params, "oldText").is_some()
                || get_arg_str(params, "old_text").is_some()
                || get_arg_str(params, "code").is_some()
                || get_arg_str(params, "newText").is_some()
                || get_arg_str(params, "new_text").is_some()
                || get_arg_str(params, "content").is_some();
            if !has_single_payload {
                return Err("arguments.edits must not be empty.".to_string());
            }
        } else {
            let mut specs = Vec::with_capacity(edits_arr.len());
            for (idx, item) in edits_arr.iter().enumerate() {
                if !item.is_object() {
                    return Err(format!("arguments.edits[{idx}] must be an object."));
                }
                let item_target = item
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_target);
                if item_target.is_empty() {
                    return Err(format!(
                        "arguments.edits[{idx}] requires a target (or top-level target)."
                    ));
                }
                let spec = parse_single_edit_spec(op, item_target, item)
                    .map_err(|e| format!("arguments.edits[{idx}] ({item_target}): {e}"))?;
                specs.push(spec);
            }
            return Ok(specs);
        }
    }

    if default_target.is_empty() {
        return Err(
            "refactor(operation=\"edit\") requires a target (symbol handle, file::symbol, Type::method, file:start-end, or file path) or arguments.edits."
                .to_string(),
        );
    }
    Ok(vec![parse_single_edit_spec(op, default_target, params)?])
}

fn parse_single_edit_spec(
    op: &str,
    target: &str,
    obj: &Value,
) -> Result<SemanticEditSpec, String> {
    let old_text = get_arg_str(obj, "oldText")
        .or_else(|| get_arg_str(obj, "old_text"))
        .map(ToString::to_string);
    let code = get_arg_str(obj, "code")
        .or_else(|| get_arg_str(obj, "newText"))
        .or_else(|| get_arg_str(obj, "new_text"))
        .or_else(|| get_arg_str(obj, "content"))
        .map(ToString::to_string);

    let mut explicit_pos = get_arg_str(obj, "position")
        .or_else(|| get_arg_str(obj, "action"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if explicit_pos.is_none() && op == "add_member" {
        explicit_pos = Some("add_member".to_string());
    }
    let create = parse_bool_arg(obj, "create", false)
        || matches!(explicit_pos.as_deref(), Some("create" | "create_file"))
        || op == "create_file";
    let overwrite = parse_bool_arg(obj, "overwrite", false);
    let register_mod = parse_bool_arg(obj, "registerMod", true);
    let pub_mod = parse_bool_arg(obj, "pubMod", true);

    if old_text.is_none() && code.as_deref().is_none_or(|c| c.trim().is_empty()) {
        return Err(
            "refactor(operation=\"edit\") requires arguments.code (or arguments.oldText + arguments.newText)."
                .to_string(),
        );
    }
    if old_text.is_some() && code.is_none() {
        return Err(
            "refactor(operation=\"edit\") with arguments.oldText requires arguments.newText (or arguments.code)."
                .to_string(),
        );
    }

    Ok(SemanticEditSpec {
        target: target.to_string(),
        old_text,
        code,
        explicit_pos,
        create,
        overwrite,
        register_mod,
        pub_mod,
    })
}

pub(crate) enum CargoCheckOutcome {
    Completed {
        changed_diags: Vec<Value>,
        other_errors: usize,
    },
    TimedOut,
    Unavailable,
}

fn parse_verify_mode(params: &Value) -> VerifyMode {
    let raw = params
        .get("verify")
        .or_else(|| params.get("arguments").and_then(|a| a.get("verify")));
    match raw {
        Some(Value::Bool(false)) => VerifyMode::None,
        Some(Value::Bool(true)) | None => VerifyMode::Full,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "false" | "0" | "no" | "none" | "off" => VerifyMode::None,
            "lsp" | "fast" => VerifyMode::LspOnly,
            _ => VerifyMode::Full,
        },
        _ => VerifyMode::Full,
    }
}

fn is_valid_rust_mod_ident(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn insert_rust_mod_declaration(parent_src: &str, mod_name: &str, is_pub: bool) -> String {
    let needle = format!("mod {mod_name};");
    if parent_src
        .lines()
        .any(|l| l.split("//").next().unwrap_or("").trim().ends_with(&needle))
    {
        return parent_src.to_string();
    }

    let line_ending = if parent_src.contains("\r\n") { "\r\n" } else { "\n" };
    let decl = if is_pub {
        format!("pub mod {mod_name};")
    } else {
        format!("mod {mod_name};")
    };
    let mut lines: Vec<String> = parent_src
        .replace("\r\n", "\n")
        .lines()
        .map(ToString::to_string)
        .collect();

    // Insert alphabetically among existing top-level `mod ...;` declarations, or right after top-level `#!` / `//!`.
    let mod_indices: Vec<(usize, String)> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, l)| {
            let t = l.trim();
            let rest = t
                .strip_prefix("pub mod ")
                .or_else(|| t.strip_prefix("mod "))?;
            let ident = rest.strip_suffix(';')?.trim();
            if is_valid_rust_mod_ident(ident) {
                Some((i, ident.to_string()))
            } else {
                None
            }
        })
        .collect();

    let insert_idx = if !mod_indices.is_empty() {
        mod_indices
            .iter()
            .find(|(_, existing)| existing.as_str() > mod_name)
            .map(|(i, _)| *i)
            .unwrap_or_else(|| mod_indices.last().map(|(i, _)| *i + 1).unwrap_or(0))
    } else {
        let mut idx = 0usize;
        while idx < lines.len() {
            let t = lines[idx].trim();
            if t.is_empty() || t.starts_with("//!") || t.starts_with("#![") {
                idx += 1;
            } else {
                break;
            }
        }
        idx
    };

    lines.insert(insert_idx, decl);
    let mut out = lines.join(line_ending);
    out.push_str(line_ending);
    out
}

struct ResolvedRustEditTarget {
    full_path: PathBuf,
    rel_path: String,
    explicit_range: Option<(usize, usize)>,
    span_lines: Option<(usize, usize)>,
    kind: Option<String>,
    symbol_name: Option<String>,
}

fn parse_bool_arg(params: &Value, key: &str, default: bool) -> bool {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        _ => default,
    }
}

fn parse_edit_line_range(target: &str) -> Option<(&str, usize, usize)> {
    let colon = target.rfind(':')?;
    if colon <= 1 {
        return None;
    }
    let file_part = &target[..colon];
    let range_part = &target[colon + 1..];
    if let Some((a, b)) = range_part.split_once('-') {
        let s: usize = a.parse().ok()?;
        let e: usize = b.parse().ok()?;
        if s >= 1 && e >= s {
            return Some((file_part, s, e));
        }
    } else if let Ok(line) = range_part.parse::<usize>() {
        if line >= 1 {
            return Some((file_part, line, line));
        }
    }
    None
}

fn collect_changed_line_numbers(before: &str, after: &str) -> Vec<usize> {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    // Skip matching prefix and suffix so line insertions do not flag the rest of the file.
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let end = new_lines.len().saturating_sub(suffix);
    ((prefix + 1)..=end).take(80).collect()
}

fn extract_import_candidate_idents(line: &str) -> Vec<(u32, u32, String)> {
    const PRELUDE: &[&str] = &[
        "Self", "String", "Vec", "Option", "Result", "Box", "Some", "None", "Ok", "Err",
        "Copy", "Clone", "Debug", "Default", "Drop", "Send", "Sync", "Sized", "Unpin",
        "Fn", "FnMut", "FnOnce", "Iterator", "IntoIterator", "ExactSizeIterator",
        "From", "Into", "TryFrom", "TryInto", "AsRef", "AsMut", "ToString", "ToOwned",
        "PartialEq", "Eq", "PartialOrd", "Ord", "Hash",
    ];
    let code_part = line.split("//").next().unwrap_or(line);
    let mut out = Vec::new();
    let mut in_str = false;
    let mut escaped = false;
    let bytes = code_part.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b.is_ascii_uppercase() {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &code_part[start..i];
            // Skip ALL_CAPS constants and already-qualified paths (`::Ident` or `mod::Ident`).
            let prev_is_colon = start >= 2 && &code_part[start - 2..start] == "::";
            let has_lower = ident.bytes().any(|c| c.is_ascii_lowercase());
            if !prev_is_colon && has_lower && !PRELUDE.contains(&ident) {
                let start_col = crate::protocol::byte_col_to_utf16(code_part, start);
                let end_col = crate::protocol::byte_col_to_utf16(code_part, i);
                out.push((start_col, end_col, ident.to_string()));
            }
            continue;
        }
        i += 1;
    }
    out
}

fn is_unresolved_rust_diag(diag: &Value) -> bool {
    let code = diag
        .get("code")
        .and_then(|c| c.as_str().or_else(|| c.get("value").and_then(Value::as_str)))
        .unwrap_or("");
    let msg = diag
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(code, "E0412" | "E0425" | "E0433" | "unresolved-ident" | "unresolved-module" | "unresolved-import")
        || msg.contains("cannot find")
        || msg.contains("not found in this scope")
        || msg.contains("undeclared")
}

fn apply_scoped_text_patch(
    full: &str,
    span_lines: Option<(usize, usize)>,
    old_text: &str,
    new_text: &str,
) -> Result<String, String> {
    let (byte_start, byte_end) = match span_lines {
        Some((s, e)) => line_span_to_bytes(full, s, e)?,
        None => (0, full.len()),
    };
    let slice = &full[byte_start..byte_end];

    let (eff_old, eff_new) = if slice.contains(old_text) {
        (old_text.to_string(), new_text.to_string())
    } else if full.contains("\r\n") && !old_text.contains("\r\n") {
        (
            old_text.replace('\n', "\r\n"),
            new_text.replace("\r\n", "\n").replace('\n', "\r\n"),
        )
    } else {
        (old_text.to_string(), new_text.to_string())
    };

    let Some(first) = slice.find(&eff_old) else {
        let line_ending = if full.contains("\r\n") { "\r\n" } else { "\n" };
        return try_apply_indent_tolerant_patch(
            full,
            byte_start,
            slice,
            old_text,
            new_text,
            line_ending,
        );
    };
    let search_after = first + eff_old.len().max(1);
    if slice[search_after..].contains(&eff_old) {
        return Err(
            "arguments.oldText matched multiple locations inside the target scope; include more surrounding text or narrow the target."
                .to_string(),
        );
    }

    let abs_start = byte_start + first;
    let abs_end = abs_start + eff_old.len();
    let mut out = String::with_capacity(full.len() + eff_new.len());
    out.push_str(&full[..abs_start]);
    out.push_str(&eff_new);
    out.push_str(&full[abs_end..]);
    Ok(out)
}

struct SliceLine<'a> {
    start: usize,
    end: usize,
    end_with_break: usize,
    indent_len: usize,
    trimmed: &'a str,
}

/// Fallback matcher when exact `oldText` fails solely due to uniform base-indentation shift
/// (e.g., patching code right after `add_member` auto-indented it). Requires exact line text,
/// exact relative inner indentation, and a strictly unique match inside the target scope.
fn try_apply_indent_tolerant_patch(
    full: &str,
    byte_start: usize,
    scope_slice: &str,
    old_text: &str,
    new_text: &str,
    line_ending: &str,
) -> Result<String, String> {
    let scope_lines = split_slice_lines(scope_slice);
    let (old_lines, had_trailing_break) = split_pattern_lines(old_text);
    if old_lines.is_empty() || old_lines.len() > scope_lines.len() {
        return Err("arguments.oldText was not found inside the target scope.".to_string());
    }

    let old_trimmed: Vec<&str> = old_lines.iter().map(|l| l.trim()).collect();
    let old_indents: Vec<usize> = old_lines.iter().map(|l| count_leading_indent(l)).collect();
    let Some(old_min_indent) = old_lines
        .iter()
        .enumerate()
        .filter(|(k, _)| !old_trimmed[*k].is_empty())
        .map(|(k, _)| old_indents[k])
        .min()
    else {
        return Err("arguments.oldText was not found inside the target scope.".to_string());
    };

    let mut match_start: Option<usize> = None;
    let mut matched_window_min = 0usize;
    let mut match_count = 0usize;

    for i in 0..=(scope_lines.len() - old_lines.len()) {
        let mut window_min = usize::MAX;
        let mut text_ok = true;
        for k in 0..old_lines.len() {
            let sl = &scope_lines[i + k];
            if old_trimmed[k].is_empty() {
                if !sl.trimmed.is_empty() {
                    text_ok = false;
                    break;
                }
            } else {
                if sl.trimmed != old_trimmed[k] {
                    text_ok = false;
                    break;
                }
                window_min = window_min.min(sl.indent_len);
            }
        }
        if !text_ok || window_min == usize::MAX {
            continue;
        }

        let mut rel_ok = true;
        for k in 0..old_lines.len() {
            if old_trimmed[k].is_empty() {
                continue;
            }
            if scope_lines[i + k].indent_len.saturating_sub(window_min)
                != old_indents[k].saturating_sub(old_min_indent)
            {
                rel_ok = false;
                break;
            }
        }
        if !rel_ok {
            continue;
        }

        match_count += 1;
        match_start = Some(i);
        matched_window_min = window_min;
        if match_count > 1 {
            return Err(
                "arguments.oldText matched multiple locations inside the target scope (after indentation normalization); include more surrounding text or narrow the target."
                    .to_string(),
            );
        }
    }

    let Some(start_idx) = match_start.filter(|_| match_count == 1) else {
        return Err("arguments.oldText was not found inside the target scope.".to_string());
    };

    let mut matched_base_indent = "";
    for k in 0..old_lines.len() {
        if !old_trimmed[k].is_empty() {
            let sl = &scope_lines[start_idx + k];
            matched_base_indent = &scope_slice[sl.start..sl.start + matched_window_min];
            break;
        }
    }

    let replacement = reindent_relative_patch(
        new_text,
        old_min_indent,
        matched_base_indent,
        line_ending,
        had_trailing_break,
    );
    let rel_start = scope_lines[start_idx].start;
    let last_line = &scope_lines[start_idx + old_lines.len() - 1];
    let rel_end = if had_trailing_break {
        last_line.end_with_break
    } else {
        last_line.end
    };

    let abs_start = byte_start + rel_start;
    let abs_end = byte_start + rel_end;
    let mut out = String::with_capacity(full.len() + replacement.len());
    out.push_str(&full[..abs_start]);
    out.push_str(&replacement);
    out.push_str(&full[abs_end..]);
    Ok(out)
}

fn split_slice_lines(text: &str) -> Vec<SliceLine<'_>> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
            pos += 1;
        }
        let end = pos;
        if pos < bytes.len() {
            if bytes[pos] == b'\r' && pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
                pos += 2;
            } else {
                pos += 1;
            }
        }
        let raw = &text[start..end];
        lines.push(SliceLine {
            start,
            end,
            end_with_break: pos,
            indent_len: count_leading_indent(raw),
            trimmed: raw.trim(),
        });
    }
    lines
}

fn split_pattern_lines(text: &str) -> (Vec<String>, bool) {
    let norm = text.replace("\r\n", "\n");
    let (body, trailing) = match norm.strip_suffix('\n') {
        Some(stripped) => (stripped, true),
        None => (norm.as_str(), false),
    };
    if body.is_empty() {
        return (Vec::new(), trailing);
    }
    (body.split('\n').map(ToString::to_string).collect(), trailing)
}

fn count_leading_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count()
}

fn reindent_relative_patch(
    new_text: &str,
    old_base_indent: usize,
    target_base_indent: &str,
    line_ending: &str,
    keep_trailing_break: bool,
) -> String {
    if new_text.is_empty() {
        return String::new();
    }
    let norm = new_text.replace("\r\n", "\n");
    let (body, new_had_trailing) = match norm.strip_suffix('\n') {
        Some(stripped) => (stripped, true),
        None => (norm.as_str(), false),
    };
    let mut out = String::with_capacity(new_text.len() + 32);
    for (idx, line) in body.split('\n').enumerate() {
        if idx > 0 {
            out.push_str(line_ending);
        }
        if line.trim().is_empty() {
            continue;
        }
        let own = count_leading_indent(line);
        let strip = old_base_indent.min(own);
        out.push_str(target_base_indent);
        out.push_str(&line[strip..]);
    }
    if keep_trailing_break || new_had_trailing {
        out.push_str(line_ending);
    }
    out
}

fn apply_line_range_replace(
    full: &str,
    start_line: usize,
    end_line: usize,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let (byte_start, byte_end) = line_span_to_bytes(full, start_line, end_line)?;
    let had_trailing_nl = full[byte_start..byte_end].ends_with('\n');
    let mut replacement = normalize_line_endings(code, line_ending)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if had_trailing_nl {
        replacement.push_str(line_ending);
    }
    let mut out = String::with_capacity(full.len() + replacement.len());
    out.push_str(&full[..byte_start]);
    out.push_str(&replacement);
    out.push_str(&full[byte_end..]);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn apply_rust_node_edit(
    full: &str,
    start_line: usize,
    end_line: usize,
    kind: &str,
    symbol_name: &str,
    position: &str,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = full.lines().collect();
    if start_line == 0 || start_line > lines.len() {
        return Err(format!("Target line {start_line} is out of bounds."));
    }

    match position {
        "add_member" | "append_member" | "append" => {
            // In Rust, methods/associated constants on a `struct` or `enum` belong in `impl <Name>`, NOT inside `struct <Name> { ... }`!
            if matches!(kind, "struct" | "enum") && looks_like_rust_impl_item(code) && !symbol_name.is_empty() {
                if let Some((impl_start, impl_end)) = find_inherent_impl_block(full, symbol_name) {
                    return insert_inside_braced_block(full, impl_start, impl_end, code, line_ending);
                }
                // No inherent impl yet -> create a new `impl <Name> { ... }` block right after the type!
                let outer_indent = leading_indent(lines[start_line - 1]);
                let member_indent = format!("{outer_indent}    ");
                let body = reindent_block(code, &member_indent, line_ending);
                let impl_block = format!(
                    "{outer_indent}impl {symbol_name} {{{line_ending}{body}{line_ending}{outer_indent}}}"
                );
                return insert_after_lines(full, end_line, &impl_block, line_ending);
            }
            insert_inside_braced_block(full, start_line, end_line, code, line_ending)
        }
        "insert_after" | "after" => {
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            insert_after_lines(full, end_line, &block, line_ending)
        }
        "insert_before" | "before" => {
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            let (byte_start, _) = line_span_to_bytes(full, start_line, start_line)?;
            let mut out = String::with_capacity(full.len() + block.len() + 8);
            out.push_str(&full[..byte_start]);
            out.push_str(&block);
            out.push_str(line_ending);
            out.push_str(line_ending);
            out.push_str(&full[byte_start..]);
            Ok(out)
        }
        "replace" => {
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            apply_line_range_replace(full, start_line, end_line, &block, line_ending)
        }
        other => Err(format!(
            "Unsupported edit position '{other}'. Use: replace, add_member, insert_before, insert_after."
        )),
    }
}

fn looks_like_rust_impl_item(code: &str) -> bool {
    for line in code.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("#[") {
            continue;
        }
        return t.starts_with("fn ")
            || t.starts_with("async fn ")
            || t.starts_with("unsafe fn ")
            || t.starts_with("const fn ")
            || t.starts_with("pub fn ")
            || t.starts_with("pub async fn ")
            || t.starts_with("pub const ")
            || t.starts_with("pub(")
            || t.starts_with("const ")
            || t.starts_with("type ");
    }
    false
}

fn find_inherent_impl_block(content: &str, type_name: &str) -> Option<(usize, usize)> {
    let decls = parse_declarations(content);
    let lines: Vec<&str> = content.lines().collect();
    for d in decls {
        if d.kind != "impl" {
            continue;
        }
        let header = lines.get(d.start_line.saturating_sub(1)).copied().unwrap_or("").trim();
        if header.contains(" for ") {
            continue; // Skip trait impls; only insert methods into inherent `impl Type` blocks.
        }
        if d.name == type_name || d.name.starts_with(&format!("{type_name}<")) {
            return Some((d.start_line, d.end_line));
        }
    }
    None
}

fn insert_inside_braced_block(
    full: &str,
    start_line: usize,
    end_line: usize,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = full.lines().collect();
    let end_idx = end_line.min(lines.len());
    if end_idx < start_line {
        return Err("Target block has no closing brace for position='add_member'.".to_string());
    }
    let close_line_text = lines[end_idx - 1];
    if !close_line_text.contains('}') {
        return Err(
            "Target declaration does not end with '}' for position='add_member'; use position='replace' or 'insert_after'."
                .to_string(),
        );
    }

    let outer_indent = leading_indent(lines[start_line - 1]);
    let member_indent = format!("{outer_indent}    ");
    let block = reindent_block(code, &member_indent, line_ending);

    let (close_byte_start, _) = line_span_to_bytes(full, end_idx, end_idx)?;
    let has_body_lines = (start_line..end_idx.saturating_sub(1))
        .any(|l| !lines[l].trim().is_empty());
    let prev_blank = end_idx >= 2 && lines[end_idx - 2].trim().is_empty();
    let prefix = if has_body_lines && !prev_blank {
        line_ending
    } else {
        ""
    };

    let mut out = String::with_capacity(full.len() + block.len() + 16);
    out.push_str(&full[..close_byte_start]);
    out.push_str(prefix);
    out.push_str(&block);
    out.push_str(line_ending);
    out.push_str(&full[close_byte_start..]);
    Ok(out)
}

fn insert_after_lines(
    full: &str,
    end_line: usize,
    block: &str,
    line_ending: &str,
) -> Result<String, String> {
    let (_, byte_end) = line_span_to_bytes(full, end_line, end_line)?;
    let needs_nl = byte_end == full.len() && !full.ends_with('\n');
    let mut out = String::with_capacity(full.len() + block.len() + 16);
    out.push_str(&full[..byte_end]);
    if needs_nl {
        out.push_str(line_ending);
    }
    out.push_str(line_ending);
    out.push_str(block);
    out.push_str(line_ending);
    out.push_str(&full[byte_end..]);
    Ok(out)
}

fn append_to_file(full: &str, code: &str, line_ending: &str) -> String {
    let block = normalize_line_endings(code, line_ending)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    let mut out = full.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(line_ending);
    }
    if !out.trim().is_empty() {
        out.push_str(line_ending);
    }
    out.push_str(&block);
    out.push_str(line_ending);
    out
}

fn line_span_to_bytes(full: &str, start_line: usize, end_line: usize) -> Result<(usize, usize), String> {
    if start_line == 0 || end_line < start_line {
        return Err(format!("Invalid line span {start_line}-{end_line}."));
    }
    let mut current_line = 1usize;
    let mut start_byte: Option<usize> = None;
    let mut end_byte: Option<usize> = None;
    let mut offset = 0usize;

    for segment in full.split_inclusive('\n') {
        if current_line == start_line {
            start_byte = Some(offset);
        }
        offset += segment.len();
        if current_line == end_line {
            end_byte = Some(offset);
            break;
        }
        current_line += 1;
    }

    if start_byte.is_none() && current_line == start_line && offset == full.len() {
        start_byte = Some(full.len());
    }
    let s = start_byte.ok_or_else(|| format!("Start line {start_line} exceeds file line count."))?;
    let e = end_byte.unwrap_or(full.len());
    Ok((s, e))
}

fn leading_indent(line: &str) -> String {
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn normalize_line_endings(text: &str, line_ending: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', line_ending)
}

fn reindent_block(raw_code: &str, target_indent: &str, line_ending: &str) -> String {
    let normalized = raw_code.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    let (Some(first), Some(last)) = (first, last) else {
        return String::new();
    };
    let slice = &lines[first..=last];
    let min_indent = slice
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|b| *b == b' ' || *b == b'\t').count())
        .min()
        .unwrap_or(0);

    let mut out = String::new();
    for (idx, line) in slice.iter().enumerate() {
        if idx > 0 {
            out.push_str(line_ending);
        }
        if line.trim().is_empty() {
            continue;
        }
        out.push_str(target_indent);
        out.push_str(&line[min_indent.min(line.len())..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indent_tolerant_patch_shifts_reindented_replacement_and_rejects_ambiguity() {
        let src = "fn demo() {\r\n        let a = 1;\r\n        if a > 0 {\r\n            println!(\"{a}\");\r\n        }\r\n}\r\n";
        // Caller passes 4-space base indent instead of 8-space base indent.
        let old = "    let a = 1;\n    if a > 0 {\n        println!(\"{a}\");\n    }";
        let new = "    let a = 2;\n    if a > 1 {\n        println!(\"updated {a}\");\n    }";
        let patched = apply_scoped_text_patch(src, None, old, new).expect("indent-tolerant match should succeed");
        assert!(patched.contains("        let a = 2;\r\n        if a > 1 {\r\n            println!(\"updated {a}\");\r\n        }\r\n"));

        // Duplicate matching blocks MUST be rejected rather than patching the wrong one.
        let dup = "fn a() {\n        let x = 1;\n}\nfn b() {\n        let x = 1;\n}\n";
        let err = apply_scoped_text_patch(dup, None, "    let x = 1;", "    let x = 2;")
            .expect_err("ambiguous indent-tolerant match must fail");
        assert!(err.contains("multiple locations"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn batch_edit_applies_atomically_across_files_and_reverts_cleanly_on_error_or_undo() {
        let tmp = std::env::temp_dir().join(format!(
            "semantic-rust-batch-edit-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("Cargo.toml"),
            "[package]\nname = \"batch_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let lib_rs = tmp.join("src/lib.rs");
        let extra_rs = tmp.join("src/extra.rs");
        std::fs::write(
            &lib_rs,
            "pub mod extra;\n\npub struct Counter {\n    pub n: i32,\n}\n\nimpl Counter {\n    pub fn get(&self) -> i32 {\n        self.n\n    }\n}\n",
        )
        .unwrap();
        std::fs::write(&extra_rs, "pub fn helper() -> i32 {\n    1\n}\n").unwrap();

        let backend = RustWorkspaceBackend::new(tmp.join("Cargo.toml"));

        // 1. Atomic failure: edit #2 fails -> edit #1 MUST NOT touch disk!
        let fail_res = backend
            .refactor_semantic_edit(
                "edit",
                "",
                &json!({
                    "arguments": {
                        "autoImport": false,
                        "verify": false,
                        "edits": [
                            { "target": "src/extra.rs", "oldText": "    1", "newText": "    42" },
                            { "target": "src/lib.rs", "oldText": "DOES_NOT_EXIST", "newText": "nope" }
                        ]
                    }
                }),
                "apply",
            )
            .await;
        assert_eq!(fail_res.status, "error");
        assert!(fail_res.summary.contains("Edit [2/2]"));
        assert!(std::fs::read_to_string(&extra_rs).unwrap().contains("    1"));

        // 2. Multi-file + multi-edit-same-file atomic batch with indent-tolerant patch!
        let ok_res = backend
            .refactor_semantic_edit(
                "edit",
                "",
                &json!({
                    "arguments": {
                        "autoImport": false,
                        "verify": false,
                        "edits": [
                            { "target": "src/lib.rs::Counter", "position": "add_member", "code": "pub fn inc(&mut self) {\n    self.n += 1;\n}" },
                            { "target": "src/lib.rs", "position": "add_member", "code": "#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() { assert_eq!(1, 1); }\n}" },
                            { "target": "src/extra.rs", "oldText": "  1", "newText": "  99" }
                        ]
                    }
                }),
                "apply",
            )
            .await;
        assert_eq!(ok_res.status, "ok", "batch failed: {}", ok_res.summary);
        let lib_after = std::fs::read_to_string(&lib_rs).unwrap();
        let extra_after = std::fs::read_to_string(&extra_rs).unwrap();
        assert!(lib_after.contains("pub fn inc(&mut self)"));
        assert!(lib_after.contains("fn smoke()"));
        assert!(extra_after.contains("    99"), "indent-tolerant patch should preserve 4-space indent: {extra_after}");

        // 3. Single undoId reverts BOTH files cleanly!
        let undo_id = ok_res
            .data
            .as_ref()
            .and_then(|d| d.get("undoId"))
            .and_then(Value::as_str)
            .expect("undoId");
        let undo_res = backend.handle_refactor(&json!({ "operation": "undo", "target": undo_id })).await;
        assert_eq!(undo_res.status, "ok", "undo failed: {}", undo_res.summary);
        assert!(!std::fs::read_to_string(&lib_rs).unwrap().contains("pub fn inc"));
        assert!(std::fs::read_to_string(&extra_rs).unwrap().contains("    1"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn wave4_create_file_registers_pub_mod_catches_rustc_type_error_and_undoes() {
        let tmp = std::env::temp_dir().join(format!(
            "semantic-rust-w4-create-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        std::fs::write(
            tmp.join("Cargo.toml"),
            "[package]\nname = \"w4_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let lib_rs = tmp.join("src/lib.rs");
        let orig_lib = "pub mod zebra;\n\npub fn root_ok() -> i32 {\n    1\n}\n";
        std::fs::write(&lib_rs, orig_lib).unwrap();
        std::fs::write(tmp.join("src/zebra.rs"), "pub fn z() -> i32 { 0 }\n").unwrap();

        let backend = RustWorkspaceBackend::new(tmp.join("Cargo.toml"));

        // 1. Create `src/alpha.rs` with auto `pub mod alpha;` sorted before `pub mod zebra;` + honest rustc check!
        let create_res = backend
            .handle_refactor(&json!({
                "operation": "edit",
                "target": "src/alpha.rs",
                "mode": "apply",
                "arguments": {
                    "create": true,
                    "autoImport": false,
                    "code": "pub fn answer() -> i32 {\n    42\n}"
                }
            }))
            .await;
        assert_eq!(create_res.status, "ok", "create failed: {}", create_res.summary);
        let alpha_rs = tmp.join("src/alpha.rs");
        assert!(alpha_rs.is_file(), "alpha.rs must exist");
        let lib_after = std::fs::read_to_string(&lib_rs).unwrap();
        assert!(lib_after.starts_with("pub mod alpha;\npub mod zebra;"), "pub mod alpha must sort before zebra: {lib_after}");
        assert_eq!(create_res.data.as_ref().unwrap()["errors"], 0);
        assert_eq!(create_res.data.as_ref().unwrap()["verified"], true);

        // 2. Single undo removes `src/alpha.rs` AND restores `src/lib.rs`!
        let undo_id = create_res.data.as_ref().unwrap()["undoId"].as_str().unwrap().to_string();
        let undo_res = backend
            .handle_refactor(&json!({ "operation": "undo", "target": undo_id }))
            .await;
        assert_eq!(undo_res.status, "ok", "undo failed: {}", undo_res.summary);
        assert!(!alpha_rs.exists(), "undo must delete newly created alpha.rs");
        assert_eq!(std::fs::read_to_string(&lib_rs).unwrap(), orig_lib);

        // 3. Honest rustc verification catches E0308 type mismatch immediately after refactor(edit)!
        let bad_edit = backend
            .handle_refactor(&json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "mode": "apply",
                "arguments": {
                    "autoImport": false,
                    "oldText": "    1",
                    "newText": "    \"not_an_i32\""
                }
            }))
            .await;
        assert_eq!(bad_edit.status, "ok");
        let bad_data = bad_edit.data.as_ref().unwrap();
        assert_eq!(bad_data["verified"], true);
        assert!(bad_data["errors"].as_u64().unwrap_or(0) >= 1, "rustc check must catch E0308: {bad_data}");
        let diags_str = bad_data["diagnostics"].to_string();
        assert!(diags_str.contains("E0308"), "expected E0308 in diagnostics: {diags_str}");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn empty_edits_array_falls_through_when_single_payload_present() {
        let params = json!({
            "arguments": {
                "edits": [],
                "oldText": "fn a() {}",
                "newText": "fn b() {}"
            }
        });
        let specs = parse_semantic_edit_specs("edit", "src/lib.rs", &params)
            .expect("empty edits array with oldText/newText must fall through");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].target, "src/lib.rs");
        assert_eq!(specs[0].old_text.as_deref(), Some("fn a() {}"));
        assert_eq!(specs[0].code.as_deref(), Some("fn b() {}"));

        let empty_only = json!({ "arguments": { "edits": [] } });
        let err = parse_semantic_edit_specs("edit", "src/lib.rs", &empty_only)
            .err()
            .expect("empty edits array without single payload must fail");
        assert!(err.contains("must not be empty"), "unexpected error: {err}");
    }
}
