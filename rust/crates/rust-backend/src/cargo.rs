use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Command;

use crate::bg_build::{
    format_partial_running_log, resolve_soft_build_timeout, run_soft_bounded_command,
    spawn_bg_build_continuation, SoftBoundedOutcome,
};
use crate::build_log::store_build_log;
use crate::process_exec::{resolve_build_timeout, resolve_pipe_grace, BoundedOutput};
use crate::uri::{enumerate_workspace_files, normalize_path, relative_path};
use crate::AgentResult;

/// Strict clippy lint flags applied to production code when `lintProfile: "strict"` is requested.
pub const STRICT_CLIPPY_LINTS: &[&str] = &[
    "clippy::unwrap_used",
    "clippy::expect_used",
    "clippy::panic",
    "clippy::await_holding_lock",
];

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Metadata for one Cargo workspace package/crate.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RustCrateInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    pub root_dir: PathBuf,
    pub manifest_path: PathBuf,
    #[serde(default)]
    pub targets: Vec<String>,
}

/// Discovers Cargo workspace crates via `cargo metadata --no-deps --format-version 1`,
/// falling back to direct `Cargo.toml` manifest scanning if `cargo metadata` fails.
pub async fn discover_crates_via_metadata(workspace_root: &Path) -> Vec<RustCrateInfo> {
    if let Ok(crates) = run_cargo_metadata(workspace_root).await {
        if !crates.is_empty() {
            return crates;
        }
    }
    discover_crates_fallback(workspace_root)
}

/// Fast synchronous `Cargo.toml` scan used for non-blocking `new()` initialization and fallback.
pub fn discover_crates_fallback(workspace_root: &Path) -> Vec<RustCrateInfo> {
    let manifests = enumerate_workspace_files(workspace_root, workspace_root, &["toml"]);
    let mut crates = Vec::new();
    for manifest in manifests {
        if !manifest
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("Cargo.toml"))
        {
            continue;
        }
        if let Some((name, version, edition)) = parse_cargo_toml_package(&manifest) {
            let root_dir = manifest
                .parent()
                .map(normalize_path)
                .unwrap_or_else(|| workspace_root.to_path_buf());
            crates.push(RustCrateInfo {
                name,
                version,
                edition,
                root_dir,
                manifest_path: normalize_path(&manifest),
                targets: Vec::new(),
            });
        }
    }
    crates.sort_by_key(|a| a.name.to_ascii_lowercase());
    crates
}

async fn run_cargo_metadata(workspace_root: &Path) -> Result<Vec<RustCrateInfo>, String> {
    let mut cmd = Command::new(cargo_binary());
    cmd.current_dir(workspace_root)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .map_err(|e| format!("Failed to launch cargo metadata: {e}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }

    let root: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("Invalid cargo metadata JSON: {e}"))?;

    let member_ids: HashSet<String> = root
        .get("workspace_members")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let packages = root
        .get("packages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut crates = Vec::new();
    for pkg in packages {
        let id = pkg.get("id").and_then(Value::as_str).unwrap_or("");
        if !member_ids.is_empty() && !member_ids.contains(id) {
            continue;
        }
        let Some(name) = pkg.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(manifest_str) = pkg.get("manifest_path").and_then(Value::as_str) else {
            continue;
        };
        let manifest_path = normalize_path(Path::new(manifest_str));
        let root_dir = manifest_path
            .parent()
            .map(normalize_path)
            .unwrap_or_else(|| workspace_root.to_path_buf());
        let version = pkg
            .get("version")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let edition = pkg
            .get("edition")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let targets = pkg
            .get("targets")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let tname = t.get("name")?.as_str()?;
                        let kind = t
                            .get("kind")
                            .and_then(Value::as_array)
                            .and_then(|k| k.first())
                            .and_then(Value::as_str)
                            .unwrap_or("target");
                        Some(format!("{kind}:{tname}"))
                    })
                    .collect()
            })
            .unwrap_or_default();

        crates.push(RustCrateInfo {
            name: name.to_string(),
            version,
            edition,
            root_dir,
            manifest_path,
            targets,
        });
    }

    crates.sort_by_key(|a| a.name.to_ascii_lowercase());
    Ok(crates)
}

fn parse_cargo_toml_package(path: &Path) -> Option<(String, Option<String>, Option<String>)> {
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

/// Options for executing a `cargo check | build | test | clippy` command.
pub struct CargoRunOptions<'a> {
    pub action: &'a str,
    pub crate_info: Option<&'a RustCrateInfo>,
    pub packages: &'a [String],
    pub features: &'a [String],
    pub all_features: bool,
    pub no_default_features: bool,
    pub target_dir: Option<&'a str>,
    pub no_run: bool,
    pub test_filter: Option<&'a str>,
    pub test_target: Option<&'a str>,
    pub bin_target: Option<&'a str>,
    pub doc_tests: bool,
    pub extra_filters: &'a [String],
    pub test_args: &'a [String],
    pub target_triple: Option<&'a str>,
    pub exclude: &'a [String],
    pub no_fail_fast: bool,
    pub env_vars: &'a [(String, String)],
    pub offset: usize,
    pub limit: usize,
    pub severity_filter: Option<&'a str>,
    pub code_filter: Option<&'a str>,
    pub is_verify: bool,
    pub all_targets: bool,
    pub deny_warnings: bool,
    pub strict_lints: bool,
    pub lib_only: bool,
    pub release: bool,
    pub tests_only: bool,
    pub workspace_all: bool,
    pub jobs: Option<u32>,
    pub timeout_secs: Option<u64>,
    pub soft_timeout_override: Option<Duration>,
}

/// Builds the exact `cargo` CLI arguments for `opts` (extracted for deterministic unit tests).
pub fn build_cargo_args(opts: &CargoRunOptions<'_>) -> Vec<String> {
    if matches!(opts.action, "fmt" | "fmt_check") {
        let mut args = vec!["fmt".to_string()];
        if opts.crate_info.is_none() && opts.packages.is_empty() {
            args.push("--all".to_string());
        } else {
            if let Some(c) = opts.crate_info {
                args.push("-p".to_string());
                args.push(c.name.clone());
            }
            for pkg in opts.packages {
                let p = pkg.trim();
                if !p.is_empty() && opts.crate_info.is_none_or(|c| c.name != p) {
                    args.push("-p".to_string());
                    args.push(p.to_string());
                }
            }
        }
        if opts.action == "fmt_check" {
            args.push("--".to_string());
            args.push("--check".to_string());
        }
        return args;
    }

    let mut args: Vec<String> = vec![opts.action.to_string()];
    if let Some(c) = opts.crate_info {
        args.push("-p".to_string());
        args.push(c.name.clone());
    }
    for pkg in opts.packages {
        let p = pkg.trim();
        if !p.is_empty() && opts.crate_info.is_none_or(|c| c.name != p) {
            args.push("-p".to_string());
            args.push(p.to_string());
        }
    }
    let has_packages = opts.crate_info.is_some()
        || opts.packages.iter().any(|p| !p.trim().is_empty());
    let has_excludes = opts.exclude.iter().any(|ex| !ex.trim().is_empty());
    if (has_excludes || opts.workspace_all) && !has_packages {
        // Cargo rejects `--exclude` unless `--workspace` is explicitly passed.
        args.push("--workspace".to_string());
    }
    if opts.release {
        args.push("--release".to_string());
    }
    if let Some(j) = opts.jobs.filter(|&j| j >= 1) {
        args.push("-j".to_string());
        args.push(j.to_string());
    }
    for ex in opts.exclude {
        let trimmed = ex.trim();
        if !trimmed.is_empty() {
            args.push("--exclude".to_string());
            args.push(trimmed.to_string());
        }
    }
    if opts.all_features {
        args.push("--all-features".to_string());
    }
    if opts.no_default_features {
        args.push("--no-default-features".to_string());
    }
    let clean_features: Vec<&str> = opts
        .features
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !clean_features.is_empty() {
        args.push("--features".to_string());
        args.push(clean_features.join(","));
    }
    if let Some(tdir) = opts.target_dir.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--target-dir".to_string());
        args.push(tdir.to_string());
    }
    if let Some(triple) = opts.target_triple.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--target".to_string());
        args.push(triple.to_string());
    }
    if opts.action == "test" {
        if opts.no_run {
            args.push("--no-run".to_string());
        }
        if opts.no_fail_fast {
            args.push("--no-fail-fast".to_string());
        }
        if opts.lib_only {
            args.push("--lib".to_string());
        }
        if opts.doc_tests {
            args.push("--doc".to_string());
        }
        if let Some(t) = opts.test_target.map(str::trim).filter(|s| !s.is_empty()) {
            args.push("--test".to_string());
            args.push(t.to_string());
        }
        if let Some(b) = opts.bin_target.map(str::trim).filter(|s| !s.is_empty()) {
            args.push("--bin".to_string());
            args.push(b.to_string());
        }
        if opts.tests_only
            && !opts.lib_only
            && !opts.doc_tests
            && opts.test_target.is_none()
            && opts.bin_target.is_none()
            && !opts.all_targets
        {
            args.push("--tests".to_string());
        }
        if opts.all_targets
            && !opts.lib_only
            && !opts.doc_tests
            && opts.test_target.is_none()
            && opts.bin_target.is_none()
        {
            args.push("--all-targets".to_string());
        }

        let mut filters: Vec<String> = Vec::new();
        if let Some(f) = opts.test_filter.map(str::trim).filter(|s| !s.is_empty()) {
            for part in f.split_whitespace() {
                if !part.is_empty() {
                    filters.push(part.to_string());
                }
            }
        }
        for f in opts.extra_filters {
            let trimmed = f.trim();
            if !trimmed.is_empty() {
                filters.push(trimmed.to_string());
            }
        }
        let extra_test_args: Vec<String> = opts
            .test_args
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if filters.len() == 1 && extra_test_args.is_empty() {
            args.push(filters.remove(0));
        } else if !filters.is_empty() || !extra_test_args.is_empty() {
            args.push("--".to_string());
            args.extend(filters);
            args.extend(extra_test_args);
        }
    }
    if matches!(opts.action, "check" | "build" | "clippy") {
        if opts.all_targets {
            args.push("--all-targets".to_string());
        } else if opts.tests_only {
            args.push("--tests".to_string());
        }
    }
    if matches!(opts.action, "check" | "build" | "clippy") {
        args.push("--message-format=json".to_string());
    }
    if opts.action == "clippy" && (opts.deny_warnings || opts.strict_lints) {
        args.push("--".to_string());
        if opts.deny_warnings || opts.strict_lints {
            args.push("-D".to_string());
            args.push("warnings".to_string());
        }
        if opts.strict_lints {
            for lint in STRICT_CLIPPY_LINTS {
                args.push("-D".to_string());
                args.push((*lint).to_string());
            }
        }
    }
    args
}

/// Runs `cargo check | build | test | clippy` and returns a compact, explicitly paginated `AgentResult`.
pub async fn run_cargo(workspace_root: &Path, opts: CargoRunOptions<'_>) -> AgentResult {
    let args = build_cargo_args(&opts);
    let CargoRunOptions {
        action,
        crate_info,
        packages: _,
        features: _,
        all_features: _,
        no_default_features: _,
        target_dir: _,
        no_run: _,
        test_filter,
        test_target,
        bin_target,
        doc_tests,
        extra_filters,
        test_args: _,
        target_triple,
        exclude,
        no_fail_fast: _,
        env_vars,
        offset,
        limit,
        severity_filter,
        code_filter,
        is_verify,
        all_targets: _,
        deny_warnings: _,
        strict_lints,
        lib_only: _,
        release,
        tests_only: _,
        workspace_all: _,
        jobs: _,
        timeout_secs,
        soft_timeout_override,
    } = opts;
    let active_filter = if action == "test" {
        test_filter.map(str::trim).filter(|s| !s.is_empty())
    } else {
        None
    };

    let timeout = resolve_build_timeout(timeout_secs);
    let soft_timeout = soft_timeout_override.unwrap_or_else(resolve_soft_build_timeout);
    let pipe_grace = resolve_pipe_grace();
    let mut cmd = Command::new(cargo_binary());
    cmd.current_dir(workspace_root).args(&args);
    for (k, v) in env_vars {
        cmd.env(k, v);
    }

    let mut scope_label = crate_info
        .map(|c| format!(" -p {}", c.name))
        .unwrap_or_default();
    if release {
        scope_label.push_str(" --release");
    }
    for ex in exclude {
        let trimmed = ex.trim();
        if !trimmed.is_empty() {
            scope_label.push_str(&format!(" --exclude {trimmed}"));
        }
    }
    if let Some(triple) = target_triple.map(str::trim).filter(|s| !s.is_empty()) {
        scope_label.push_str(&format!(" --target {triple}"));
    }
    if action == "test" {
        if let Some(t) = test_target.map(str::trim).filter(|s| !s.is_empty()) {
            scope_label.push_str(&format!(" --test {t}"));
        }
        if let Some(b) = bin_target.map(str::trim).filter(|s| !s.is_empty()) {
            scope_label.push_str(&format!(" --bin {b}"));
        }
        if doc_tests {
            scope_label.push_str(" --doc");
        }
    }
    if let Some(f) = active_filter {
        scope_label.push(' ');
        scope_label.push_str(f);
    }
    if action == "test" && !extra_filters.is_empty() {
        scope_label.push_str(" -- ");
        scope_label.push_str(&extra_filters.join(" "));
    }

    let output = match run_soft_bounded_command(cmd, soft_timeout, timeout, pipe_grace).await {
        Ok(SoftBoundedOutcome::Finished(out)) => out,
        Ok(SoftBoundedOutcome::ContinuedInBackground { partial, bg }) => {
            return handoff_cargo_to_background(
                workspace_root,
                action,
                &scope_label,
                partial,
                *bg,
                timeout,
            );
        }
        Err(e) => {
            let missing = e.kind() == std::io::ErrorKind::NotFound;
            let mut res = AgentResult::error(format!("Failed to execute cargo {action}: {e}"));
            if missing {
                res.degraded = true;
                res.data = Some(json!({
                    "degradedReasons": [format!("Required tool '{}' not found on PATH", cargo_binary())],
                    "checksSkipped": [format!("cargo {action}")],
                }));
            }
            return res;
        }
    };

    let duration_seconds = output.duration_seconds;
    let exit_code = output.exit_code;
    let stdout = &output.stdout;
    let stderr = &output.stderr;

    if matches!(action, "fmt" | "fmt_check") {
        let combined = if stdout.trim().is_empty() {
            stderr.trim().to_string()
        } else if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            format!("{}\n{}", stdout.trim(), stderr.trim())
        };
        let status = if exit_code == 0 { "ok" } else { "error" };
        let summary = format!(
            "cargo {action}{scope_label} finished in {duration_seconds:.1}s (exit {exit_code})."
        );
        return AgentResult {
            status: status.to_string(),
            summary,
            data: Some(json!({
                "action": action,
                "exitCode": exit_code,
                "durationSeconds": duration_seconds,
                "output": combined.chars().take(4_000).collect::<String>(),
            })),
            version: None,
            artifact: None,
            next: None,
            degraded: false,
        };
    }

    if action == "test" {
        let mut res = build_cargo_test_result(&scope_label, &output, timeout);
        if let (Some(f), Some(Value::Object(ref mut map))) = (active_filter, res.data.as_mut()) {
            map.insert("filter".to_string(), json!(f));
        }
        return res;
    }

    let mut diags = parse_cargo_json_diagnostics(stdout);
    if let Some(sev) = severity_filter {
        diags.retain(|d| {
            d.get("severity")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(sev))
        });
    }
    if let Some(code) = code_filter {
        let needle = code.to_ascii_lowercase();
        diags.retain(|d| {
            d.get("code")
                .and_then(Value::as_str)
                .is_some_and(|c| c.to_ascii_lowercase().contains(&needle))
        });
    }

    diags.sort_by(|a, b| {
        let rank = |v: &Value| {
            if v.get("severity")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("error"))
            {
                0
            } else {
                1
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| {
                a.get("file")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("file").and_then(Value::as_str).unwrap_or(""))
            })
            .then_with(|| {
                a.get("line")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .cmp(&b.get("line").and_then(Value::as_u64).unwrap_or(0))
            })
    });

    let errors = diags
        .iter()
        .filter(|d| {
            d.get("severity")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("error"))
        })
        .count();
    let warnings = diags
        .iter()
        .filter(|d| {
            d.get("severity")
                .and_then(Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case("warning"))
        })
        .count();

    let total = diags.len();
    let page_items: Vec<Value> = diags.into_iter().skip(offset).take(limit).collect();
    let returned = page_items.len();
    let truncated = offset + returned < total;

    let mut degraded_reasons: Vec<String> = Vec::new();
    let mut checks_skipped: Vec<String> = Vec::new();
    if output.timed_out {
        degraded_reasons.push(format!(
            "cargo {action} timed out after {}s (process tree terminated)",
            timeout.as_secs()
        ));
        checks_skipped.push(format!("cargo {action}"));
    }
    if action == "clippy" && exit_code != 0 && looks_like_missing_clippy(stderr) {
        degraded_reasons.push("cargo-clippy is not installed for the active Rust toolchain".to_string());
        checks_skipped.push("clippy".to_string());
    }
    let degraded = !degraded_reasons.is_empty();

    let mut data = json!({
        "exitCode": exit_code,
        "durationSeconds": duration_seconds,
        "errors": errors,
        "warnings": warnings,
        "total": total,
        "returned": returned,
        "truncated": truncated,
        "items": page_items,
    });
    if strict_lints && action == "clippy" {
        data["lintProfile"] = json!("strict");
        data["strictLints"] = json!(STRICT_CLIPPY_LINTS);
    }
    if output.timed_out {
        data["timedOut"] = json!(true);
    }
    if output.pipe_force_closed {
        data["pipeForceClosed"] = json!(true);
    }
    if truncated {
        data["nextOffset"] = json!(offset + returned);
    }
    if exit_code != 0 && errors == 0 && !stderr.trim().is_empty() {
        let tail: Vec<&str> = stderr.lines().rev().take(20).collect();
        let tail_joined: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        data["stderrTail"] = json!(tail_joined);
    }
    if degraded {
        data["degradedReasons"] = json!(degraded_reasons);
        data["checksSkipped"] = json!(checks_skipped);
    }

    let mut artifact: Option<String> = None;
    if (exit_code != 0 || output.timed_out || truncated) && (!stderr.trim().is_empty() || !stdout.trim().is_empty()) {
        let raw_log = build_cargo_raw_log(stdout, stderr);
        if let Some(stored) = store_build_log(&raw_log) {
            data["totalLines"] = json!(stored.total_lines);
            if !stored.toc.is_empty() {
                data["logToc"] = json!(stored.toc);
            }
            artifact = Some(stored.handle);
        }
    }

    let summary = if output.timed_out {
        format!(
            "cargo {action}{scope_label} TIMED OUT after {}s ({errors} error(s), {warnings} warning(s) captured).",
            timeout.as_secs()
        )
    } else {
        format!(
            "cargo {action}{scope_label} finished in {duration_seconds:.1}s (exit {exit_code}): {errors} error(s), {warnings} warning(s)."
        )
    };
    // For verify(level="cargo"), collecting diagnostics succeeded even when code has compile errors
    // (unless the command itself timed out).
    let status = if !output.timed_out && (is_verify || exit_code == 0) {
        "ok"
    } else {
        "error"
    };
    AgentResult {
        status: status.to_string(),
        summary,
        data: Some(data),
        version: None,
        artifact,
        next: None,
        degraded,
    }
}

fn handoff_cargo_to_background(
    workspace_root: &Path,
    action: &str,
    scope_label: &str,
    partial: BoundedOutput,
    bg: crate::bg_build::BackgroundProcess,
    hard_timeout: Duration,
) -> AgentResult {
    let label = format!("cargo {action}{scope_label}");
    let partial_body = if action == "test" {
        combine_test_streams(&partial.stdout, &partial.stderr)
    } else {
        build_cargo_raw_log(&partial.stdout, &partial.stderr)
    };
    let partial_log = format_partial_running_log(
        &partial_body,
        &label,
        partial.duration_seconds,
        hard_timeout.as_secs(),
    );
    let stored = store_build_log(&partial_log);
    let (artifact_id, artifact_handle, total_lines, toc) = match stored {
        Some(s) => (Some(s.id), Some(s.handle), Some(s.total_lines), s.toc),
        None => (None, None, None, Vec::new()),
    };

    let partial_detail = if action == "test" {
        let (p, f, _) = count_test_totals(&partial.stdout);
        format!("partial: {p} passed, {f} failed so far")
    } else {
        let diags = parse_cargo_json_diagnostics(&partial.stdout);
        let errs = diags
            .iter()
            .filter(|d| {
                d.get("severity")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("error"))
            })
            .count();
        format!("partial: {errs} error(s) so far")
    };

    let tail: String = partial_body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .rev()
        .take(25)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");

    let handle_str = artifact_handle
        .clone()
        .unwrap_or_else(|| "artifact://build/unavailable".to_string());
    let summary = format!(
        "{label} still running after {:.1}s ({partial_detail}); continuing in background (hard limit {}s). Read {handle_str} or wait for next tool call for final result.",
        partial.duration_seconds,
        hard_timeout.as_secs()
    );

    if let (Some(id), Some(handle)) = (artifact_id, artifact_handle.clone()) {
        let action_owned = action.to_string();
        let label_owned = label.clone();
        let hard_secs = hard_timeout.as_secs();
        spawn_bg_build_continuation(
            workspace_root.to_path_buf(),
            id,
            handle,
            label,
            bg,
            move |final_out| {
                let raw = if action_owned == "test" {
                    combine_test_streams(&final_out.stdout, &final_out.stderr)
                } else {
                    build_cargo_raw_log(&final_out.stdout, &final_out.stderr)
                };
                let final_summary = if final_out.timed_out {
                    format!(
                        "{label_owned} TIMED OUT after {hard_secs}s (hard limit reached)."
                    )
                } else if action_owned == "test" {
                    let (p, f, ig) = count_test_totals(&final_out.stdout);
                    format!(
                        "{label_owned} exited {} in {:.1}s: {p} passed, {f} failed, {ig} ignored.",
                        final_out.exit_code, final_out.duration_seconds
                    )
                } else {
                    let diags = parse_cargo_json_diagnostics(&final_out.stdout);
                    let errs = diags
                        .iter()
                        .filter(|d| {
                            d.get("severity")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.eq_ignore_ascii_case("error"))
                        })
                        .count();
                    let warns = diags.len().saturating_sub(errs);
                    format!(
                        "{label_owned} finished in {:.1}s (exit {}): {errs} error(s), {warns} warning(s).",
                        final_out.duration_seconds, final_out.exit_code
                    )
                };
                (final_summary, raw)
            },
        );
    }

    let mut data = json!({
        "stillRunning": true,
        "partial": true,
        "durationSeconds": partial.duration_seconds,
        "hardTimeoutSeconds": hard_timeout.as_secs(),
        "output": tail,
    });
    if let Some(n) = total_lines {
        data["totalLines"] = json!(n);
    }
    if !toc.is_empty() {
        data["logToc"] = json!(toc);
    }
    AgentResult {
        status: "ok".to_string(),
        summary,
        data: Some(data),
        version: None,
        artifact: artifact_handle.clone(),
        next: artifact_handle.map(|h| vec![format!("read(\"{h}\")")]),
        degraded: false,
    }
}

fn combine_test_streams(stdout: &str, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        stdout.to_string()
    } else if stdout.trim().is_empty() {
        stderr.to_string()
    } else {
        format!("{stdout}\n--- stderr ---\n{stderr}")
    }
}

fn count_test_totals(stdout: &str) -> (usize, usize, usize) {
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("test result:") {
            if let Some((p, f, ig)) = parse_test_result_counts(trimmed) {
                passed += p;
                failed += f;
                ignored += ig;
            }
        }
    }
    (passed, failed, ignored)
}

fn build_cargo_raw_log(stdout: &str, stderr: &str) -> String {
    let mut raw = String::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('{') {
            if let Ok(obj) = serde_json::from_str::<Value>(trimmed) {
                if let Some(rendered) = obj
                    .get("message")
                    .and_then(|m| m.get("rendered"))
                    .and_then(Value::as_str)
                {
                    raw.push_str(rendered);
                    if !rendered.ends_with('\n') {
                        raw.push('\n');
                    }
                    continue;
                }
            }
        }
        if !trimmed.is_empty() {
            raw.push_str(line);
            raw.push('\n');
        }
    }
    if !stderr.trim().is_empty() {
        if !raw.is_empty() {
            raw.push_str("--- stderr ---\n");
        }
        raw.push_str(stderr);
    }
    raw
}

fn looks_like_missing_clippy(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("no such command: `clippy`")
        || lower.contains("no such subcommand: `clippy`")
        || (lower.contains("clippy") && lower.contains("is not installed for the toolchain"))
}

fn build_cargo_test_result(
    scope_label: &str,
    output: &BoundedOutput,
    timeout: Duration,
) -> AgentResult {
    let exit_code = output.exit_code;
    let duration_seconds = output.duration_seconds;
    let stdout = output.stdout.as_str();
    let stderr = output.stderr.as_str();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut failed_tests = Vec::new();
    let mut summary_lines = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("test ") && trimmed.ends_with("... FAILED") {
            failed_tests.push(trimmed.to_string());
        } else if trimmed.starts_with("test result:") {
            summary_lines.push(trimmed.to_string());
            if let Some((p, f, ig)) = parse_test_result_counts(trimmed) {
                passed += p;
                failed += f;
                ignored += ig;
            }
        }
    }

    let combined: Vec<&str> = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|l| !l.trim().is_empty())
        .collect();
    let max_tail = 40usize;
    let output_truncated = combined.len() > max_tail;
    let tail_start = combined.len().saturating_sub(max_tail);
    let tail = combined[tail_start..].join("\n");

    let summary = if output.timed_out {
        format!(
            "cargo test{scope_label} TIMED OUT after {}s ({passed} passed, {failed} failed before kill).",
            timeout.as_secs()
        )
    } else {
        format!(
            "cargo test{scope_label} exited {exit_code} in {duration_seconds:.1}s: {passed} passed, {failed} failed, {ignored} ignored."
        )
    };
    let mut data = json!({
        "exitCode": exit_code,
        "durationSeconds": duration_seconds,
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "failedTests": failed_tests,
        "resultLines": summary_lines,
        "outputTruncated": output_truncated,
        "output": tail,
    });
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
        let full_log = if stderr.trim().is_empty() {
            stdout.to_string()
        } else if stdout.trim().is_empty() {
            stderr.to_string()
        } else {
            format!("{stdout}\n--- stderr ---\n{stderr}")
        };
        if let Some(stored) = store_build_log(&full_log) {
            data["totalLines"] = json!(stored.total_lines);
            if !stored.toc.is_empty() {
                data["logToc"] = json!(stored.toc);
            }
            artifact = Some(stored.handle);
        }
    }

    AgentResult {
        status: if exit_code == 0 && !output.timed_out { "ok" } else { "error" }.to_string(),
        summary,
        data: Some(data),
        version: None,
        artifact,
        next: None,
        degraded: output.timed_out,
    }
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

/// Parses `cargo --message-format=json` stdout lines into deduplicated compact diagnostic objects.
/// Deduplicates identical diagnostics emitted twice under `--all-targets` (lib/bin + unit-test pass).
pub fn parse_cargo_json_diagnostics(stdout: &str) -> Vec<Value> {
    let mut items = Vec::new();
    let mut seen_exact: std::collections::HashSet<(String, u64, u64, &'static str, String, String)> =
        std::collections::HashSet::new();
    let mut seen_by_loc: std::collections::HashMap<(String, u64, u64, &'static str, String), String> =
        std::collections::HashMap::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if obj.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = obj.get("message") else {
            continue;
        };
        let level = msg.get("level").and_then(Value::as_str).unwrap_or("note");
        if level != "error" && level != "warning" {
            continue;
        }
        let severity = if level == "error" { "Error" } else { "Warning" };
        let span = select_primary_span(msg.get("spans").and_then(Value::as_array));
        let file = span
            .and_then(|s| s.get("file_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\\', "/");
        let line_num = span
            .and_then(|s| s.get("line_start"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let col_num = span
            .and_then(|s| s.get("column_start"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let code = msg
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str);
        let message = msg
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("");
        let target_key = {
            let t_name = obj
                .get("target")
                .and_then(|t| t.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let t_kind = obj
                .get("target")
                .and_then(|t| t.get("kind"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default();
            let t_test = obj
                .get("profile")
                .and_then(|p| p.get("test"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            format!("{t_name}|{t_kind}|{t_test}")
        };

        let file_ci = file.to_ascii_lowercase();
        let code_str = code.unwrap_or("").to_string();
        let exact_key = (
            file_ci.clone(),
            line_num,
            col_num,
            severity,
            code_str.clone(),
            message.to_string(),
        );
        if !seen_exact.insert(exact_key) {
            continue;
        }
        if line_num > 0 && !code_str.is_empty() {
            let loc_key = (file_ci, line_num, col_num, severity, code_str);
            if let Some(prev_target) = seen_by_loc.get(&loc_key) {
                if prev_target != &target_key {
                    continue;
                }
            } else {
                seen_by_loc.insert(loc_key, target_key);
            }
        }

        let mut diag = json!({
            "file": file,
            "line": line_num,
            "col": col_num,
            "severity": severity,
            "message": message,
        });
        if let Some(c) = code {
            diag["code"] = json!(c);
        }
        items.push(diag);
    }
    items
}

fn select_primary_span(spans: Option<&Vec<Value>>) -> Option<&Value> {
    let spans = spans?;
    spans
        .iter()
        .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
        .or_else(|| spans.first())
}

/// Runs `rustfmt` on `full_path` (either `--check` for preview or in-place for apply/commit).
pub async fn run_rustfmt(
    workspace_root: &Path,
    full_path: &Path,
    mode: &str,
) -> AgentResult {
    let is_preview = mode != "apply" && mode != "commit";
    let mut cmd = Command::new(rustfmt_binary());
    cmd.current_dir(workspace_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if is_preview {
        cmd.arg("--check");
    }
    cmd.arg(full_path);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match cmd.output().await {
        Ok(out) => out,
        Err(e) => {
            let mut res = AgentResult::error(format!("Failed to execute rustfmt: {e}"));
            if e.kind() == std::io::ErrorKind::NotFound {
                res.degraded = true;
                res.data = Some(json!({
                    "degradedReasons": ["rustfmt is not installed or not on PATH"],
                    "checksSkipped": ["rustfmt"],
                }));
            }
            return res;
        }
    };

    let rel = relative_path(workspace_root, full_path);
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = format!("{stdout}{stderr}").trim().to_string();

    if is_preview {
        let needs_format = exit_code != 0;
        let status = if needs_format { "ok" } else { "unchanged" };
        let summary = if needs_format {
            format!("rustfmt preview on '{rel}': formatting changes needed.")
        } else {
            format!("rustfmt preview on '{rel}': already formatted.")
        };
        return AgentResult {
            status: status.to_string(),
            summary,
            data: Some(json!({
                "mode": "preview",
                "file": rel,
                "needsFormat": needs_format,
                "exitCode": exit_code,
                "detail": detail,
            })),
            version: None,
            artifact: None,
            next: needs_format
                .then(|| vec![format!("cleanup(target=\"{rel}\", profile=\"format\", mode=\"apply\")")]),
            degraded: false,
        };
    }

    if exit_code == 0 {
        AgentResult::ok(
            format!("Formatted '{rel}' with rustfmt."),
            json!({
                "mode": "applied",
                "file": rel,
                "exitCode": 0,
            }),
        )
    } else {
        AgentResult {
            status: "error".to_string(),
            summary: format!("rustfmt failed on '{rel}' (exit {exit_code})."),
            data: Some(json!({
                "mode": "applied",
                "file": rel,
                "exitCode": exit_code,
                "detail": detail,
            })),
            version: None,
            artifact: None,
            next: None,
            degraded: false,
        }
    }
}

/// Returns git-modified `.rs` files inside `workspace_root` (best effort, never fails).
pub async fn git_modified_rust_files(workspace_root: &Path) -> Vec<PathBuf> {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace_root)
        .args(["status", "--porcelain"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let Ok(Ok(output)) = tokio::time::timeout(std::time::Duration::from_secs(3), cmd.output()).await
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files = Vec::new();
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let mut rel = line[3..].trim();
        // Handle rename format "old -> new"
        if let Some((_, rhs)) = rel.split_once(" -> ") {
            rel = rhs.trim();
        }
        let rel = rel.trim_matches('"');
        if !rel.to_ascii_lowercase().ends_with(".rs") {
            continue;
        }
        let full = normalize_path(&workspace_root.join(rel));
        if full.is_file() {
            files.push(full);
        }
    }
    files
}

pub(crate) fn cargo_binary() -> &'static str {
    if cfg!(windows) {
        "cargo.exe"
    } else {
        "cargo"
    }
}

fn rustfmt_binary() -> &'static str {
    if cfg!(windows) {
        "rustfmt.exe"
    } else {
        "rustfmt"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_opts<'a>(action: &'a str) -> CargoRunOptions<'a> {
        CargoRunOptions {
            action,
            crate_info: None,
            packages: &[],
            features: &[],
            all_features: false,
            no_default_features: false,
            target_dir: None,
            no_run: false,
            test_filter: None,
            test_target: None,
            bin_target: None,
            doc_tests: false,
            extra_filters: &[],
            test_args: &[],
            target_triple: None,
            exclude: &[],
            no_fail_fast: false,
            env_vars: &[],
            offset: 0,
            limit: 50,
            severity_filter: None,
            code_filter: None,
            is_verify: false,
            all_targets: false,
            deny_warnings: false,
            strict_lints: false,
            lib_only: false,
            release: false,
            tests_only: false,
            workspace_all: false,
            jobs: None,
            timeout_secs: None,
            soft_timeout_override: None,
        }
    }

    #[test]
    fn build_cargo_args_supports_features_packages_target_dir_no_run_and_fmt() {
        let pkgs = vec!["rdaw-nki".to_string(), "rdaw-ksp".to_string()];
        let feats = vec!["rdaw-ai/mcp".to_string(), "simd".to_string()];
        let mut opts = base_opts("clippy");
        opts.packages = &pkgs;
        opts.features = &feats;
        opts.target_dir = Some("target-main");
        opts.all_targets = true;
        opts.deny_warnings = true;
        assert_eq!(
            build_cargo_args(&opts),
            vec![
                "clippy",
                "-p",
                "rdaw-nki",
                "-p",
                "rdaw-ksp",
                "--features",
                "rdaw-ai/mcp,simd",
                "--target-dir",
                "target-main",
                "--all-targets",
                "--message-format=json",
                "--",
                "-D",
                "warnings",
            ]
        );

        let mut test_nr = base_opts("test");
        test_nr.all_features = true;
        test_nr.no_default_features = true;
        test_nr.no_run = true;
        assert_eq!(
            build_cargo_args(&test_nr),
            vec!["test", "--all-features", "--no-default-features", "--no-run"]
        );

        let fmt_chk = base_opts("fmt_check");
        assert_eq!(
            build_cargo_args(&fmt_chk),
            vec!["fmt", "--all", "--", "--check"]
        );
    }

    #[test]
    fn build_cargo_args_supports_integration_test_target_multiple_filters_and_test_args() {
        let cr = RustCrateInfo {
            name: "dxf-plan".to_string(),
            version: None,
            edition: None,
            root_dir: PathBuf::from("crates/dxf-plan"),
            manifest_path: PathBuf::from("crates/dxf-plan/Cargo.toml"),
            targets: vec![],
        };
        let filters = vec!["arch_guard_a".to_string(), "arch_guard_b".to_string()];
        let test_args = vec!["--nocapture".to_string()];
        let mut opts = base_opts("test");
        opts.crate_info = Some(&cr);
        opts.test_target = Some("it");
        opts.extra_filters = &filters;
        opts.test_args = &test_args;

        assert_eq!(
            build_cargo_args(&opts),
            vec![
                "test",
                "-p",
                "dxf-plan",
                "--test",
                "it",
                "--",
                "arch_guard_a",
                "arch_guard_b",
                "--nocapture",
            ]
        );
    }

    #[test]
    fn build_cargo_args_splits_multi_token_filter_after_double_dash_and_keeps_single_filter_positional() {
        let mut single = base_opts("test");
        single.test_filter = Some("smoke_test");
        assert_eq!(build_cargo_args(&single), vec!["test", "smoke_test"]);

        let mut multi = base_opts("test");
        multi.test_filter = Some("guard_one guard_two");
        assert_eq!(
            build_cargo_args(&multi),
            vec!["test", "--", "guard_one", "guard_two"]
        );

        let mut doc_bin = base_opts("test");
        doc_bin.bin_target = Some("my_cli");
        doc_bin.doc_tests = true;
        assert_eq!(
            build_cargo_args(&doc_bin),
            vec!["test", "--doc", "--bin", "my_cli"]
        );

        let excludes = vec!["dxf-viewer".to_string()];
        let mut wasm_check = base_opts("check");
        wasm_check.target_triple = Some("wasm32-unknown-unknown");
        wasm_check.exclude = &excludes;
        wasm_check.all_targets = true;
        assert_eq!(
            build_cargo_args(&wasm_check),
            vec![
                "check",
                "--workspace",
                "--exclude",
                "dxf-viewer",
                "--target",
                "wasm32-unknown-unknown",
                "--all-targets",
                "--message-format=json",
            ]
        );

        let mut nff = base_opts("test");
        nff.no_fail_fast = true;
        nff.exclude = &excludes;
        assert_eq!(
            build_cargo_args(&nff),
            vec!["test", "--workspace", "--exclude", "dxf-viewer", "--no-fail-fast"]
        );
    }

    #[test]
    fn build_cargo_args_strict_lint_profile_enables_production_clippy_rules() {
        let mut strict = base_opts("clippy");
        strict.strict_lints = true;
        strict.all_targets = false;
        let args = build_cargo_args(&strict);
        assert!(!args.contains(&"--all-targets".to_string()));
        assert!(args.contains(&"clippy::unwrap_used".to_string()));
        assert!(args.contains(&"clippy::expect_used".to_string()));
        assert!(args.contains(&"clippy::panic".to_string()));
        assert!(args.contains(&"clippy::await_holding_lock".to_string()));
        assert!(args.contains(&"warnings".to_string()));
    }

    #[test]
    fn looks_like_missing_clippy_detects_missing_subcommand() {
        assert!(looks_like_missing_clippy("error: no such command: `clippy`"));
        assert!(looks_like_missing_clippy(
            "error: the component 'clippy' is not installed for the toolchain 'stable'"
        ));
        assert!(!looks_like_missing_clippy("error[E0308]: mismatched types"));
    }

    #[test]
    fn build_cargo_args_supports_release_tests_workspace_and_jobs_and_ignores_release_on_fmt() {
        let mut rel = base_opts("build");
        rel.release = true;
        rel.workspace_all = true;
        rel.tests_only = true;
        rel.jobs = Some(4);
        assert_eq!(
            build_cargo_args(&rel),
            vec![
                "build",
                "--workspace",
                "--release",
                "-j",
                "4",
                "--tests",
                "--message-format=json",
            ]
        );

        let mut test_only = base_opts("test");
        test_only.release = true;
        test_only.tests_only = true;
        test_only.workspace_all = true;
        assert_eq!(
            build_cargo_args(&test_only),
            vec!["test", "--workspace", "--release", "--tests"]
        );

        let mut fmt = base_opts("fmt_check");
        fmt.release = true;
        fmt.jobs = Some(4);
        assert_eq!(build_cargo_args(&fmt), vec!["fmt", "--all", "--", "--check"]);
    }

    #[test]
    fn parse_cargo_json_diagnostics_deduplicates_all_targets_repeats() {
        let lib_e0308 = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":false},"message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":5,"column_start":9,"is_primary":true}]}}"#;
        let test_e0308 = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":true},"message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":5,"column_start":9,"is_primary":true}]}}"#;
        let bin_e0599 = r#"{"reason":"compiler-message","target":{"kind":["bin"],"name":"demo"},"profile":{"test":false},"message":{"message":"no method named `is_error` found for struct `AgentResult`","code":{"code":"E0599"},"level":"error","spans":[{"file_name":"src/foo.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
        let test_e0599 = r#"{"reason":"compiler-message","target":{"kind":["bin"],"name":"demo"},"profile":{"test":true},"message":{"message":"no method named `is_error` found for struct `rust_backend::AgentResult`","code":{"code":"E0599"},"level":"error","spans":[{"file_name":"src/foo.rs","line_start":10,"column_start":5,"is_primary":true}]}}"#;
        let second_line = r#"{"reason":"compiler-message","target":{"kind":["lib"],"name":"demo"},"profile":{"test":false},"message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":12,"column_start":5,"is_primary":true}]}}"#;

        let stdout = [lib_e0308, test_e0308, bin_e0599, test_e0599, second_line].join("\n");
        let diags = parse_cargo_json_diagnostics(&stdout);
        assert_eq!(diags.len(), 3, "expected 3 deduplicated diagnostics, got: {diags:?}");
        assert_eq!(diags[0]["code"], "E0308");
        assert_eq!(diags[0]["line"], 5);
        assert_eq!(diags[1]["code"], "E0599");
        assert_eq!(diags[1]["line"], 10);
        assert_eq!(diags[2]["code"], "E0308");
        assert_eq!(diags[2]["line"], 12);
    }
}
