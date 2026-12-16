use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;

use crate::backend::RustWorkspaceBackend;
use crate::cargo::{cargo_binary, parse_cargo_json_diagnostics};
use crate::lsp::RustLspClient;
use crate::process_exec::{resolve_pipe_grace, run_bounded_command};
use crate::protocol::{apply_lsp_edits, parse_lsp_text_edit, LspTextEdit};


pub(super) const DEFAULT_VERIFY_TIMEOUT_SECS: u64 = 22;

#[cfg(any(test, debug_assertions))]
tokio::task_local! {
    static TEST_VERIFY_TIMEOUT_MS: Option<u64>;
}

#[cfg(any(test, debug_assertions))]
#[doc(hidden)]
pub async fn scope_test_verify_timeout_ms<F: std::future::Future>(
    ms: Option<u64>,
    fut: F,
) -> F::Output {
    TEST_VERIFY_TIMEOUT_MS.scope(ms, fut).await
}

#[cfg(any(test, debug_assertions))]
fn resolve_test_verify_timeout_override() -> Option<Duration> {
    let ms = TEST_VERIFY_TIMEOUT_MS
        .try_with(|v| *v)
        .ok()
        .flatten()
        .or_else(|| {
            std::env::var("SEMANTIC_TEST_VERIFY_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
        })?;
    Some(Duration::from_millis(ms.clamp(50, 120_000)))
}

pub(super) fn parse_verify_timeout_secs(params: &Value) -> u64 {
    params
        .get("verifyTimeoutSec")
        .or_else(|| params.get("arguments").and_then(|a| a.get("verifyTimeoutSec")))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .map(|s| s.clamp(5, 120))
        .unwrap_or(DEFAULT_VERIFY_TIMEOUT_SECS)
}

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
        self.run_bounded_cargo_check_for_changed_timeout(
            rel_files,
            changed_rel_set,
            DEFAULT_VERIFY_TIMEOUT_SECS,
        )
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

        let mut cmd = Command::new(cargo_binary());
        cmd.current_dir(&self.inner.workspace_root).args(&args);

        #[cfg(any(test, debug_assertions))]
        let wait_timeout =
            resolve_test_verify_timeout_override().unwrap_or_else(|| Duration::from_secs(timeout_secs));
        #[cfg(not(any(test, debug_assertions)))]
        let wait_timeout = Duration::from_secs(timeout_secs);

        let output = match run_bounded_command(
            cmd,
            wait_timeout,
            resolve_pipe_grace(),
        )
        .await
        {
            Ok(out) => out,
            Err(e) => {
                eprintln!("[rust-backend] post-edit cargo check failed to launch: {e}");
                return CargoCheckOutcome::Unavailable;
            }
        };
        if output.timed_out {
            return CargoCheckOutcome::TimedOut;
        }

        let parsed = parse_cargo_json_diagnostics(&output.stdout);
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

    /// Returns a warm `rust-analyzer` client for `refactor(edit)` without blocking interactive edits.
    /// In fast `lsp-only` mode waits at most 150 ms so cold/warming workspaces fall through to
    /// background `cargo check` instead of stalling for 4 seconds.
    pub(super) async fn try_get_warm_lsp_for_edit(&self, fast_lsp_only: bool) -> Option<RustLspClient> {
        if let Some(c) = self.current_lsp_or_respawn() {
            if c.is_warm() {
                return Some(c);
            }
            let wait = if fast_lsp_only {
                Duration::from_millis(150)
            } else {
                Duration::from_secs(4)
            };
            if c.wait_for_warm(wait).await {
                return Some(c);
            }
        }
        None
    }

    pub(super) async fn try_lsp_format_file_timeout(
        &self,
        client: &RustLspClient,
        full_path: &Path,
        current_text: &str,
        timeout: Duration,
    ) -> Option<String> {
        let (uri, _) = tokio::time::timeout(timeout, client.sync_document(full_path))
            .await
            .ok()?
            .ok()?;
        let resp = client
            .send_request_timeout(
                "textDocument/formatting",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "options": { "tabSize": 4, "insertSpaces": true },
                })),
                timeout,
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

pub(super) fn extract_import_candidate_idents(line: &str) -> Vec<(u32, u32, String)> {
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

pub(super) fn is_unresolved_rust_diag(diag: &Value) -> bool {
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
