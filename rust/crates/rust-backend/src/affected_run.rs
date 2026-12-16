use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use serde_json::{json, Value};
use tokio::task::JoinHandle;
use crate::cargo::{run_cargo_tracked_with_args, CargoRunOptions};
use crate::cargo_fmt_pre::{attach_fmt_note, run_cargo_fmt_pre_step};
use crate::target_dir::{resolve_effective_target_dir, strip_target_dir_tag};
use crate::AgentResult;
use super::git_changes::{
    collect_git_changed_files_excluding, is_untracked_lockfile, GitChangedFilesResult,
};
use crate::affected::{
    build_affected_cargo_args, compute_rust_affected_plan, escalated_plan, load_workspace_graph,
    RustAffectedPlan, WorkspaceGraph,
};

fn group_test_targets(
    graph: &WorkspaceGraph,
    targets: &[(String, String)],
) -> Vec<(Vec<String>, Vec<String>)> {
    if targets.is_empty() {
        return Vec::new();
    }
    let all_pkgs: BTreeSet<String> = targets.iter().map(|(p, _)| p.clone()).collect();
    let all_tests: BTreeSet<String> = targets.iter().map(|(_, t)| t.clone()).collect();
    let wanted: HashSet<(String, String)> = targets.iter().cloned().collect();

    let mut has_collision = false;
    for pkg in &graph.packages {
        if !all_pkgs.contains(&pkg.name) {
            continue;
        }
        for t in &pkg.targets {
            if t.kinds.iter().any(|k| k == "test")
                && all_tests.contains(&t.name)
                && !wanted.contains(&(pkg.name.clone(), t.name.clone()))
            {
                has_collision = true;
                break;
            }
        }
        if has_collision {
            break;
        }
    }

    if !has_collision {
        return vec![(
            all_pkgs.into_iter().collect(),
            all_tests.into_iter().collect(),
        )];
    }

    let mut by_pkg: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (p, t) in targets {
        by_pkg.entry(p.clone()).or_default().push(t.clone());
    }
    by_pkg
        .into_iter()
        .map(|(p, ts)| (vec![p], ts))
        .collect()
}

pub(crate) async fn handle_rust_build_changed(
    workspace_root: &Path,
    bg_handles: &Mutex<Vec<JoinHandle<()>>>,
    base_opts: CargoRunOptions<'_>,
    is_combo: bool,
    is_check_combo: bool,
    fmt: bool,
) -> AgentResult {
    let effective_target =
        resolve_effective_target_dir(workspace_root, base_opts.target_dir, base_opts.env_vars);
    let extra_ignored = [PathBuf::from(&effective_target.path)];
    let git_res = collect_git_changed_files_excluding(workspace_root, &extra_ignored).await;
    let changed_files = match git_res {
        GitChangedFilesResult::NotGitRepo(reason) => {
            return no_changes_result(
                format!("no changes (not a git repository: {reason}; nothing to run)."),
                Vec::new(),
                &reason,
            );
        }
        GitChangedFilesResult::Files { files, .. } => files
            .into_iter()
            .filter(|f| !is_untracked_lockfile(f))
            .collect::<Vec<_>>(),
    };

    if changed_files.is_empty() {
        return no_changes_result(
            "no changes (working tree clean; nothing to run).".to_string(),
            Vec::new(),
            "no changes",
        );
    }

    let plan = match load_workspace_graph(workspace_root).await {
        Ok(graph) => {
            let plan = compute_rust_affected_plan(&graph, &changed_files);
            if plan.no_changes {
                return no_changes_result(
                    "no changes (0 Rust/Cargo changed files; nothing to run).".to_string(),
                    plan.changed_files,
                    plan.reason.as_deref().unwrap_or("no Rust changes"),
                );
            }
            if !plan.escalated {
                return execute_partial_rust_plan(
                    workspace_root,
                    bg_handles,
                    &graph,
                    &plan,
                    &base_opts,
                    is_combo,
                    is_check_combo,
                    fmt,
                )
                .await;
            }
            plan
        }
        Err(err) => escalated_plan(
            &changed_files,
            &format!("cargo metadata failed: {err}"),
            0,
        ),
    };

    execute_escalated_rust_plan(
        workspace_root,
        bg_handles,
        &plan,
        &base_opts,
        is_combo,
        is_check_combo,
        fmt,
    )
    .await
}

fn no_changes_result(summary: String, changed_files: Vec<String>, reason: &str) -> AgentResult {
    AgentResult::ok(
        summary,
        json!({
            "affected": {
                "changedFiles": changed_files,
                "packages": [],
                "testTargets": [],
                "escalated": false,
                "reason": reason,
            }
        }),
    )
}

#[allow(clippy::too_many_arguments)]
async fn execute_escalated_rust_plan(
    workspace_root: &Path,
    bg_handles: &Mutex<Vec<JoinHandle<()>>>,
    plan: &RustAffectedPlan,
    base_opts: &CargoRunOptions<'_>,
    is_combo: bool,
    is_check_combo: bool,
    fmt: bool,
) -> AgentResult {
    let reason = plan
        .reason
        .as_deref()
        .unwrap_or("workspace-wide manifest changed");
    let fmt_outcome = if fmt && !matches!(base_opts.action, "fmt" | "fmt_check") {
        let target_dir_tag =
            resolve_effective_target_dir(workspace_root, base_opts.target_dir, base_opts.env_vars)
                .summary_tag();
        match run_cargo_fmt_pre_step(
            workspace_root,
            None,
            &[],
            base_opts.env_vars,
            base_opts.timeout_secs,
            &target_dir_tag,
        )
        .await
        {
            Ok(out) => Some(out),
            Err(mut err_res) => {
                err_res.summary = format!(
                    "FULL RUN (target=changed escalated: {reason})\n{}",
                    err_res.summary
                );
                attach_affected_json(&mut err_res, plan, Vec::new(), Vec::new());
                return err_res;
            }
        }
    } else {
        None
    };

    let mut res = run_combo_or_single_full(
        workspace_root,
        bg_handles,
        base_opts,
        is_combo,
        is_check_combo,
    )
    .await;
    if let Some(ref fmt_out) = fmt_outcome {
        attach_fmt_note(&mut res, fmt_out);
    }
    res.summary = format!("FULL RUN (target=changed escalated: {reason})\n{}", res.summary);
    attach_affected_json(&mut res, plan, Vec::new(), Vec::new());
    res
}

#[allow(clippy::too_many_arguments)]
async fn execute_partial_rust_plan(
    workspace_root: &Path,
    bg_handles: &Mutex<Vec<JoinHandle<()>>>,
    graph: &WorkspaceGraph,
    plan: &RustAffectedPlan,
    base_opts: &CargoRunOptions<'_>,
    is_combo: bool,
    is_check_combo: bool,
    fmt: bool,
) -> AgentResult {
    let mut all_affected_pkgs: BTreeSet<String> = plan.full_packages.iter().cloned().collect();
    for (p, _) in &plan.test_targets {
        all_affected_pkgs.insert(p.clone());
    }
    let fmt_pkgs: Vec<String> = all_affected_pkgs.iter().cloned().collect();

    let fmt_outcome = if fmt && !matches!(base_opts.action, "fmt" | "fmt_check") && !fmt_pkgs.is_empty() {
        let target_dir_tag =
            resolve_effective_target_dir(workspace_root, base_opts.target_dir, base_opts.env_vars)
                .summary_tag();
        match run_cargo_fmt_pre_step(
            workspace_root,
            None,
            &fmt_pkgs,
            base_opts.env_vars,
            base_opts.timeout_secs,
            &target_dir_tag,
        )
        .await
        {
            Ok(out) => Some(out),
            Err(mut err_res) => {
                let scope_header = format_partial_header(plan, &fmt_pkgs);
                err_res.summary = format!("{scope_header}\n{}", err_res.summary);
                attach_affected_json(&mut err_res, plan, fmt_pkgs, format_test_target_labels(&plan.test_targets));
                return err_res;
            }
        }
    } else {
        None
    };

    let mut invocations: Vec<(Vec<String>, Vec<String>, bool)> = Vec::new();
    if !plan.full_packages.is_empty() {
        invocations.push((plan.full_packages.clone(), Vec::new(), true));
    }
    for (pkgs, tests) in group_test_targets(graph, &plan.test_targets) {
        invocations.push((pkgs, tests, false));
    }

    let mut results: Vec<AgentResult> = Vec::with_capacity(invocations.len());
    for (pkgs, tests, lib_bins_tests) in &invocations {
        let label = format_invocation_scope_label(pkgs, tests);
        let res = run_combo_or_single_scoped(
            workspace_root,
            bg_handles,
            base_opts,
            is_combo,
            is_check_combo,
            pkgs,
            tests,
            *lib_bins_tests,
            label,
        )
        .await;
        let handed_off = res
            .data
            .as_ref()
            .and_then(|d| d.get("stillRunning"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        results.push(res);
        if handed_off {
            break;
        }
    }

    let mut merged = if results.len() == 1 {
        results.remove(0)
    } else {
        merge_agent_results(results)
    };

    if let Some(ref fmt_out) = fmt_outcome {
        attach_fmt_note(&mut merged, fmt_out);
    }

    let header = format_partial_header(plan, &fmt_pkgs);
    merged.summary = format!("{header}\n{}", merged.summary);
    attach_affected_json(
        &mut merged,
        plan,
        fmt_pkgs,
        format_test_target_labels(&plan.test_targets),
    );
    merged
}

async fn run_combo_or_single_full(
    workspace_root: &Path,
    bg_handles: &Mutex<Vec<JoinHandle<()>>>,
    base_opts: &CargoRunOptions<'_>,
    is_combo: bool,
    is_check_combo: bool,
) -> AgentResult {
    if is_combo {
        let lint_action = if is_check_combo { "check" } else { "clippy" };
        let lint_opts = CargoRunOptions {
            action: lint_action,
            no_run: false,
            test_filter: None,
            test_target: None,
            bin_target: None,
            doc_tests: false,
            extra_filters: &[],
            test_args: &[],
            no_fail_fast: false,
            lib_only: false,
            ..*base_opts
        };
        let lint_res = crate::cargo::run_cargo_tracked(workspace_root, lint_opts, Some(bg_handles)).await;
        if is_still_running_or_failed(&lint_res) {
            return lint_res;
        }
        let test_opts = CargoRunOptions {
            action: "test",
            severity_filter: None,
            code_filter: None,
            all_targets: false,
            deny_warnings: false,
            strict_lints: false,
            ..*base_opts
        };
        let test_res = crate::cargo::run_cargo_tracked(workspace_root, test_opts, Some(bg_handles)).await;
        return merge_lint_and_test(lint_res, test_res, base_opts.strict_lints && lint_action == "clippy");
    }

    let args = crate::cargo::build_cargo_args(base_opts);
    run_cargo_tracked_with_args(workspace_root, args, None, base_opts, Some(bg_handles)).await
}

#[allow(clippy::too_many_arguments)]
async fn run_combo_or_single_scoped(
    workspace_root: &Path,
    bg_handles: &Mutex<Vec<JoinHandle<()>>>,
    base_opts: &CargoRunOptions<'_>,
    is_combo: bool,
    is_check_combo: bool,
    packages: &[String],
    test_targets: &[String],
    lib_bins_tests: bool,
    scope_label: String,
) -> AgentResult {
    if is_combo {
        let lint_action = if is_check_combo { "check" } else { "clippy" };
        let lint_opts = CargoRunOptions {
            action: lint_action,
            no_run: false,
            test_filter: None,
            test_target: None,
            bin_target: None,
            doc_tests: false,
            extra_filters: &[],
            test_args: &[],
            no_fail_fast: false,
            lib_only: false,
            ..*base_opts
        };
        let lint_args = build_affected_cargo_args(
            lint_action,
            packages,
            test_targets,
            lib_bins_tests,
            &lint_opts,
        );
        let lint_res = run_cargo_tracked_with_args(
            workspace_root,
            lint_args,
            Some(scope_label.clone()),
            &lint_opts,
            Some(bg_handles),
        )
        .await;
        if is_still_running_or_failed(&lint_res) {
            return lint_res;
        }

        let test_opts = CargoRunOptions {
            action: "test",
            severity_filter: None,
            code_filter: None,
            all_targets: false,
            deny_warnings: false,
            strict_lints: false,
            ..*base_opts
        };
        let test_args = build_affected_cargo_args(
            "test",
            packages,
            test_targets,
            lib_bins_tests,
            &test_opts,
        );
        let test_res = run_cargo_tracked_with_args(
            workspace_root,
            test_args,
            Some(scope_label),
            &test_opts,
            Some(bg_handles),
        )
        .await;
        return merge_lint_and_test(lint_res, test_res, base_opts.strict_lints && lint_action == "clippy");
    }

    let args = build_affected_cargo_args(
        base_opts.action,
        packages,
        test_targets,
        lib_bins_tests,
        base_opts,
    );
    run_cargo_tracked_with_args(
        workspace_root,
        args,
        Some(scope_label),
        base_opts,
        Some(bg_handles),
    )
    .await
}

fn is_still_running_or_failed(res: &AgentResult) -> bool {
    let still_running = res
        .data
        .as_ref()
        .and_then(|d| d.get("stillRunning"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exit_code = res
        .data
        .as_ref()
        .and_then(|d| d.get("exitCode"))
        .and_then(Value::as_i64)
        .unwrap_or(if res.status == "ok" { 0 } else { 1 });
    still_running || exit_code != 0 || res.status != "ok"
}

fn merge_lint_and_test(
    lint_res: AgentResult,
    test_res: AgentResult,
    is_strict_clippy: bool,
) -> AgentResult {
    let lint_exit = lint_res
        .data
        .as_ref()
        .and_then(|d| d.get("exitCode"))
        .and_then(Value::as_i64)
        .unwrap_or(if lint_res.status == "ok" { 0 } else { 1 });
    let mut merged_data = test_res.data.unwrap_or_else(|| json!({}));
    if let Value::Object(ref mut map) = merged_data {
        map.insert("lintSummary".to_string(), json!(lint_res.summary));
        map.insert("lintExitCode".to_string(), json!(lint_exit));
        if is_strict_clippy {
            map.insert("lintProfile".to_string(), json!("strict"));
        }
    }
    let lint_head = strip_target_dir_tag(&lint_res.summary);
    AgentResult {
        status: test_res.status,
        summary: format!("{lint_head} | {}", test_res.summary),
        data: Some(merged_data),
        version: test_res.version,
        artifact: test_res.artifact.or(lint_res.artifact),
        next: test_res.next,
        degraded: lint_res.degraded || test_res.degraded,
    }
}

fn merge_agent_results(results: Vec<AgentResult>) -> AgentResult {
    let mut status = "ok";
    let mut degraded = false;
    let mut summaries = Vec::new();
    let mut artifact: Option<String> = None;
    let mut next: Vec<String> = Vec::new();

    let mut total_passed = 0u64;
    let mut total_failed = 0u64;
    let mut total_ignored = 0u64;
    let mut total_dur = 0.0f64;
    let mut exit_code = 0i64;
    let mut failed_tests: Vec<Value> = Vec::new();
    let mut result_lines: Vec<Value> = Vec::new();
    let mut compile_errors: Vec<Value> = Vec::new();
    let mut outputs: Vec<String> = Vec::new();
    let mut still_running = false;
    let mut compile_failed = false;

    for (idx, r) in results.into_iter().enumerate() {
        if r.status != "ok" {
            status = "error";
        }
        degraded |= r.degraded;
        if let Some(a) = r.artifact {
            artifact = Some(a);
        }
        if let Some(n) = r.next {
            next.extend(n);
        }
        let clean_sum = if idx > 0 {
            r.summary
        } else {
            strip_target_dir_tag(&r.summary).to_string()
        };
        summaries.push(clean_sum);
        if let Some(d) = r.data {
            total_passed += d.get("passed").and_then(Value::as_u64).unwrap_or(0);
            total_failed += d.get("failed").and_then(Value::as_u64).unwrap_or(0);
            total_ignored += d.get("ignored").and_then(Value::as_u64).unwrap_or(0);
            total_dur += d.get("durationSeconds").and_then(Value::as_f64).unwrap_or(0.0);
            let ec = d.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
            if ec != 0 {
                exit_code = ec;
            }
            if d.get("stillRunning").and_then(Value::as_bool) == Some(true) {
                still_running = true;
            }
            if d.get("compileFailed").and_then(Value::as_bool) == Some(true) {
                compile_failed = true;
            }
            if let Some(arr) = d.get("failedTests").and_then(Value::as_array) {
                failed_tests.extend(arr.iter().cloned());
            }
            if let Some(arr) = d.get("resultLines").and_then(Value::as_array) {
                result_lines.extend(arr.iter().cloned());
            }
            if let Some(arr) = d.get("compileErrors").and_then(Value::as_array) {
                compile_errors.extend(arr.iter().cloned());
            }
            if let Some(out) = d.get("output").and_then(Value::as_str) {
                if !out.trim().is_empty() {
                    outputs.push(out.to_string());
                }
            }
        }
    }

    let mut data = json!({
        "exitCode": exit_code,
        "durationSeconds": total_dur,
        "passed": total_passed,
        "failed": total_failed,
        "ignored": total_ignored,
        "failedTests": failed_tests,
        "resultLines": result_lines,
        "output": outputs.join("\n"),
    });
    if still_running {
        data["stillRunning"] = json!(true);
    }
    if compile_failed {
        data["compileFailed"] = json!(true);
        data["compileErrors"] = json!(compile_errors);
    }

    AgentResult {
        status: status.to_string(),
        summary: summaries.join(" | "),
        data: Some(data),
        version: None,
        artifact,
        next: (!next.is_empty()).then_some(next),
        degraded,
    }
}

fn format_invocation_scope_label(packages: &[String], test_targets: &[String]) -> String {
    let mut s = String::new();
    for p in packages {
        s.push_str(" -p ");
        s.push_str(p);
    }
    for t in test_targets {
        s.push_str(" --test ");
        s.push_str(t);
    }
    s
}

fn format_partial_header(plan: &RustAffectedPlan, ran_pkgs: &[String]) -> String {
    let mut parts = Vec::new();
    if !plan.full_packages.is_empty() {
        parts.push(
            plan.full_packages
                .iter()
                .map(|p| format!("-p {p}"))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    for (p, t) in &plan.test_targets {
        parts.push(format!("-p {p} --test {t}"));
    }
    let ran_list = if parts.is_empty() {
        "none".to_string()
    } else {
        parts.join(", ")
    };
    let not_run = plan.total_packages.saturating_sub(ran_pkgs.len());
    format!(
        "PARTIAL CHECK (target=changed): ran {ran_list} for {} changed file(s); not run: {not_run} other package(s)",
        plan.changed_files.len()
    )
}

fn format_test_target_labels(test_targets: &[(String, String)]) -> Vec<String> {
    test_targets
        .iter()
        .map(|(p, t)| format!("-p {p} --test {t}"))
        .collect()
}

fn attach_affected_json(
    res: &mut AgentResult,
    plan: &RustAffectedPlan,
    packages: Vec<String>,
    test_targets: Vec<String>,
) {
    let data = res.data.get_or_insert_with(|| json!({}));
    if let Value::Object(ref mut map) = data {
        map.insert(
            "affected".to_string(),
            json!({
                "changedFiles": plan.changed_files,
                "packages": packages,
                "testTargets": test_targets,
                "escalated": plan.escalated,
                "reason": plan.reason,
            }),
        );
    }
}
