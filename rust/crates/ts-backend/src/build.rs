//! Synchronous TypeScript / Angular compiler (`ngc`, `tsc`), build (`ng`/`nx`), lint, and Jest test execution.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use regex::Regex;
use rust_backend::bg_build::{
    format_partial_running_log, resolve_soft_build_timeout, run_soft_bounded_command,
    spawn_bg_build_continuation, BackgroundProcess, SoftBoundedOutcome,
};
use rust_backend::build_log::store_build_log;
use rust_backend::process_exec::{
    resolve_build_timeout, resolve_pipe_grace, run_bounded_command, BoundedOutput,
};
use rust_backend::protocol::RustDiagnostic;
use rust_backend::uri::{is_inside_workspace, path_key, resolve_existing_file};
use rust_backend::AgentResult;
use serde_json::{json, Value};
use tokio::process::Command;

use crate::backend::{get_arg_str, get_str, get_usize, TsWorkspaceBackend};
use crate::syntax::is_ts_or_js_file;

const DEFAULT_VERIFY_LIMIT: usize = 50;
const MAX_VERIFY_LIMIT: usize = 500;

impl TsWorkspaceBackend {
    pub(crate) async fn handle_verify(&self, params: &Value) -> AgentResult {
        let level = get_str(params, "level")
            .or_else(|| get_str(params, "view"))
            .unwrap_or("semantic")
            .trim()
            .to_ascii_lowercase();
        let target = get_str(params, "target")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let scope = get_str(params, "scope")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_VERIFY_LIMIT)
            .clamp(1, MAX_VERIFY_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);
        let severity_filter = get_arg_str(params, "severity");
        let code_filter = get_arg_str(params, "code");

        // Full compiler / Angular strict template check when explicitly requested (`ngc` / `tsc` / `typecheck`).
        if matches!(level.as_str(), "ngc" | "tsc" | "typecheck" | "compiler") {
            let tsconfig = get_arg_str(params, "tsconfig").map(ToString::to_string);
            let env_vars = parse_env_map(params);
            let timeout_secs = parse_ts_u64(params, "timeoutSec");
            return self
                .run_typecheck_command(
                    tsconfig.as_deref(),
                    &env_vars,
                    severity_filter,
                    code_filter,
                    offset,
                    limit,
                    true,
                    timeout_secs,
                    None,
                )
                .await;
        }

        // Fast LSP diagnostics (`semantic` / `lsp`) on target(s), git-changed files, or opened files.
        let batch_targets: Vec<String> = params
            .get("targets")
            .or_else(|| params.get("arguments").and_then(|a| a.get("targets")))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        client.sync_all_opened_docs().await;

        let target_files: Vec<PathBuf> = if !batch_targets.is_empty() {
            batch_targets
                .iter()
                .filter_map(|t| resolve_existing_file(&self.inner.workspace_root, t))
                .filter(|p| is_ts_or_js_file(p))
                .collect()
        } else if let Some(single) = target
            .or(scope)
            .and_then(|t| resolve_existing_file(&self.inner.workspace_root, t))
            .filter(|p| is_ts_or_js_file(p))
        {
            vec![single]
        } else {
            self.collect_changed_ts_files(&client).await
        };

        let mut all_diags: Vec<RustDiagnostic> = Vec::new();
        let mut seen = HashSet::new();
        for f in &target_files {
            if let Ok(diags) = client.get_diagnostics(f).await {
                for d in diags {
                    let key = (
                        path_key(Path::new(&d.file)),
                        d.line,
                        d.column,
                        d.code.clone(),
                        d.message.clone(),
                    );
                    if seen.insert(key) {
                        all_diags.push(d);
                    }
                }
            }
        }
        if target_files.is_empty() {
            for d in client.get_all_cached_diagnostics() {
                let key = (
                    path_key(Path::new(&d.file)),
                    d.line,
                    d.column,
                    d.code.clone(),
                    d.message.clone(),
                );
                if seen.insert(key) {
                    all_diags.push(d);
                }
            }
        }

        self.build_verify_response(
            all_diags,
            target_files.len(),
            severity_filter,
            code_filter,
            offset,
            limit,
        )
    }

    pub(crate) async fn handle_build(&self, params: &Value) -> AgentResult {
        let action = get_str(params, "action")
            .unwrap_or("check")
            .trim()
            .to_ascii_lowercase();
        let target = get_str(params, "target")
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let project = get_arg_str(params, "project")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(target);
        let filter = get_arg_str(params, "filter")
            .or_else(|| get_arg_str(params, "testName"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let configuration = get_str(params, "configuration")
            .or_else(|| get_arg_str(params, "configuration"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let tsconfig = get_arg_str(params, "tsconfig");
        let env_vars = parse_env_map(params);
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_VERIFY_LIMIT)
            .clamp(1, MAX_VERIFY_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);
        let severity_filter = get_arg_str(params, "severity");
        let code_filter = get_arg_str(params, "code");
        let timeout_secs = parse_ts_u64(params, "timeoutSec");

        match action.as_str() {
            "check" | "typecheck" | "ngc" | "tsc" => {
                self.run_typecheck_command(
                    tsconfig,
                    &env_vars,
                    severity_filter,
                    code_filter,
                    offset,
                    limit,
                    false,
                    timeout_secs,
                    None,
                )
                .await
            }
            "test" => self.run_ts_test(project, filter, &env_vars, timeout_secs, None).await,
            "lint" => self.run_ts_lint(project, &env_vars, timeout_secs).await,
            "build" | "rebuild" => self.run_ts_build(project, configuration, &env_vars, timeout_secs).await,
            "build_test" | "check_test" | "clippy_test" => {
                let combo_started = std::time::Instant::now();
                let soft_total = resolve_soft_build_timeout();
                let check_res = self
                    .run_typecheck_command(
                        tsconfig,
                        &env_vars,
                        severity_filter,
                        code_filter,
                        offset,
                        limit,
                        false,
                        timeout_secs,
                        Some(soft_total),
                    )
                    .await;
                let still_running = check_res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("stillRunning"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if still_running || check_res.status != "ok" {
                    return check_res;
                }
                let remaining_soft = soft_total
                    .saturating_sub(combo_started.elapsed())
                    .max(Duration::from_millis(500));
                let test_res = self
                    .run_ts_test(project, filter, &env_vars, timeout_secs, Some(remaining_soft))
                    .await;
                let mut merged = test_res.data.unwrap_or_else(|| json!({}));
                if let Value::Object(ref mut m) = merged {
                    m.insert("checkSummary".to_string(), json!(check_res.summary));
                }
                AgentResult {
                    status: test_res.status,
                    summary: format!("{} | {}", check_res.summary, test_res.summary),
                    data: Some(merged),
                    version: None,
                    artifact: test_res.artifact.or(check_res.artifact),
                    next: test_res.next,
                    degraded: check_res.degraded || test_res.degraded,
                }
            }
            other => AgentResult::error(format!(
                "Unsupported TypeScript/Angular build action '{other}'. Use check, typecheck, build, lint, test, or check_test."
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_typecheck_command(
        &self,
        explicit_tsconfig: Option<&str>,
        env_vars: &[(String, String)],
        severity_filter: Option<&str>,
        code_filter: Option<&str>,
        offset: usize,
        limit: usize,
        is_verify: bool,
        timeout_secs: Option<u64>,
        soft_override: Option<Duration>,
    ) -> AgentResult {
        let root = &self.inner.workspace_root;
        let scripts = read_pkg_scripts(root);
        let ngc_bin = local_node_bin(root, "ngc");
        let tsc_bin = local_node_bin(root, "tsc");
        let is_angular = root.join("angular.json").is_file();
        let mut degraded_reasons: Vec<String> = Vec::new();
        let mut checks_skipped: Vec<String> = Vec::new();

        let (prog, args, label): (String, Vec<String>, String) = if let Some(cfg) = explicit_tsconfig {
            if let Some(ngc) = ngc_bin {
                (
                    ngc,
                    vec!["--noEmit".to_string(), "-p".to_string(), cfg.to_string()],
                    format!("ngc --noEmit -p {cfg}"),
                )
            } else if let Some(tsc) = tsc_bin {
                if is_angular {
                    degraded_reasons.push(
                        "Angular strict template check skipped: local ngc not found, fell back to tsc".to_string(),
                    );
                    checks_skipped.push("angular-templates".to_string());
                }
                (
                    tsc,
                    vec!["--noEmit".to_string(), "-p".to_string(), cfg.to_string()],
                    format!("tsc --noEmit -p {cfg}"),
                )
            } else {
                if is_angular {
                    degraded_reasons.push(
                        "Angular strict template check skipped: local ngc not found, fell back to global tsc".to_string(),
                    );
                    checks_skipped.push("angular-templates".to_string());
                }
                (
                    shell_cmd().0,
                    shell_cmd_args(&format!("tsc --noEmit -p {cfg}")),
                    format!("tsc --noEmit -p {cfg}"),
                )
            }
        } else if scripts.contains_key("typecheck") {
            let (p, a) = npm_run_cmd("typecheck", &[]);
            (p, a, "npm run typecheck".to_string())
        } else if let Some(ngc) = ngc_bin {
            let cfg = if root.join("tsconfig.app.json").is_file() {
                "tsconfig.app.json"
            } else {
                "tsconfig.json"
            };
            (
                ngc,
                vec!["--noEmit".to_string(), "-p".to_string(), cfg.to_string()],
                format!("ngc --noEmit -p {cfg}"),
            )
        } else if let Some(tsc) = tsc_bin {
            if is_angular {
                degraded_reasons.push(
                    "Angular strict template check skipped: local ngc not found, fell back to tsc".to_string(),
                );
                checks_skipped.push("angular-templates".to_string());
            }
            (
                tsc,
                vec!["--noEmit".to_string()],
                "tsc --noEmit".to_string(),
            )
        } else {
            if is_angular {
                degraded_reasons.push(
                    "Angular strict template check skipped: local ngc not found, fell back to global tsc".to_string(),
                );
                checks_skipped.push("angular-templates".to_string());
            }
            let (p, a) = (shell_cmd().0, shell_cmd_args("tsc --noEmit"));
            (p, a, "tsc --noEmit".to_string())
        };

        let timeout = resolve_build_timeout(timeout_secs);
        let soft_timeout = soft_override.unwrap_or_else(resolve_soft_build_timeout);
        let output = match exec_command_soft_bounded(root, &prog, &args, env_vars, soft_timeout, timeout).await {
            Ok(SoftBoundedOutcome::Finished(out)) => out,
            Ok(SoftBoundedOutcome::ContinuedInBackground { partial, bg }) => {
                return handoff_ts_to_background(root, &label, partial, *bg, timeout);
            }
            Err(e) => {
                let mut res = AgentResult::error(format!("Failed to execute {label}: {e}"));
                if e.kind() == std::io::ErrorKind::NotFound {
                    res.degraded = true;
                    res.data = Some(json!({
                        "degradedReasons": [format!("Required tool '{prog}' not found on PATH")],
                        "checksSkipped": [label],
                    }));
                }
                return res;
            }
        };
        let duration_seconds = output.duration_seconds;
        let exit_code = output.exit_code;
        let combined = format!("{}\n{}", output.stdout, output.stderr);
        let mut diags = parse_ts_ngc_diagnostics(&combined, root);
        if let Some(sev) = severity_filter {
            diags.retain(|d| d.severity.eq_ignore_ascii_case(sev));
        }
        if let Some(code) = code_filter {
            let needle = code.to_ascii_lowercase();
            diags.retain(|d| {
                d.code
                    .as_deref()
                    .is_some_and(|c| c.to_ascii_lowercase().contains(&needle))
            });
        }

        let errors = diags.iter().filter(|d| d.severity == "Error").count();
        let warnings = diags.iter().filter(|d| d.severity == "Warning").count();
        let total = diags.len();
        let page: Vec<Value> = diags
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|d| {
                json!({
                    "file": self.relative_path(Path::new(&d.file)),
                    "line": d.line,
                    "col": d.column,
                    "severity": d.severity,
                    "code": d.code,
                    "message": d.message,
                })
            })
            .collect();
        let returned = page.len();
        let truncated = offset + returned < total;
        if output.timed_out {
            degraded_reasons.push(format!(
                "{label} timed out after {}s (process tree terminated)",
                timeout.as_secs()
            ));
            checks_skipped.push(label.clone());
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
            "items": page,
        });
        if output.timed_out {
            data["timedOut"] = json!(true);
        }
        if output.pipe_force_closed {
            data["pipeForceClosed"] = json!(true);
        }
        if degraded {
            data["degradedReasons"] = json!(degraded_reasons);
            data["checksSkipped"] = json!(checks_skipped);
        }
        if truncated {
            data["nextOffset"] = json!(offset + returned);
        }
        if exit_code != 0 && errors == 0 {
            let tail: Vec<&str> = combined
                .lines()
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(15)
                .collect();
            let joined: String = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            if !joined.is_empty() {
                data["stderrTail"] = json!(joined);
            }
        }
        let mut artifact: Option<String> = None;
        if (exit_code != 0 || output.timed_out || truncated) && !combined.trim().is_empty() {
            if let Some(stored) = store_build_log(&combined) {
                data["totalLines"] = json!(stored.total_lines);
                if !stored.toc.is_empty() {
                    data["logToc"] = json!(stored.toc);
                }
                artifact = Some(stored.handle);
            }
        }
        let status = if !output.timed_out && (is_verify || exit_code == 0) {
            "ok"
        } else {
            "error"
        };
        let summary = if output.timed_out {
            format!(
                "{label} TIMED OUT after {}s ({errors} error(s), {warnings} warning(s) captured).",
                timeout.as_secs()
            )
        } else {
            format!(
                "{label} finished in {duration_seconds:.1}s (exit {exit_code}): {errors} error(s), {warnings} warning(s)."
            )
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

    async fn run_ts_build(
        &self,
        project: Option<&str>,
        configuration: Option<&str>,
        env_vars: &[(String, String)],
        timeout_secs: Option<u64>,
    ) -> AgentResult {
        let root = &self.inner.workspace_root;
        let is_nx = root.join("nx.json").is_file();
        let is_ng = root.join("angular.json").is_file();
        let cfg = configuration.unwrap_or("development");

        let (prog, args, label) = if is_nx {
            let proj = project.unwrap_or("web");
            let mut a = vec!["nx".to_string(), "build".to_string(), proj.to_string()];
            if configuration.is_some() {
                a.push("-c".to_string());
                a.push(cfg.to_string());
            }
            let (p, wrapped) = npx_cmd(&a);
            (p, wrapped, format!("nx build {proj}"))
        } else if is_ng {
            let mut a = vec![
                "ng".to_string(),
                "build".to_string(),
                "--configuration".to_string(),
                cfg.to_string(),
            ];
            if let Some(proj) = project {
                a.insert(2, proj.to_string());
            }
            let (p, wrapped) = npx_cmd(&a);
            (p, wrapped, format!("ng build --configuration {cfg}"))
        } else {
            let (p, wrapped) = npm_run_cmd("build", &[]);
            (p, wrapped, "npm run build".to_string())
        };

        self.exec_and_summarize_tool(root, &prog, &args, env_vars, &label, timeout_secs, None)
            .await
    }

    async fn run_ts_lint(
        &self,
        project: Option<&str>,
        env_vars: &[(String, String)],
        timeout_secs: Option<u64>,
    ) -> AgentResult {
        let root = &self.inner.workspace_root;
        let is_nx = root.join("nx.json").is_file();
        let (prog, args, label) = if is_nx {
            if let Some(proj) = project {
                let (p, a) = npx_cmd(&["nx".to_string(), "lint".to_string(), proj.to_string()]);
                (p, a, format!("nx lint {proj}"))
            } else {
                let (p, a) = npm_run_cmd("lint", &[]);
                (p, a, "npm run lint".to_string())
            }
        } else {
            let (p, a) = npm_run_cmd("lint", &[]);
            (p, a, "npm run lint".to_string())
        };
        self.exec_and_summarize_tool(root, &prog, &args, env_vars, &label, timeout_secs, None)
            .await
    }

    async fn run_ts_test(
        &self,
        project: Option<&str>,
        filter: Option<&str>,
        env_vars: &[(String, String)],
        timeout_secs: Option<u64>,
        soft_override: Option<Duration>,
    ) -> AgentResult {
        let root = &self.inner.workspace_root;
        let is_nx = root.join("nx.json").is_file();
        let jest_bin = local_node_bin(root, "jest");

        let (prog, args, label) = if is_nx {
            if let Some(proj) = project {
                let mut a = vec!["nx".to_string(), "test".to_string(), proj.to_string()];
                if let Some(f) = filter {
                    a.push(format!("--testPathPattern={f}"));
                }
                let (p, wrapped) = npx_cmd(&a);
                (p, wrapped, format!("nx test {proj}"))
            } else if let Some(f) = filter {
                if let Some(jb) = jest_bin {
                    (jb, vec![f.to_string()], format!("jest {f}"))
                } else {
                    let (p, wrapped) = npx_cmd(&["jest".to_string(), f.to_string()]);
                    (p, wrapped, format!("jest {f}"))
                }
            } else {
                let (p, a) = npm_run_cmd("test", &[]);
                (p, a, "npm test".to_string())
            }
        } else if let Some(f) = filter {
            if let Some(jb) = jest_bin {
                (jb, vec![f.to_string()], format!("jest {f}"))
            } else {
                let (p, a) = npm_run_cmd("test", &["--", f]);
                (p, a, format!("npm test -- {f}"))
            }
        } else {
            let (p, a) = npm_run_cmd("test", &[]);
            (p, a, "npm test".to_string())
        };

        self.exec_and_summarize_tool(root, &prog, &args, env_vars, &label, timeout_secs, soft_override)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn exec_and_summarize_tool(
        &self,
        root: &Path,
        prog: &str,
        args: &[String],
        env_vars: &[(String, String)],
        label: &str,
        timeout_secs: Option<u64>,
        soft_override: Option<Duration>,
    ) -> AgentResult {
        let timeout = resolve_build_timeout(timeout_secs);
        let soft_timeout = soft_override.unwrap_or_else(resolve_soft_build_timeout);
        let output = match exec_command_soft_bounded(root, prog, args, env_vars, soft_timeout, timeout).await {
            Ok(SoftBoundedOutcome::Finished(out)) => out,
            Ok(SoftBoundedOutcome::ContinuedInBackground { partial, bg }) => {
                return handoff_ts_to_background(root, label, partial, *bg, timeout);
            }
            Err(e) => {
                let mut res = AgentResult::error(format!("Failed to execute {label}: {e}"));
                if e.kind() == std::io::ErrorKind::NotFound {
                    res.degraded = true;
                    res.data = Some(json!({
                        "degradedReasons": [format!("Required tool '{prog}' not found on PATH")],
                        "checksSkipped": [label],
                    }));
                }
                return res;
            }
        };
        let duration_seconds = output.duration_seconds;
        let exit_code = output.exit_code;
        let combined = format!("{}\n{}", output.stdout, output.stderr);
        let diags = parse_ts_ngc_diagnostics(&combined, root);
        let non_empty_count = combined.lines().filter(|l| !l.trim().is_empty()).count();
        let lines: Vec<String> = combined
            .lines()
            .filter(|l| !l.trim().is_empty())
            .rev()
            .take(35)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let status = if exit_code == 0 && !output.timed_out { "ok" } else { "error" };
        let summary = if output.timed_out {
            format!("{label} TIMED OUT after {}s (process tree terminated).", timeout.as_secs())
        } else {
            format!(
                "{label} {} in {duration_seconds:.1}s (exit {exit_code}).",
                if exit_code == 0 { "passed" } else { "failed" }
            )
        };
        let mut data = json!({
            "exitCode": exit_code,
            "durationSeconds": duration_seconds,
            "lines": lines,
        });
        if output.timed_out {
            data["timedOut"] = json!(true);
            data["degradedReasons"] = json!([format!(
                "{label} timed out after {}s (process tree terminated)",
                timeout.as_secs()
            )]);
            data["checksSkipped"] = json!([label]);
        }
        if output.pipe_force_closed {
            data["pipeForceClosed"] = json!(true);
        }
        if !diags.is_empty() {
            let items: Vec<Value> = diags
                .into_iter()
                .take(40)
                .map(|d| {
                    json!({
                        "file": self.relative_path(Path::new(&d.file)),
                        "line": d.line,
                        "col": d.column,
                        "severity": d.severity,
                        "code": d.code,
                        "message": d.message,
                    })
                })
                .collect();
            data["items"] = json!(items);
        }
        let mut artifact: Option<String> = None;
        if (exit_code != 0 || output.timed_out || non_empty_count > 35) && !combined.trim().is_empty() {
            if let Some(stored) = store_build_log(&combined) {
                data["totalLines"] = json!(stored.total_lines);
                if !stored.toc.is_empty() {
                    data["logToc"] = json!(stored.toc);
                }
                artifact = Some(stored.handle);
            }
        }
        AgentResult {
            status: status.to_string(),
            summary,
            data: Some(data),
            version: None,
            artifact,
            next: None,
            degraded: output.timed_out,
        }
    }

    async fn collect_changed_ts_files(&self, client: &crate::lsp::TsLspClient) -> Vec<PathBuf> {
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for p in git_modified_ts_files(&self.inner.workspace_root).await {
            if p.is_file() && seen.insert(path_key(&p)) {
                files.push(p);
            }
        }
        if let Ok(recent) = self.inner.recently_modified.lock() {
            for (k, (p, _)) in recent.iter() {
                if p.is_file() && is_ts_or_js_file(p) && seen.insert(k.clone()) {
                    files.push(p.clone());
                }
            }
        }
        for p in client.opened_doc_paths().await {
            if p.is_file() && is_ts_or_js_file(&p) && seen.insert(path_key(&p)) {
                files.push(p);
            }
        }
        files
    }

    fn build_verify_response(
        &self,
        all: Vec<RustDiagnostic>,
        checked_files: usize,
        severity_filter: Option<&str>,
        code_filter: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        let mut filtered: Vec<RustDiagnostic> = all
            .into_iter()
            .filter(|d| {
                severity_filter.is_none_or(|s| d.severity.eq_ignore_ascii_case(s))
                    && code_filter.is_none_or(|c| {
                        d.code
                            .as_deref()
                            .is_some_and(|dc| dc.to_ascii_lowercase().contains(&c.to_ascii_lowercase()))
                    })
            })
            .collect();
        filtered.sort_by(|a, b| {
            let rank = |s: &str| if s.eq_ignore_ascii_case("error") { 0 } else { 1 };
            rank(&a.severity)
                .cmp(&rank(&b.severity))
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.line.cmp(&b.line))
        });

        let errors = filtered.iter().filter(|d| d.severity == "Error").count();
        let warnings = filtered.iter().filter(|d| d.severity == "Warning").count();
        let total = filtered.len();
        let page: Vec<Value> = filtered
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|d| {
                json!({
                    "file": self.relative_path(Path::new(&d.file)),
                    "line": d.line,
                    "col": d.column,
                    "severity": d.severity,
                    "code": d.code,
                    "message": d.message,
                })
            })
            .collect();
        let returned = page.len();
        let truncated = offset + returned < total;
        let mut data = json!({
            "errors": errors,
            "warnings": warnings,
            "checkedFiles": checked_files,
            "total": total,
            "returned": returned,
            "truncated": truncated,
            "items": page,
        });
        if truncated {
            data["nextOffset"] = json!(offset + returned);
        }
        AgentResult::ok(
            format!(
                "TypeScript verification ({checked_files} file(s)): {errors} error(s), {warnings} warning(s)."
            ),
            data,
        )
    }
}

/// Parses `tsc` / `ngc` diagnostics in BOTH standard formats:
/// - `src/app/foo.ts(12,5): error TS2339: Property 'x' does not exist...`
/// - `src/app/foo.component.html:14:9 - error NG8002: Can't bind to 'foo'...`
pub fn parse_ts_ngc_diagnostics(output: &str, workspace_root: &Path) -> Vec<RustDiagnostic> {
    let re_paren =
        Regex::new(r"^(.+?)\((\d+),(\d+)\):\s*(error|warning)\s+([A-Z]+\d+):\s*(.+)$").ok();
    let re_colon =
        Regex::new(r"^(?:Error:\s*)?(.+?):(\d+):(\d+)\s*-\s*(error|warning)\s+([A-Z]+\d+):\s*(.+)$")
            .ok();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in output.lines() {
        let line = raw_line.trim();
        let cap = re_paren
            .as_ref()
            .and_then(|r| r.captures(line))
            .or_else(|| re_colon.as_ref().and_then(|r| r.captures(line)));
        let Some(c) = cap else {
            continue;
        };
        let rel_or_abs = c[1].trim();
        let p = Path::new(rel_or_abs);
        let full = if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace_root.join(p)
        };
        let lnum: u32 = c[2].parse().unwrap_or(1);
        let col: u32 = c[3].parse().unwrap_or(1);
        let severity = if c[4].eq_ignore_ascii_case("error") {
            "Error"
        } else {
            "Warning"
        };
        let code = c[5].to_string();
        let msg = c[6].trim().to_string();
        let key = (path_key(&full), lnum, col, code.clone());
        if seen.insert(key) {
            out.push(RustDiagnostic {
                file: full.to_string_lossy().into_owned(),
                line: lnum,
                column: col,
                severity: severity.to_string(),
                code: Some(code),
                message: msg,
            });
        }
    }
    out
}

pub(crate) async fn git_modified_ts_files(workspace_root: &Path) -> Vec<PathBuf> {
    let mut cmd = Command::new("git");
    cmd.current_dir(workspace_root)
        .args(["status", "--porcelain", "-uall"]);
    let out = match run_bounded_command(cmd, Duration::from_secs(3), resolve_pipe_grace()).await {
        Ok(out) if !out.timed_out && out.exit_code == 0 => out,
        Ok(out) => {
            if out.timed_out {
                eprintln!("[ts-backend] git status timed out after 3s");
            } else {
                let detail = out.stderr.trim();
                eprintln!(
                    "[ts-backend] git status exited with {}{}",
                    out.exit_code,
                    if detail.is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                );
            }
            return Vec::new();
        }
        Err(e) => {
            eprintln!("[ts-backend] git status failed: {e}");
            return Vec::new();
        }
    };
    let mut files = Vec::new();
    for line in out.stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let raw = line[3..].trim();
        let path_part = raw.rsplit(" -> ").next().unwrap_or(raw).trim_matches('"');
        let full = workspace_root.join(path_part);
        if full.is_file() && is_ts_or_js_file(&full) && is_inside_workspace(workspace_root, &full) {
            files.push(full);
        }
    }
    files
}

fn local_node_bin(workspace_root: &Path, name: &str) -> Option<String> {
    let bin_name = if cfg!(windows) {
        format!("{name}.cmd")
    } else {
        name.to_string()
    };
    let mut cur = Some(workspace_root);
    for _ in 0..3 {
        let Some(dir) = cur else { break };
        let candidate = dir.join("node_modules").join(".bin").join(&bin_name);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
        cur = dir.parent();
    }
    None
}

fn read_pkg_scripts(workspace_root: &Path) -> std::collections::HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(workspace_root.join("package.json")) else {
        return std::collections::HashMap::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return std::collections::HashMap::new();
    };
    val.get("scripts")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_env_map(params: &Value) -> Vec<(String, String)> {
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

fn npm_run_cmd(script: &str, extra: &[&str]) -> (String, Vec<String>) {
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

fn npx_cmd(inner: &[String]) -> (String, Vec<String>) {
    if cfg!(windows) {
        let mut full = vec!["/C".to_string(), "npx.cmd".to_string()];
        full.extend(inner.iter().cloned());
        ("cmd.exe".to_string(), full)
    } else {
        ("npx".to_string(), inner.to_vec())
    }
}

fn shell_cmd() -> (String, &'static str) {
    if cfg!(windows) {
        ("cmd.exe".to_string(), "/C")
    } else {
        ("sh".to_string(), "-c")
    }
}

fn shell_cmd_args(command: &str) -> Vec<String> {
    vec![shell_cmd().1.to_string(), command.to_string()]
}

fn parse_ts_u64(params: &Value, key: &str) -> Option<u64> {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

async fn exec_command_soft_bounded(
    workspace_root: &Path,
    prog: &str,
    args: &[String],
    env_vars: &[(String, String)],
    soft_timeout: Duration,
    hard_timeout: Duration,
) -> std::io::Result<SoftBoundedOutcome> {
    let mut cmd = if cfg!(windows) && prog.to_ascii_lowercase().ends_with(".cmd") {
        let mut c = Command::new("cmd.exe");
        c.arg("/C").arg(prog).args(args);
        c
    } else {
        let mut c = Command::new(prog);
        c.args(args);
        c
    };
    cmd.current_dir(workspace_root);
    for (k, v) in env_vars {
        cmd.env(k, v);
    }
    run_soft_bounded_command(cmd, soft_timeout, hard_timeout, resolve_pipe_grace()).await
}

fn handoff_ts_to_background(
    workspace_root: &Path,
    label: &str,
    partial: BoundedOutput,
    bg: BackgroundProcess,
    hard_timeout: Duration,
) -> AgentResult {
    let combined = format!("{}\n{}", partial.stdout, partial.stderr);
    let partial_log = format_partial_running_log(
        &combined,
        label,
        partial.duration_seconds,
        hard_timeout.as_secs(),
    );
    let stored = store_build_log(&partial_log);
    let (artifact_id, artifact_handle, total_lines, toc) = match stored {
        Some(s) => (Some(s.id), Some(s.handle), Some(s.total_lines), s.toc),
        None => (None, None, None, Vec::new()),
    };
    let tail: String = combined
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
        "{label} still running after {:.1}s; continuing in background (hard limit {}s). Read {handle_str} or wait for next tool call for final result.",
        partial.duration_seconds,
        hard_timeout.as_secs()
    );
    if let (Some(id), Some(handle)) = (artifact_id, artifact_handle.clone()) {
        let label_owned = label.to_string();
        let hard_secs = hard_timeout.as_secs();
        spawn_bg_build_continuation(
            workspace_root.to_path_buf(),
            id,
            handle,
            label.to_string(),
            bg,
            move |final_out| {
                let raw = format!("{}\n{}", final_out.stdout, final_out.stderr);
                let final_summary = if final_out.timed_out {
                    format!("{label_owned} TIMED OUT after {hard_secs}s (hard limit reached).")
                } else {
                    format!(
                        "{label_owned} {} in {:.1}s (exit {}).",
                        if final_out.exit_code == 0 { "passed" } else { "failed" },
                        final_out.duration_seconds,
                        final_out.exit_code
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
