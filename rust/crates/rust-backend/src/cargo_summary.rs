use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Value};

use crate::build_log::store_build_log;
use crate::cargo::parse_cargo_json_diagnostics;
use crate::process_exec::BoundedOutput;
use crate::AgentResult;

const MAX_SUMMARY_ERRORS: usize = 3;
const MAX_ERROR_HEADER_CHARS: usize = 180;
const MAX_LINKER_DETAIL_CHARS: usize = 120;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct TestRunSummary {
    passed: usize,
    failed: usize,
    ignored: usize,
    saw_result_line: bool,
    failed_tests: Vec<String>,
    result_lines: Vec<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CompileFailureDiagnostics {
    pub errors: Vec<String>,
    pub fallback_detail: Option<String>,
}

enum ErrorHeaderKind {
    Diagnostic,
    SummaryFooter,
    None,
}

/// Combines `cargo test` stdout and stderr into a single readable log stream.
pub(crate) fn combine_test_streams(stdout: &str, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        stdout.to_string()
    } else if stdout.trim().is_empty() {
        stderr.to_string()
    } else {
        format!("{stdout}\n--- stderr ---\n{stderr}")
    }
}

/// Counts `(passed, failed, ignored)` totals across `test result:` lines in stdout.
pub(crate) fn count_test_totals(stdout: &str) -> (usize, usize, usize) {
    let parsed = parse_test_output(stdout);
    (parsed.passed, parsed.failed, parsed.ignored)
}

/// Formats the final summary line for a completed `cargo test` execution (sync or background).
pub(crate) fn format_cargo_test_completion_summary(label: &str, output: &BoundedOutput) -> String {
    let parsed = parse_test_output(&output.stdout);
    format_completion_summary_with_parsed(label, output, &parsed).0
}

/// Builds the full `AgentResult` for a completed `cargo test` invocation.
pub(crate) fn build_cargo_test_result(
    scope_label: &str,
    output: &BoundedOutput,
    timeout: Duration,
) -> AgentResult {
    let exit_code = output.exit_code;
    let duration_seconds = output.duration_seconds;
    let stdout = output.stdout.as_str();
    let stderr = output.stderr.as_str();
    let parsed = parse_test_output(stdout);

    let combined: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|l| !l.trim().is_empty())
        .collect();
    let max_tail = 40usize;
    let output_truncated = combined.len() > max_tail;
    let tail_start = combined.len().saturating_sub(max_tail);
    let tail = combined[tail_start..].join("\n");

    let label = format!("cargo test{scope_label}");
    let (summary, compile_diag) = if output.timed_out {
        (
            format!(
                "{label} TIMED OUT after {}s ({} passed, {} failed before kill).",
                timeout.as_secs(),
                parsed.passed,
                parsed.failed
            ),
            None,
        )
    } else {
        format_completion_summary_with_parsed(&label, output, &parsed)
    };

    let mut data = json!({
        "exitCode": exit_code,
        "durationSeconds": duration_seconds,
        "passed": parsed.passed,
        "failed": parsed.failed,
        "ignored": parsed.ignored,
        "failedTests": parsed.failed_tests,
        "resultLines": parsed.result_lines,
        "outputTruncated": output_truncated,
        "output": tail,
    });
    if let Some(diag) = compile_diag {
        data["compileFailed"] = json!(true);
        data["compileErrorCount"] = json!(diag.errors.len());
        if !diag.errors.is_empty() {
            data["compileErrors"] = json!(diag.errors.iter().take(MAX_SUMMARY_ERRORS).collect::<Vec<_>>());
        }
    }
    if output.timed_out {
        data["timedOut"] = json!(true);
        data["degradedReasons"] = json!([format!(
            "cargo test timed out after {}s (process tree terminated)",
            timeout.as_secs()
        )]);
        data["checksSkipped"] = json!(["cargo test (incomplete)"]);
    }
    if output.pipe_force_closed {
        data["pipeForceClosed"] = json!(true);
    }

    let mut artifact: Option<String> = None;
    let should_store = exit_code != 0 || output.timed_out || output_truncated;
    if should_store && (!stdout.trim().is_empty() || !stderr.trim().is_empty()) {
        let full_log = combine_test_streams(stdout, stderr);
        if let Some(stored) = store_build_log(&full_log) {
            data["totalLines"] = json!(stored.total_lines);
            if !stored.toc.is_empty() {
                data["logToc"] = json!(stored.toc);
            }
            artifact = Some(stored.handle);
        }
    }

    AgentResult {
        status: if exit_code == 0 && !output.timed_out {
            "ok"
        } else {
            "error"
        }
        .to_string(),
        summary,
        data: Some(data),
        version: None,
        artifact,
        next: None,
        degraded: output.timed_out,
    }
}

fn format_completion_summary_with_parsed(
    label: &str,
    output: &BoundedOutput,
    parsed: &TestRunSummary,
) -> (String, Option<CompileFailureDiagnostics>) {
    if parsed.saw_result_line || output.exit_code == 0 {
        return (
            format!(
                "{label} exited {} in {:.1}s: {} passed, {} failed, {} ignored.",
                output.exit_code,
                output.duration_seconds,
                parsed.passed,
                parsed.failed,
                parsed.ignored
            ),
            None,
        );
    }

    let diag = extract_compile_errors(&output.stdout, &output.stderr);
    let summary = if !diag.errors.is_empty() {
        let count = diag.errors.len();
        let preview: Vec<&str> = diag
            .errors
            .iter()
            .take(MAX_SUMMARY_ERRORS)
            .map(String::as_str)
            .collect();
        format!(
            "COMPILE FAILED — 0 tests ran: {label} failed to compile (exit {}) in {:.1}s: {count} error(s); first: {}",
            output.exit_code,
            output.duration_seconds,
            preview.join(" | ")
        )
    } else if let Some(ref detail) = diag.fallback_detail {
        format!(
            "COMPILE FAILED — 0 tests ran: {label} failed to compile (exit {}) in {:.1}s: {detail}",
            output.exit_code, output.duration_seconds
        )
    } else {
        format!(
            "COMPILE FAILED — 0 tests ran: {label} failed to compile (exit {}) in {:.1}s (no error output captured).",
            output.exit_code, output.duration_seconds
        )
    };
    (summary, Some(diag))
}

fn parse_test_output(stdout: &str) -> TestRunSummary {
    let mut summary = TestRunSummary::default();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("test ") && trimmed.ends_with("... FAILED") {
            summary.failed_tests.push(trimmed.to_string());
        } else if trimmed.starts_with("test result:") {
            summary.result_lines.push(trimmed.to_string());
            if let Some((p, f, ig)) = parse_test_result_counts(trimmed) {
                summary.passed += p;
                summary.failed += f;
                summary.ignored += ig;
                summary.saw_result_line = true;
            }
        }
    }
    summary
}

fn parse_test_result_counts(line: &str) -> Option<(usize, usize, usize)> {
    // Format: "test result: ok. 12 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; ..."
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut saw_any = false;
    for part in line.split([';', '.']) {
        let tokens: Vec<&str> = part.split_whitespace().collect();
        if tokens.len() >= 2 {
            if let Ok(n) = tokens[0].parse::<usize>() {
                match tokens[1] {
                    "passed" => {
                        passed = n;
                        saw_any = true;
                    }
                    "failed" => {
                        failed = n;
                        saw_any = true;
                    }
                    "ignored" => {
                        ignored = n;
                        saw_any = true;
                    }
                    _ => {}
                }
            }
        }
    }
    saw_any.then_some((passed, failed, ignored))
}

/// Extracts deduplicated compiler/linker errors from Cargo JSON stdout or human stderr/stdout.
pub(crate) fn extract_compile_errors(stdout: &str, stderr: &str) -> CompileFailureDiagnostics {
    let mut errors = Vec::new();
    let mut seen = HashSet::new();

    collect_json_compile_errors(stdout, &mut errors, &mut seen);
    if !errors.is_empty() {
        return CompileFailureDiagnostics {
            errors,
            fallback_detail: None,
        };
    }

    let mut footer_fallback: Option<String> = None;
    let mut panic_or_cause_fallback: Option<String> = None;
    let mut last_non_empty: Option<String> = None;

    for stream in [stderr, stdout] {
        collect_text_compile_errors(
            stream,
            &mut errors,
            &mut seen,
            &mut footer_fallback,
            &mut panic_or_cause_fallback,
            &mut last_non_empty,
        );
    }

    let fallback_detail = if errors.is_empty() {
        footer_fallback.or(panic_or_cause_fallback).or(last_non_empty)
    } else {
        None
    };

    CompileFailureDiagnostics {
        errors,
        fallback_detail,
    }
}

fn collect_json_compile_errors(
    stdout: &str,
    errors: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    for d in parse_cargo_json_diagnostics(stdout) {
        let is_error = d
            .get("severity")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("error"));
        if !is_error {
            continue;
        }
        let msg = d.get("message").and_then(Value::as_str).unwrap_or("").trim();
        if msg.is_empty() {
            continue;
        }
        let code = d
            .get("code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let file = d.get("file").and_then(Value::as_str).unwrap_or("").trim();
        let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
        let col = d.get("col").and_then(Value::as_u64).unwrap_or(0);

        let header = match code {
            Some(c) => format!("error[{c}]: {msg}"),
            None => format!("error: {msg}"),
        };
        let header_clipped = clip_chars(&header, MAX_ERROR_HEADER_CHARS);
        let formatted = if !file.is_empty() && line > 0 {
            if col > 0 {
                format!("{header_clipped} --> {file}:{line}:{col}")
            } else {
                format!("{header_clipped} --> {file}:{line}")
            }
        } else {
            header_clipped
        };
        if seen.insert(formatted.clone()) {
            errors.push(formatted);
        }
    }
}

fn collect_text_compile_errors(
    stream: &str,
    errors: &mut Vec<String>,
    seen: &mut HashSet<String>,
    footer_fallback: &mut Option<String>,
    panic_or_cause_fallback: &mut Option<String>,
    last_non_empty: &mut Option<String>,
) {
    let lines: Vec<String> = stream.lines().map(strip_ansi).collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            *last_non_empty = Some(clip_chars(trimmed, MAX_ERROR_HEADER_CHARS));
        }
        if panic_or_cause_fallback.is_none()
            && (trimmed.contains("panicked at") || trimmed.starts_with("Caused by:"))
        {
            if trimmed == "Caused by:" {
                if let Some(next_cause) = lines
                    .get(idx + 1)
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                {
                    *panic_or_cause_fallback =
                        Some(clip_chars(next_cause, MAX_ERROR_HEADER_CHARS));
                }
            } else {
                *panic_or_cause_fallback = Some(clip_chars(trimmed, MAX_ERROR_HEADER_CHARS));
            }
        }

        match classify_error_header(line) {
            ErrorHeaderKind::Diagnostic => {
                let header = clip_chars(line.trim_end(), MAX_ERROR_HEADER_CHARS);
                let formatted = if let Some(loc) = find_location_line(&lines, idx) {
                    format!("{header} --> {loc}")
                } else if line.starts_with("error: linking with ") {
                    match extract_linker_detail(&lines, idx) {
                        Some(detail) => format!("{header} ({detail})"),
                        None => header,
                    }
                } else {
                    header
                };
                if seen.insert(formatted.clone()) {
                    errors.push(formatted);
                }
            }
            ErrorHeaderKind::SummaryFooter => {
                if footer_fallback.is_none() {
                    *footer_fallback = Some(clip_chars(trimmed, MAX_ERROR_HEADER_CHARS));
                }
            }
            ErrorHeaderKind::None => {}
        }
    }
}

fn classify_error_header(line: &str) -> ErrorHeaderKind {
    // Top-level rustc/cargo diagnostic headers start at column 0.
    if line.starts_with(char::is_whitespace) {
        return ErrorHeaderKind::None;
    }
    if let Some(rest) = line.strip_prefix("error[") {
        if let Some(close_idx) = rest.find("]:") {
            let code = &rest[..close_idx];
            if !code.is_empty() && !code.chars().any(char::is_whitespace) {
                return ErrorHeaderKind::Diagnostic;
            }
        }
        return ErrorHeaderKind::None;
    }
    if line.starts_with("error:") {
        if line.starts_with("error: could not compile")
            || line.starts_with("error: aborting due to")
            || line == "error: build failed"
            || line.starts_with("error: build failed ")
            || line.starts_with("error: test failed, to rerun pass")
            || line.starts_with("error: 1 target failed")
        {
            return ErrorHeaderKind::SummaryFooter;
        }
        return ErrorHeaderKind::Diagnostic;
    }
    ErrorHeaderKind::None
}

fn find_location_line(lines: &[String], header_idx: usize) -> Option<String> {
    let end = lines.len().min(header_idx + 5);
    for line in &lines[(header_idx + 1)..end] {
        let trimmed = line.trim();
        if let Some(loc) = trimmed.strip_prefix("--> ") {
            let loc = loc.trim();
            if !loc.is_empty() {
                return Some(loc.to_string());
            }
        }
        if trimmed.is_empty()
            || !line.starts_with(char::is_whitespace)
            || trimmed.starts_with('|')
            || trimmed.starts_with('=')
            || trimmed.starts_with("note:")
            || trimmed.starts_with("help:")
        {
            break;
        }
    }
    None
}

fn extract_linker_detail(lines: &[String], header_idx: usize) -> Option<String> {
    let end = lines.len().min(header_idx + 80);
    for idx in (header_idx + 1)..end {
        let line = &lines[idx];
        let trimmed = line.trim();
        if !trimmed.is_empty() && !line.starts_with(char::is_whitespace) {
            break;
        }
        let clean = trimmed
            .strip_prefix("= note:")
            .map(str::trim)
            .unwrap_or(trimmed);
        if clean.is_empty() {
            continue;
        }
        let is_linker_reason = clean.contains("undefined reference to ")
            || clean.contains("unresolved external symbol ")
            || clean.contains("error LNK")
            || clean.contains("fatal error LNK")
            || clean.contains("undefined symbol:")
            || clean.contains("Undefined symbols for architecture")
            || clean.contains("symbol(s) not found")
            || clean.contains("cannot find -l")
            || clean.contains("library not found for -l");
        if is_linker_reason {
            if clean.starts_with("Undefined symbols for architecture") {
                if let Some(sym) = lines
                    .get(idx + 1)
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                {
                    return Some(clip_chars(
                        &format!("{clean} {sym}"),
                        MAX_LINKER_DETAIL_CHARS,
                    ));
                }
            }
            return Some(clip_chars(clean, MAX_LINKER_DETAIL_CHARS));
        }
    }
    None
}

fn strip_ansi(line: &str) -> String {
    let segment = line.rsplit('\r').next().unwrap_or(line);
    if !segment.contains('\x1b') {
        return segment.to_string();
    }
    let mut out = String::with_capacity(segment.len());
    let bytes = segment.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i < bytes.len() && bytes[i] == b'[' {
                i += 1;
                while i < bytes.len() && bytes[i] < 0x80 && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] < 0x80 {
                    i += 1;
                }
            } else if i < bytes.len() && bytes[i] == b']' {
                i += 1;
                while i < bytes.len() && bytes[i] < 0x80 {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            continue;
        }
        if let Some(ch) = segment[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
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

    fn mk_output(exit_code: i32, duration_seconds: f64, stdout: &str, stderr: &str) -> BoundedOutput {
        BoundedOutput {
            exit_code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            duration_seconds,
            timed_out: false,
            pipe_force_closed: false,
            stream_capped: false,
        }
    }

    #[test]
    fn cargo_summary_compile_failure_e_code_with_location() {
        let stderr = r#"   Compiling demo v0.1.0 (/repo/crates/a)
error[E0425]: cannot find value `x` in this scope
  --> crates/a/src/b.rs:12:5
   |
12 |     x
   |     ^ not found in this scope

error[E0308]: mismatched types
  --> crates/a/src/b.rs:15:12
   |
15 |     return "hi";
   |            ^^^^ expected `i32`, found `&str`

Some errors have detailed explanations: E0308, E0425.
For more information about this error, try `rustc --explain E0308`.
error: could not compile `demo` (lib test) due to 2 previous errors
"#;
        let out = mk_output(101, 27.7, "", stderr);
        let res = build_cargo_test_result("", &out, Duration::from_secs(60));
        assert_eq!(res.status, "error");
        assert_eq!(
            res.summary,
            "COMPILE FAILED — 0 tests ran: cargo test failed to compile (exit 101) in 27.7s: 2 error(s); first: error[E0425]: cannot find value `x` in this scope --> crates/a/src/b.rs:12:5 | error[E0308]: mismatched types --> crates/a/src/b.rs:15:12"
        );
        let data = res.data.expect("data");
        assert_eq!(data["compileFailed"], json!(true));
        assert_eq!(data["compileErrorCount"], json!(2));
        assert_eq!(
            format_cargo_test_completion_summary("cargo test", &out),
            res.summary
        );
    }

    #[test]
    fn cargo_summary_plain_error_without_code() {
        let stderr = r#"error: expected `;`, found `}`
 --> src/lib.rs:4:1
  |
3 |     let a = 1
  |              - help: add `;` here
4 | }
  | ^ unexpected token

error: could not compile `demo` (lib test) due to 1 previous error
"#;
        let out = mk_output(101, 1.3, "", stderr);
        let res = build_cargo_test_result(" -p demo", &out, Duration::from_secs(60));
        assert_eq!(res.status, "error");
        assert_eq!(
            res.summary,
            "COMPILE FAILED — 0 tests ran: cargo test -p demo failed to compile (exit 101) in 1.3s: 1 error(s); first: error: expected `;`, found `}` --> src/lib.rs:4:1"
        );

        let manifest_err = mk_output(
            101,
            0.2,
            "",
            "error: failed to parse manifest at `/repo/Cargo.toml`\n",
        );
        let manifest_res = build_cargo_test_result("", &manifest_err, Duration::from_secs(60));
        assert_eq!(
            manifest_res.summary,
            "COMPILE FAILED — 0 tests ran: cargo test failed to compile (exit 101) in 0.2s: 1 error(s); first: error: failed to parse manifest at `/repo/Cargo.toml`"
        );
    }

    #[test]
    fn cargo_summary_linker_error_msvc_and_ld() {
        let msvc_stderr = r#"error: linking with `link.exe` failed: exit code: 1120
  |
  = note: "C:\\Program Files\\MSVC\\link.exe" "/NOLOGO"
  = note:   Creating library target\debug\deps\demo.lib
          demo.rcgu.o : error LNK2019: unresolved external symbol missing_ext_fn referenced in function demo::call
          target\debug\deps\demo.exe : fatal error LNK1120: 1 unresolved externals

error: could not compile `demo` (test "it") due to 1 previous error
"#;
        let msvc_out = mk_output(101, 4.5, "", msvc_stderr);
        let msvc_res = build_cargo_test_result("", &msvc_out, Duration::from_secs(60));
        assert_eq!(msvc_res.status, "error");
        assert!(
            msvc_res.summary.contains("failed to compile (exit 101) in 4.5s: 1 error(s); first: error: linking with `link.exe` failed: exit code: 1120")
                && msvc_res.summary.contains("error LNK2019: unresolved external symbol missing_ext_fn"),
            "unexpected MSVC linker summary: {}",
            msvc_res.summary
        );

        let ld_stderr = r#"error: linking with `cc` failed: exit status: 1
  |
  = note: LC_ALL="C" PATH="/usr/bin"
  = note: /usr/bin/ld: main.o: in function `main': undefined reference to `foo_missing'
          collect2: error: ld returned 1 exit status

error: could not compile `demo` (bin "demo" test) due to 1 previous error
"#;
        let ld_out = mk_output(101, 2.1, "", ld_stderr);
        let ld_summary = format_cargo_test_completion_summary("cargo test", &ld_out);
        assert!(
            ld_summary.contains("failed to compile (exit 101) in 2.1s: 1 error(s); first: error: linking with `cc` failed: exit status: 1")
                && ld_summary.contains("undefined reference to `foo_missing'"),
            "unexpected ld linker summary: {ld_summary}"
        );
    }

    #[test]
    fn cargo_summary_normal_pass_and_normal_fail_unchanged() {
        let pass_stdout = r#"
running 3 tests
test alpha ... ok
test beta ... ok
test gamma ... ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
"#;
        let pass_out = mk_output(0, 0.8, pass_stdout, "");
        let pass_res = build_cargo_test_result("", &pass_out, Duration::from_secs(60));
        assert_eq!(pass_res.status, "ok");
        assert_eq!(
            pass_res.summary,
            "cargo test exited 0 in 0.8s: 3 passed, 0 failed, 0 ignored."
        );
        assert!(pass_res.data.as_ref().unwrap().get("compileFailed").is_none());

        let fail_stdout = r#"
running 3 tests
test alpha ... ok
test beta::breaks ... FAILED
test gamma ... ignored

failures:

---- beta::breaks stdout ----
thread 'beta::breaks' panicked at src/lib.rs:9:9:
assertion `left == right` failed

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.02s
"#;
        let fail_stderr = "error: test failed, to rerun pass `-p demo --lib`\n";
        let fail_out = mk_output(101, 1.1, fail_stdout, fail_stderr);
        let fail_res = build_cargo_test_result("", &fail_out, Duration::from_secs(60));
        assert_eq!(fail_res.status, "error");
        assert_eq!(
            fail_res.summary,
            "cargo test exited 101 in 1.1s: 1 passed, 1 failed, 1 ignored."
        );
        let data = fail_res.data.unwrap();
        assert_eq!(data["failedTests"], json!(["test beta::breaks ... FAILED"]));
        assert!(data.get("compileFailed").is_none());
        assert_eq!(
            format_cargo_test_completion_summary("cargo test", &fail_out),
            fail_res.summary
        );
    }

    #[test]
    fn cargo_summary_caps_preview_at_three_errors_and_strips_ansi() {
        let stderr = "\x1b[1;31merror[E0425]\x1b[0m: cannot find value `a` in this scope\n  --> src/lib.rs:1:1\n\
\x1b[1;31merror[E0425]\x1b[0m: cannot find value `b` in this scope\n  --> src/lib.rs:2:1\n\
\x1b[1;31merror[E0425]\x1b[0m: cannot find value `c` in this scope\n  --> src/lib.rs:3:1\n\
\x1b[1;31merror[E0425]\x1b[0m: cannot find value `d` in this scope\n  --> src/lib.rs:4:1\n\
error: could not compile `demo` due to 4 previous errors\n";
        let out = mk_output(101, 3.0, "", stderr);
        let res = build_cargo_test_result("", &out, Duration::from_secs(60));
        assert!(res.summary.contains("4 error(s); first: "));
        assert!(res.summary.contains("cannot find value `a`"));
        assert!(res.summary.contains("cannot find value `b`"));
        assert!(res.summary.contains("cannot find value `c`"));
        assert!(!res.summary.contains("cannot find value `d`"));
        assert!(!res.summary.contains("\x1b["));
    }

    #[test]
    fn cargo_summary_reuses_json_diagnostics_when_present() {
        let json_stdout = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":true},"message":{"message":"cannot find value `z` in this scope","code":{"code":"E0425"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":7,"column_start":9,"is_primary":true}]}}"#;
        let out = mk_output(101, 0.9, json_stdout, "");
        let res = build_cargo_test_result("", &out, Duration::from_secs(60));
        assert_eq!(
            res.summary,
            "COMPILE FAILED — 0 tests ran: cargo test failed to compile (exit 101) in 0.9s: 1 error(s); first: error[E0425]: cannot find value `z` in this scope --> src/lib.rs:7:9"
        );
    }
}
