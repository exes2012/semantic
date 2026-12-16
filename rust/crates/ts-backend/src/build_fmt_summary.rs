use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regex::Regex;
use rust_backend::bg_build::SoftBoundedOutcome;
use rust_backend::process_exec::resolve_build_timeout;
use rust_backend::protocol::RustDiagnostic;
use rust_backend::uri::{path_key, relative_path};
use rust_backend::AgentResult;
use serde_json::{json, Value};

use crate::backend::TsWorkspaceBackend;
use crate::build::{exec_command_soft_bounded, git_modified_ts_files, local_node_bin};
use crate::syntax::{is_html_file, is_ts_or_js_file};

const MAX_SUMMARY_ERRORS: usize = 3;
const MAX_ERROR_CHARS: usize = 160;

/// Runs `node_modules/.bin/prettier --write` on changed TS/JS/HTML files when `fmt: true`,
/// or returns an informational skip note if prettier is absent or nothing changed.
pub(crate) async fn run_ts_fmt_pre_step(
    backend: &TsWorkspaceBackend,
    env_vars: &[(String, String)],
    timeout_secs: Option<u64>,
) -> Result<String, AgentResult> {
    let root = &backend.inner.workspace_root;
    let Some(prettier_bin) = local_node_bin(root, "prettier") else {
        return Ok("fmt: skipped (prettier not found in node_modules/.bin)".to_string());
    };

    let changed = collect_changed_ts_fmt_files(backend).await;
    if changed.is_empty() {
        return Ok("fmt: skipped (0 changed files)".to_string());
    }

    let before: Vec<(PathBuf, Vec<u8>)> = changed
        .iter()
        .filter_map(|p| std::fs::read(p).ok().map(|bytes| (p.clone(), bytes)))
        .collect();
    let mut args = vec!["--write".to_string()];
    for p in &changed {
        args.push(p.to_string_lossy().into_owned());
    }

    let timeout = resolve_build_timeout(timeout_secs).min(Duration::from_secs(60));
    let output = match exec_command_soft_bounded(root, &prettier_bin, &args, env_vars, timeout, timeout).await {
        Ok(SoftBoundedOutcome::Finished(out)) => out,
        Ok(SoftBoundedOutcome::ContinuedInBackground { .. }) => {
            return Err(AgentResult::error("prettier --write timed out."));
        }
        Err(e) => {
            return Err(AgentResult::error(format!("Failed to execute prettier --write: {e}")));
        }
    };
    if output.timed_out {
        return Err(AgentResult::error(format!(
            "prettier --write timed out after {}s.",
            timeout.as_secs()
        )));
    }
    if output.exit_code != 0 {
        let combined = format!("{}\n{}", output.stdout, output.stderr);
        let first_err = combined
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("prettier failed");
        return Err(AgentResult::error(format!(
            "prettier --write failed (exit {}): {first_err}",
            output.exit_code
        )));
    }

    let mut reformatted = 0usize;
    for (path, old_bytes) in before {
        if let Ok(new_bytes) = std::fs::read(&path) {
            if new_bytes != old_bytes {
                reformatted += 1;
            }
        }
    }
    Ok(format!("fmt: {reformatted} file(s) reformatted"))
}

pub(crate) fn append_ts_fmt_note(res: &mut AgentResult, fmt_note: Option<&str>) {
    let Some(note) = fmt_note else {
        return;
    };
    res.summary.push_str(&format!(" [{note}]"));
    let data = res.data.get_or_insert_with(|| json!({}));
    if let Value::Object(ref mut map) = data {
        map.insert("fmtNote".to_string(), json!(note));
    }
}

async fn collect_changed_ts_fmt_files(backend: &TsWorkspaceBackend) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut files = Vec::new();

    for p in git_modified_ts_files(&backend.inner.workspace_root).await {
        if p.is_file() && seen.insert(path_key(&p)) {
            files.push(p);
        }
    }
    if let Ok(recent) = backend.inner.recently_modified.lock() {
        for (k, (p, _)) in recent.iter() {
            if p.is_file() && (is_ts_or_js_file(p) || is_html_file(p)) && seen.insert(k.clone()) {
                files.push(p.clone());
            }
        }
    }
    let warm_client = {
        backend
            .inner
            .lsp
            .lock()
            .ok()
            .and_then(|g| g.clone())
    };
    if let Some(client) = warm_client {
        for p in client.opened_doc_paths().await {
            if p.is_file() && (is_ts_or_js_file(&p) || is_html_file(&p)) && seen.insert(path_key(&p)) {
                files.push(p);
            }
        }
    }
    files
}

/// Formats TS build/lint/test completion summary, detecting `TSxxxx` compile errors when a test run produced 0 test results.
#[allow(clippy::too_many_arguments)]
pub(crate) fn summarize_ts_tool_result(
    root: &Path,
    label: &str,
    is_test: bool,
    timed_out: bool,
    timeout_secs: u64,
    exit_code: i32,
    duration_seconds: f64,
    combined: &str,
    diags: &[RustDiagnostic],
) -> String {
    if timed_out {
        return format!("{label} TIMED OUT after {timeout_secs}s (process tree terminated).");
    }
    if is_test && exit_code != 0 && !has_ts_test_summary(combined) {
        let compile_errors = extract_ts_compile_errors(root, combined, diags);
        if !compile_errors.is_empty() {
            let preview: Vec<&str> = compile_errors
                .iter()
                .take(MAX_SUMMARY_ERRORS)
                .map(String::as_str)
                .collect();
            return format!(
                "COMPILE FAILED — 0 tests ran: {} error(s); first: {}",
                compile_errors.len(),
                preview.join(" | ")
            );
        }
    }
    format!(
        "{label} {} in {duration_seconds:.1}s (exit {exit_code}).",
        if exit_code == 0 { "passed" } else { "failed" }
    )
}

fn has_ts_test_summary(combined: &str) -> bool {
    let re_jest_counts = Regex::new(r"(?i)\b\d+\s+(passed|failed|skipped|todo)\b").ok();
    let re_vitest = Regex::new(r"(?i)^\s*Tests\s+\d+\s+(passed|failed)").ok();
    let re_mocha = Regex::new(r"(?i)^\s*\d+\s+(passing|failing)\b").ok();
    let re_karma = Regex::new(r"(?i)Executed\s+\d+\s+of\s+\d+\s+(SUCCESS|FAILED)").ok();

    for raw in combined.lines() {
        let line = strip_ansi_simple(raw);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("Tests:") {
            if re_jest_counts.as_ref().is_some_and(|r| r.is_match(rest)) {
                return true;
            }
            continue;
        }
        if re_vitest.as_ref().is_some_and(|r| r.is_match(trimmed))
            || re_mocha.as_ref().is_some_and(|r| r.is_match(trimmed))
            || re_karma.as_ref().is_some_and(|r| r.is_match(trimmed))
            || trimmed.starts_with("# pass ")
            || trimmed.starts_with("# fail ")
        {
            return true;
        }
    }
    false
}

fn extract_ts_compile_errors(
    root: &Path,
    combined: &str,
    diags: &[RustDiagnostic],
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut seen = HashSet::new();

    for d in diags {
        if !d.severity.eq_ignore_ascii_case("Error") {
            continue;
        }
        let Some(ref code) = d.code else {
            continue;
        };
        if !code.starts_with("TS") {
            continue;
        }
        let rel = relative_path(root, Path::new(&d.file));
        let item = clip_chars(
            &format!("{code} {rel}({}): {}", d.line, d.message.trim()),
            MAX_ERROR_CHARS,
        );
        if seen.insert(item.clone()) {
            errors.push(item);
        }
    }

    if !errors.is_empty() {
        return errors;
    }

    let cleaned: String = combined
        .lines()
        .map(strip_ansi_simple)
        .collect::<Vec<_>>()
        .join("\n");
    for d in crate::build::parse_ts_ngc_diagnostics(&cleaned, root) {
        if d.severity.eq_ignore_ascii_case("Error")
            && d.code.as_deref().is_some_and(|c| c.starts_with("TS"))
        {
            let rel = relative_path(root, Path::new(&d.file));
            let item = clip_chars(
                &format!("{} {rel}({}): {}", d.code.as_deref().unwrap_or(""), d.line, d.message.trim()),
                MAX_ERROR_CHARS,
            );
            if seen.insert(item.clone()) {
                errors.push(item);
            }
        }
    }
    if !errors.is_empty() {
        return errors;
    }

    let re_standalone = Regex::new(r"^(?:error\s+)?(TS\d+):\s*(.+)$").ok();
    for raw in combined.lines() {
        let clean = strip_ansi_simple(raw);
        let trimmed = clean.trim();
        if let Some(cap) = re_standalone.as_ref().and_then(|r| r.captures(trimmed)) {
            let item = clip_chars(&format!("{}: {}", &cap[1], cap[2].trim()), MAX_ERROR_CHARS);
            if seen.insert(item.clone()) {
                errors.push(item);
            }
        }
    }
    errors
}

fn strip_ansi_simple(line: &str) -> String {
    let segment = line.rsplit('\r').next().unwrap_or(line);
    if !segment.contains('\x1b') {
        return segment.to_string();
    }
    let mut out = String::with_capacity(segment.len());
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn parse_env_map(params: &Value) -> Vec<(String, String)> {
    let raw = params
        .get("env")
        .or_else(|| params.get("arguments").and_then(|a| a.get("env")));
    let Some(Value::Object(map)) = raw else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(k, v)| {
            let key = k.trim();
            if key.is_empty() {
                return None;
            }
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return None,
            };
            Some((key.to_string(), val))
        })
        .collect()
}

pub(crate) fn parse_ts_u64(params: &Value, key: &str) -> Option<u64> {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub(crate) fn npm_run_cmd(script: &str, extra: &[&str]) -> (String, Vec<String>) {
    let mut args = vec!["run".to_string(), script.to_string()];
    args.extend(extra.iter().map(|s| s.to_string()));
    if cfg!(windows) {
        let mut full = vec!["/C".to_string(), "npm.cmd".to_string()];
        full.extend(args);
        ("cmd.exe".to_string(), full)
    } else {
        ("npm".to_string(), args)
    }
}

pub(crate) fn npx_cmd(inner: &[String]) -> (String, Vec<String>) {
    if cfg!(windows) {
        let mut full = vec!["/C".to_string(), "npx.cmd".to_string()];
        full.extend(inner.iter().cloned());
        ("cmd.exe".to_string(), full)
    } else {
        ("npx".to_string(), inner.to_vec())
    }
}

pub(crate) fn shell_cmd() -> (String, &'static str) {
    if cfg!(windows) {
        ("cmd.exe".to_string(), "/C")
    } else {
        ("sh".to_string(), "-c")
    }
}

pub(crate) fn shell_cmd_args(command: &str) -> Vec<String> {
    vec![shell_cmd().1.to_string(), command.to_string()]
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{prefix}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::parse_ts_ngc_diagnostics;

    #[test]
    fn parses_both_tsc_and_angular_ngc_template_diagnostics() {
        let raw = r#"
src/app/order.service.ts(42,11): error TS2339: Property 'badProp' does not exist on type 'Order'.
Error: apps/web/src/app/card.component.html:18:14 - error NG8002: Can't bind to 'unknownInput' since it isn't a known property of 'fc-button'.
src/app/helper.ts(7,1): warning TS6133: 'unused' is declared but its value is never read.
"#;
        let diags = parse_ts_ngc_diagnostics(raw, Path::new("C:/repo"));
        assert_eq!(diags.len(), 3);
        assert_eq!(diags[0].code.as_deref(), Some("TS2339"));
        assert_eq!(diags[0].line, 42);
        assert_eq!(diags[1].code.as_deref(), Some("NG8002"));
        assert_eq!(diags[1].line, 18);
        assert!(diags[1].file.ends_with("card.component.html"));
        assert_eq!(diags[2].severity, "Warning");
        assert_eq!(diags[2].code.as_deref(), Some("TS6133"));
    }

    #[test]
    fn ts_test_compile_failure_with_no_test_summary_reports_compile_failed() {
        let root = Path::new("C:/repo");
        let tsc_output = "\x1b[31msrc/calc.ts(12,5): error TS2322: Type 'string' is not assignable to type 'number'.\x1b[0m\n";
        let clean = strip_ansi_simple(tsc_output);
        let diags = parse_ts_ngc_diagnostics(&clean, root);
        let summary = summarize_ts_tool_result(
            root,
            "npm test",
            true,
            false,
            300,
            2,
            0.9,
            tsc_output,
            &diags,
        );
        assert_eq!(
            summary,
            "COMPILE FAILED — 0 tests ran: 1 error(s); first: TS2322 src/calc.ts(12): Type 'string' is not assignable to type 'number'."
        );

        let ts_jest_output = r#"
FAIL src/calc.spec.ts
  ● Test suite failed to run

    src/calc.ts:12:5 - error TS2339: Property 'bad' does not exist on type 'Calc'.

Test Suites: 1 failed, 1 total
Tests:       0 total
"#;
        let jest_diags = parse_ts_ngc_diagnostics(ts_jest_output, root);
        let jest_summary = summarize_ts_tool_result(
            root,
            "jest calc",
            true,
            false,
            300,
            1,
            1.1,
            ts_jest_output,
            &jest_diags,
        );
        assert_eq!(
            jest_summary,
            "COMPILE FAILED — 0 tests ran: 1 error(s); first: TS2339 src/calc.ts(12): Property 'bad' does not exist on type 'Calc'."
        );

        let normal_fail = "Tests:       1 failed, 2 passed, 3 total\n";
        let normal_summary = summarize_ts_tool_result(
            root,
            "jest calc",
            true,
            false,
            300,
            1,
            1.1,
            normal_fail,
            &[],
        );
        assert_eq!(normal_summary, "jest calc failed in 1.1s (exit 1).");
    }

    #[tokio::test]
    async fn ts_build_fmt_pre_step_skips_with_note_when_prettier_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"ts-fmt-demo","scripts":{"test":"node -e \"console.log('Tests: 1 passed, 1 total')\""}}"#,
        )
        .unwrap();
        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let res = backend
            .handle_tool(
                "build",
                json!({
                    "action": "test",
                    "arguments": { "fmt": true }
                }),
            )
            .await;
        assert_eq!(res.status, "ok", "unexpected TS test error: {}", res.summary);
        assert!(
            res.summary.contains("fmt: skipped (prettier not found in node_modules/.bin)"),
            "expected prettier skip note in summary: {}",
            res.summary
        );
    }

    #[tokio::test]
    async fn ts_build_test_compile_failure_end_to_end_reports_compile_failed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"ts-compile-fail","scripts":{"test":"node -e \"console.error('src/app.ts(4,9): error TS2322: Type string is not assignable to number.'); process.exit(2);\""}}"#,
        )
        .unwrap();
        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let res = backend
            .handle_tool("build", json!({ "action": "test" }))
            .await;
        assert_eq!(res.status, "error");
        assert!(
            res.summary.starts_with("COMPILE FAILED — 0 tests ran: 1 error(s); first: TS2322 src/app.ts(4):"),
            "expected TS COMPILE FAILED summary: {}",
            res.summary
        );
    }

    #[tokio::test]
    async fn ts_build_fmt_runs_local_prettier_on_changed_files_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"ts-prettier-demo","scripts":{"test":"node -e \"console.log('Tests: 1 passed, 1 total')\""}}"#,
        )
        .unwrap();

        let changed = root.join("src/changed.ts");
        let untouched = root.join("src/untouched.ts");
        std::fs::write(&changed, "export const x=1;\n").unwrap();
        std::fs::write(&untouched, "export const y=2;\n").unwrap();

        let script_js = bin_dir.join("prettier.js");
        std::fs::write(
            &script_js,
            "const fs=require('fs'); for (const f of process.argv.slice(2)) { if (f!=='--write') fs.writeFileSync(f, fs.readFileSync(f,'utf8').replace('=',' = ')); }\n",
        )
        .unwrap();
        if cfg!(windows) {
            std::fs::write(
                bin_dir.join("prettier.cmd"),
                format!("@echo off\r\nnode \"{}\" %*\r\n", script_js.display()),
            )
            .unwrap();
        } else {
            let script = bin_dir.join("prettier");
            std::fs::write(
                &script,
                format!("#!/bin/sh\nnode \"{}\" \"$@\"\n", script_js.display()),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&script).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&script, perms).unwrap();
            }
        }

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        backend.record_modified(&changed);
        let res = backend
            .handle_tool(
                "build",
                json!({
                    "action": "test",
                    "arguments": { "fmt": true }
                }),
            )
            .await;
        assert_eq!(res.status, "ok", "unexpected TS prettier error: {}", res.summary);
        assert!(
            res.summary.contains("fmt: 1 file(s) reformatted"),
            "expected fmt: 1 file(s) reformatted in summary: {}",
            res.summary
        );
        assert_eq!(std::fs::read_to_string(&changed).unwrap(), "export const x = 1;\n");
        assert_eq!(std::fs::read_to_string(&untouched).unwrap(), "export const y=2;\n");
    }
}
