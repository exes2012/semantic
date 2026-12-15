use std::collections::HashSet;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;

use crate::backend::RustWorkspaceBackend;
use crate::cargo::parse_cargo_json_diagnostics;
use crate::lsp::RustLspClient;
use crate::protocol::{apply_lsp_edits, extract_workspace_edits, parse_lsp_text_edit, LspTextEdit};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;


pub(crate) enum CargoCheckOutcome {
    Completed {
        changed_diags: Vec<Value>,
        other_errors: usize,
    },
    TimedOut,
    Unavailable,
}

impl RustWorkspaceBackend {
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

    pub(super) async fn try_get_warm_lsp_briefly(&self) -> Option<RustLspClient> {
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
    pub(super) async fn auto_import_unresolved_in_file(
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

    pub(super) async fn try_lsp_format_file(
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
}

pub(super) fn collect_changed_line_numbers(before: &str, after: &str) -> Vec<usize> {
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
