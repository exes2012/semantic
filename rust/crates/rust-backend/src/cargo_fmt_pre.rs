use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;

use crate::cargo::{cargo_binary, RustCrateInfo};
use crate::process_exec::{resolve_build_timeout, resolve_pipe_grace, run_bounded_command};
use crate::uri::{normalize_path, path_key};
use crate::AgentResult;

/// Result of running `cargo fmt` as a `build` pre-step.
pub(crate) struct FmtPreStepOutcome {
    pub reformatted_files: usize,
    pub note: String,
}

/// Runs `cargo fmt` scoped to `crate_info` / `packages` (or `--all`), returning the number
/// of reformatted files or an error `AgentResult` if formatting failed.
pub(crate) async fn run_cargo_fmt_pre_step(
    workspace_root: &Path,
    crate_info: Option<&RustCrateInfo>,
    packages: &[String],
    env_vars: &[(String, String)],
    timeout_secs: Option<u64>,
    target_dir_tag: &str,
) -> Result<FmtPreStepOutcome, AgentResult> {
    let mut args = vec!["fmt".to_string()];
    if crate_info.is_none() && packages.is_empty() {
        args.push("--all".to_string());
    } else {
        if let Some(c) = crate_info {
            args.push("-p".to_string());
            args.push(c.name.clone());
        }
        for pkg in packages {
            let p = pkg.trim();
            if !p.is_empty() && crate_info.is_none_or(|c| c.name != p) {
                args.push("-p".to_string());
                args.push(p.to_string());
            }
        }
    }
    args.push("--".to_string());
    args.push("-l".to_string());

    let fmt_timeout = resolve_build_timeout(timeout_secs).min(Duration::from_secs(60));
    let mut cmd = Command::new(cargo_binary());
    cmd.current_dir(workspace_root).args(&args);
    for (k, v) in env_vars {
        cmd.env(k, v);
    }

    let output = match run_bounded_command(cmd, fmt_timeout, resolve_pipe_grace()).await {
        Ok(out) => out,
        Err(e) => {
            let mut res = AgentResult::error(format!(
                "Failed to execute cargo fmt: {e}{target_dir_tag}"
            ));
            if e.kind() == std::io::ErrorKind::NotFound {
                res.degraded = true;
                res.data = Some(json!({
                    "degradedReasons": [format!("Required tool '{}' not found on PATH", cargo_binary())],
                    "checksSkipped": ["cargo fmt"],
                }));
            }
            return Err(res);
        }
    };

    if output.timed_out {
        return Err(AgentResult::error(format!(
            "cargo fmt timed out after {}s.{target_dir_tag}",
            fmt_timeout.as_secs()
        )));
    }

    if output.exit_code != 0 {
        let combined = combine_fmt_output(&output.stdout, &output.stderr);
        let first_err = combined
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("formatting failed");
        let summary = format!(
            "cargo fmt failed (exit {}): {first_err}{target_dir_tag}",
            output.exit_code
        );
        return Err(AgentResult {
            status: "error".to_string(),
            summary,
            data: Some(json!({
                "action": "fmt",
                "exitCode": output.exit_code,
                "durationSeconds": output.duration_seconds,
                "output": combined.chars().take(4_000).collect::<String>(),
            })),
            version: None,
            artifact: None,
            next: None,
            degraded: false,
        });
    }

    let count = count_reformatted_paths(&output.stdout);
    Ok(FmtPreStepOutcome {
        reformatted_files: count,
        note: format!("fmt: {count} file(s) reformatted"),
    })
}

/// Inserts ` [<fmt_note>]` before any trailing ` [target-dir: ...]` tag.
pub(crate) fn attach_fmt_note(res: &mut AgentResult, fmt: &FmtPreStepOutcome) {
    let tag = format!(" [{}]", fmt.note);
    if let Some(idx) = res.summary.rfind(" [target-dir: ") {
        res.summary.insert_str(idx, &tag);
    } else {
        res.summary.push_str(&tag);
    }
    let data = res.data.get_or_insert_with(|| json!({}));
    if let Value::Object(ref mut map) = data {
        map.insert("fmtReformatted".to_string(), json!(fmt.reformatted_files));
        map.insert("fmtNote".to_string(), json!(fmt.note));
    }
}

fn count_reformatted_paths(stdout: &str) -> usize {
    let mut seen = HashSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        seen.insert(path_key(&normalize_path(Path::new(trimmed))));
    }
    seen.len()
}

fn combine_fmt_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, _) => stderr.trim().to_string(),
        (_, true) => stdout.trim().to_string(),
        _ => format!("{}\n{}", stdout.trim(), stderr.trim()),
    }
}

/// Parses `[package]` name, version, and edition from a `Cargo.toml` manifest file.
pub(crate) fn parse_cargo_toml_package(
    path: &Path,
) -> Option<(String, Option<String>, Option<String>)> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut in_package = false;
    let mut name = None;
    let mut version = None;
    let mut edition = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed.eq_ignore_ascii_case("[package]");
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim();
            let val = v
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if val.is_empty() {
                continue;
            }
            match key {
                "name" if name.is_none() => name = Some(val.to_string()),
                "version" if version.is_none() => version = Some(val.to_string()),
                "edition" if edition.is_none() => edition = Some(val.to_string()),
                _ => {}
            }
        }
    }
    name.map(|n| (n, version, edition))
}
