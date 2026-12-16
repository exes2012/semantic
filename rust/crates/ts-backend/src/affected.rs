use std::path::Path;
use std::time::Duration;

use rust_backend::affected::{
    collect_git_changed_files, is_untracked_lockfile, GitChangedFile, GitChangedFilesResult,
};
use rust_backend::bg_build::resolve_soft_build_timeout;
use rust_backend::AgentResult;
use serde_json::{json, Value};

use crate::backend::TsWorkspaceBackend;
use crate::build::local_node_bin;
use crate::build_fmt_summary::{append_ts_fmt_note, npx_cmd};
use crate::syntax::{is_html_file, is_ts_or_js_file};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TsChangedPlan {
    NoChanges {
        changed_files: Vec<String>,
        reason: String,
    },
    Targeted {
        prog: String,
        args: Vec<String>,
        label: String,
        scope_desc: String,
        not_run_desc: String,
        changed_files: Vec<String>,
        test_targets: Vec<String>,
    },
    EscalatedFull {
        changed_files: Vec<String>,
        reason: String,
    },
}

pub(crate) fn is_ts_config_or_manifest(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    let name = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        name,
        "package.json"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "nx.json"
            | "angular.json"
    ) || (name.starts_with("tsconfig") && name.ends_with(".json"))
        || name.starts_with("jest.config.")
        || name.starts_with("vitest.config.")
        || name.starts_with("vite.config.")
}

fn is_ts_relevant_file(rel: &str) -> bool {
    let p = Path::new(rel);
    is_ts_or_js_file(p) || is_html_file(p) || is_ts_config_or_manifest(rel) || {
        let l = rel.to_ascii_lowercase();
        l.ends_with(".scss") || l.ends_with(".css") || l.ends_with(".less")
    }
}

fn read_package_json(root: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(root.join("package.json")).ok()?;
    serde_json::from_str::<Value>(&text).ok()
}

fn has_pkg_dep(pkg: &Value, needle: &str) -> bool {
    for section in ["dependencies", "devDependencies", "peerDependencies"] {
        if pkg
            .get(section)
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(needle))
        {
            return true;
        }
    }
    false
}

fn has_jest_setup(root: &Path, pkg: Option<&Value>) -> bool {
    for cfg in [
        "jest.config.js",
        "jest.config.ts",
        "jest.config.mjs",
        "jest.config.cjs",
        "jest.config.json",
    ] {
        if root.join(cfg).is_file() {
            return true;
        }
    }
    let Some(pkg) = pkg else {
        return false;
    };
    if pkg.get("jest").is_some()
        || has_pkg_dep(pkg, "jest")
        || has_pkg_dep(pkg, "ts-jest")
        || has_pkg_dep(pkg, "@angular-builders/jest")
        || has_pkg_dep(pkg, "jest-preset-angular")
    {
        return true;
    }
    pkg.get("scripts")
        .and_then(|s| s.get("test"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("jest"))
}

fn has_vitest_setup(root: &Path, pkg: Option<&Value>) -> bool {
    for cfg in [
        "vitest.config.ts",
        "vitest.config.js",
        "vitest.config.mts",
        "vitest.config.cts",
        "vitest.config.mjs",
        "vitest.config.cjs",
    ] {
        if root.join(cfg).is_file() {
            return true;
        }
    }
    let Some(pkg) = pkg else {
        return false;
    };
    if has_pkg_dep(pkg, "vitest") {
        return true;
    }
    pkg.get("scripts")
        .and_then(|s| s.get("test"))
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("vitest"))
}

/// Pure affected-test command planner for TypeScript/Angular/JS workspaces.
pub(crate) fn select_ts_changed_plan(
    root: &Path,
    changed_files: &[GitChangedFile],
    filter: Option<&str>,
) -> TsChangedPlan {
    if changed_files.is_empty() {
        return TsChangedPlan::NoChanges {
            changed_files: Vec::new(),
            reason: "no changes".to_string(),
        };
    }

    let mut relevant: Vec<String> = Vec::new();
    let mut existing_ts_js: Vec<String> = Vec::new();
    let mut config_changed = false;

    for f in changed_files {
        if is_untracked_lockfile(f) || !is_ts_relevant_file(&f.rel_path) {
            continue;
        }
        relevant.push(f.rel_path.clone());
        if is_ts_config_or_manifest(&f.rel_path) {
            config_changed = true;
        } else if f.exists && is_ts_or_js_file(Path::new(&f.rel_path)) {
            existing_ts_js.push(f.rel_path.clone());
        }
    }

    if relevant.is_empty() {
        return TsChangedPlan::NoChanges {
            changed_files: Vec::new(),
            reason: "no TypeScript/JavaScript/config changed files".to_string(),
        };
    }

    if root.join("nx.json").is_file() {
        let mut nx_args = vec!["affected".to_string(), "-t".to_string(), "test".to_string()];
        if let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) {
            nx_args.push(format!("--testPathPattern={f}"));
        }
        let (prog, args) = match local_node_bin(root, "nx") {
            Some(bin) => (bin, nx_args),
            None => {
                let mut full = vec!["nx".to_string()];
                full.extend(nx_args);
                npx_cmd(&full)
            }
        };
        return TsChangedPlan::Targeted {
            prog,
            args,
            label: "nx affected -t test".to_string(),
            scope_desc: "nx affected -t test".to_string(),
            not_run_desc: "unaffected nx projects".to_string(),
            changed_files: relevant,
            test_targets: vec!["nx affected -t test".to_string()],
        };
    }

    let pkg = read_package_json(root);
    if has_jest_setup(root, pkg.as_ref()) {
        if config_changed || existing_ts_js.is_empty() {
            let reason = if config_changed {
                "package.json/tsconfig/jest config changed"
            } else {
                "no existing TS/JS files in changed set"
            };
            return TsChangedPlan::EscalatedFull {
                changed_files: relevant,
                reason: reason.to_string(),
            };
        }
        let mut jest_args = vec!["--findRelatedTests".to_string()];
        jest_args.extend(existing_ts_js.iter().cloned());
        if let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) {
            jest_args.push(f.to_string());
        }
        let (prog, args) = match local_node_bin(root, "jest") {
            Some(bin) => (bin, jest_args),
            None => {
                let mut full = vec!["jest".to_string()];
                full.extend(jest_args);
                npx_cmd(&full)
            }
        };
        let n_files = existing_ts_js.len();
        return TsChangedPlan::Targeted {
            prog,
            args,
            label: "jest --findRelatedTests".to_string(),
            scope_desc: format!("jest --findRelatedTests ({n_files} file(s))"),
            not_run_desc: "unrelated test suites".to_string(),
            changed_files: relevant,
            test_targets: existing_ts_js,
        };
    }

    if has_vitest_setup(root, pkg.as_ref()) {
        if config_changed || existing_ts_js.is_empty() {
            let reason = if config_changed {
                "package.json/tsconfig/vitest config changed"
            } else {
                "no existing TS/JS files in changed set"
            };
            return TsChangedPlan::EscalatedFull {
                changed_files: relevant,
                reason: reason.to_string(),
            };
        }
        let mut vitest_args = vec!["related".to_string()];
        vitest_args.extend(existing_ts_js.iter().cloned());
        vitest_args.push("--run".to_string());
        if let Some(f) = filter.map(str::trim).filter(|s| !s.is_empty()) {
            vitest_args.push(f.to_string());
        }
        let (prog, args) = match local_node_bin(root, "vitest") {
            Some(bin) => (bin, vitest_args),
            None => {
                let mut full = vec!["vitest".to_string()];
                full.extend(vitest_args);
                npx_cmd(&full)
            }
        };
        let n_files = existing_ts_js.len();
        return TsChangedPlan::Targeted {
            prog,
            args,
            label: "vitest related --run".to_string(),
            scope_desc: format!("vitest related ({n_files} file(s)) --run"),
            not_run_desc: "unrelated test suites".to_string(),
            changed_files: relevant,
            test_targets: existing_ts_js,
        };
    }

    TsChangedPlan::EscalatedFull {
        changed_files: relevant,
        reason: "no nx.json, jest, or vitest detected; running full project test".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_ts_build_changed(
    backend: &TsWorkspaceBackend,
    action: &str,
    filter: Option<&str>,
    tsconfig: Option<&str>,
    env_vars: &[(String, String)],
    severity_filter: Option<&str>,
    code_filter: Option<&str>,
    offset: usize,
    limit: usize,
    timeout_secs: Option<u64>,
    fmt_note: Option<&str>,
) -> AgentResult {
    let root = &backend.inner.workspace_root;
    let changed_files = match collect_git_changed_files(root).await {
        GitChangedFilesResult::NotGitRepo(reason) => {
            let mut res = AgentResult::ok(
                format!("no changes (not a git repository: {reason}; nothing to run)."),
                json!({
                    "affected": {
                        "changedFiles": [],
                        "packages": [],
                        "testTargets": [],
                        "escalated": false,
                        "reason": reason,
                    }
                }),
            );
            append_ts_fmt_note(&mut res, fmt_note);
            return res;
        }
        GitChangedFilesResult::Files { files, .. } => files
            .into_iter()
            .filter(|f| !is_untracked_lockfile(f))
            .collect::<Vec<_>>(),
    };

    let plan = select_ts_changed_plan(root, &changed_files, filter);
    match plan {
        TsChangedPlan::NoChanges {
            changed_files,
            reason,
        } => {
            let mut res = AgentResult::ok(
                format!("no changes ({reason}; nothing to run)."),
                json!({
                    "affected": {
                        "changedFiles": changed_files,
                        "packages": [],
                        "testTargets": [],
                        "escalated": false,
                        "reason": reason,
                    }
                }),
            );
            append_ts_fmt_note(&mut res, fmt_note);
            res
        }
        TsChangedPlan::Targeted {
            prog,
            args,
            label,
            scope_desc,
            not_run_desc,
            changed_files,
            test_targets,
        } => {
            let header = format!(
                "PARTIAL CHECK (target=changed): ran {scope_desc} for {} changed file(s); not run: {not_run_desc}",
                changed_files.len()
            );
            let is_combo = matches!(action, "build_test" | "check_test" | "clippy_test");
            let combo_started = std::time::Instant::now();
            let soft_total = resolve_soft_build_timeout();
            let mut check_summary: Option<String> = None;
            let mut check_artifact: Option<String> = None;
            let mut check_degraded = false;
            let mut soft_rem: Option<Duration> = None;
            if is_combo {
                let check_res = backend
                    .run_typecheck_command(
                        tsconfig,
                        env_vars,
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
                    let mut out = check_res;
                    out.summary = format!("{header}\n{}", out.summary);
                    attach_ts_affected(&mut out, &changed_files, &test_targets, false, None);
                    append_ts_fmt_note(&mut out, fmt_note);
                    return out;
                }
                check_summary = Some(check_res.summary);
                check_artifact = check_res.artifact;
                check_degraded = check_res.degraded;
                soft_rem = Some(
                    soft_total
                        .saturating_sub(combo_started.elapsed())
                        .max(Duration::from_millis(500)),
                );
            }
            let test_res = backend
                .exec_and_summarize_tool(
                    root,
                    &prog,
                    &args,
                    env_vars,
                    &label,
                    true,
                    timeout_secs,
                    soft_rem,
                )
                .await;
            let mut res =
                merge_ts_check_and_test(check_summary, check_artifact, check_degraded, test_res);
            res.summary = format!("{header}\n{}", res.summary);
            attach_ts_affected(&mut res, &changed_files, &test_targets, false, None);
            append_ts_fmt_note(&mut res, fmt_note);
            res
        }
        TsChangedPlan::EscalatedFull {
            changed_files,
            reason,
        } => {
            let header = format!("FULL RUN (target=changed escalated: {reason})");
            let is_combo = matches!(action, "build_test" | "check_test" | "clippy_test");
            let combo_started = std::time::Instant::now();
            let soft_total = resolve_soft_build_timeout();
            let mut check_summary: Option<String> = None;
            let mut check_artifact: Option<String> = None;
            let mut check_degraded = false;
            let mut soft_rem: Option<Duration> = None;
            if is_combo {
                let check_res = backend
                    .run_typecheck_command(
                        tsconfig,
                        env_vars,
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
                    let mut out = check_res;
                    out.summary = format!("{header}\n{}", out.summary);
                    attach_ts_affected(&mut out, &changed_files, &[], true, Some(&reason));
                    append_ts_fmt_note(&mut out, fmt_note);
                    return out;
                }
                check_summary = Some(check_res.summary);
                check_artifact = check_res.artifact;
                check_degraded = check_res.degraded;
                soft_rem = Some(
                    soft_total
                        .saturating_sub(combo_started.elapsed())
                        .max(Duration::from_millis(500)),
                );
            }
            let test_res = backend
                .run_ts_test(None, filter, env_vars, timeout_secs, soft_rem)
                .await;
            let mut res =
                merge_ts_check_and_test(check_summary, check_artifact, check_degraded, test_res);
            res.summary = format!("{header}\n{}", res.summary);
            attach_ts_affected(&mut res, &changed_files, &[], true, Some(&reason));
            append_ts_fmt_note(&mut res, fmt_note);
            res
        }
    }
}

fn merge_ts_check_and_test(
    check_summary: Option<String>,
    check_artifact: Option<String>,
    check_degraded: bool,
    test_res: AgentResult,
) -> AgentResult {
    let Some(cs) = check_summary else {
        return test_res;
    };
    let mut merged = test_res.data.unwrap_or_else(|| json!({}));
    if let Value::Object(ref mut m) = merged {
        m.insert("checkSummary".to_string(), json!(cs));
    }
    AgentResult {
        status: test_res.status,
        summary: format!("{cs} | {}", test_res.summary),
        data: Some(merged),
        version: None,
        artifact: test_res.artifact.or(check_artifact),
        next: test_res.next,
        degraded: check_degraded || test_res.degraded,
    }
}

fn attach_ts_affected(
    res: &mut AgentResult,
    changed_files: &[String],
    test_targets: &[String],
    escalated: bool,
    reason: Option<&str>,
) {
    let data = res.data.get_or_insert_with(|| json!({}));
    if let Value::Object(ref mut map) = data {
        map.insert(
            "affected".to_string(),
            json!({
                "changedFiles": changed_files,
                "packages": [],
                "testTargets": test_targets,
                "escalated": escalated,
                "reason": reason,
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command as StdCommand;

    fn ch(root: &Path, rel: &str) -> GitChangedFile {
        GitChangedFile {
            abs_path: root.join(rel),
            rel_path: rel.to_string(),
            exists: root.join(rel).exists(),
            tracked: true,
        }
    }

    #[test]
    fn ts_command_selection_prefers_nx_then_jest_then_vitest_else_escalates() {
        // 1. Nx workspace
        let nx_dir = tempfile::tempdir().unwrap();
        std::fs::write(nx_dir.path().join("nx.json"), "{}").unwrap();
        std::fs::create_dir_all(nx_dir.path().join("libs/a/src")).unwrap();
        std::fs::write(nx_dir.path().join("libs/a/src/index.ts"), "export const a = 1;").unwrap();
        let nx_plan = select_ts_changed_plan(
            nx_dir.path(),
            &[ch(nx_dir.path(), "libs/a/src/index.ts")],
            None,
        );
        match nx_plan {
            TsChangedPlan::Targeted { args, label, .. } => {
                assert_eq!(label, "nx affected -t test");
                assert!(args.windows(3).any(|w| w == ["affected", "-t", "test"]), "{args:?}");
            }
            other => panic!("expected nx Targeted plan, got {other:?}"),
        }

        // 2. Jest via jest.config.ts
        let jest_dir = tempfile::tempdir().unwrap();
        std::fs::write(jest_dir.path().join("jest.config.ts"), "export default {};").unwrap();
        std::fs::create_dir_all(jest_dir.path().join("src")).unwrap();
        std::fs::write(jest_dir.path().join("src/math.ts"), "export const add = (a: number, b: number) => a + b;").unwrap();
        let jest_plan = select_ts_changed_plan(
            jest_dir.path(),
            &[ch(jest_dir.path(), "src/math.ts")],
            None,
        );
        match jest_plan {
            TsChangedPlan::Targeted { args, label, .. } => {
                assert_eq!(label, "jest --findRelatedTests");
                assert!(
                    args.windows(2).any(|w| w == ["--findRelatedTests", "src/math.ts"]),
                    "{args:?}"
                );
            }
            other => panic!("expected jest Targeted plan, got {other:?}"),
        }

        // 3. Vitest via package.json devDependency
        let vitest_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            vitest_dir.path().join("package.json"),
            r#"{"name":"v","devDependencies":{"vitest":"^2.0.0"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(vitest_dir.path().join("src")).unwrap();
        std::fs::write(vitest_dir.path().join("src/app.ts"), "export const v = 1;").unwrap();
        let vitest_plan = select_ts_changed_plan(
            vitest_dir.path(),
            &[ch(vitest_dir.path(), "src/app.ts")],
            None,
        );
        match vitest_plan {
            TsChangedPlan::Targeted { args, label, .. } => {
                assert_eq!(label, "vitest related --run");
                assert!(
                    args.windows(3).any(|w| w == ["related", "src/app.ts", "--run"]),
                    "{args:?}"
                );
            }
            other => panic!("expected vitest Targeted plan, got {other:?}"),
        }

        // 4. Config change under Jest -> escalated full
        std::fs::write(jest_dir.path().join("package.json"), "{}").unwrap();
        let cfg_plan = select_ts_changed_plan(
            jest_dir.path(),
            &[ch(jest_dir.path(), "package.json")],
            None,
        );
        assert!(matches!(cfg_plan, TsChangedPlan::EscalatedFull { .. }));

        // 5. Fallback when no nx/jest/vitest -> escalated full
        let plain_dir = tempfile::tempdir().unwrap();
        std::fs::write(plain_dir.path().join("package.json"), r#"{"name":"plain","scripts":{"test":"node --test"}}"#).unwrap();
        std::fs::create_dir_all(plain_dir.path().join("src")).unwrap();
        std::fs::write(plain_dir.path().join("src/a.ts"), "export const x = 1;").unwrap();
        let plain_plan = select_ts_changed_plan(
            plain_dir.path(),
            &[ch(plain_dir.path(), "src/a.ts")],
            None,
        );
        assert!(matches!(plain_plan, TsChangedPlan::EscalatedFull { .. }));

        // 6. Non-TS change or untracked TS lockfile -> NoChanges; untracked lockfile + app.ts -> Targeted (not escalated)
        let doc_only = select_ts_changed_plan(
            jest_dir.path(),
            &[
                GitChangedFile {
                    abs_path: PathBuf::from("README.md"),
                    rel_path: "README.md".to_string(),
                    exists: true,
                    tracked: true,
                },
                GitChangedFile {
                    abs_path: jest_dir.path().join("package-lock.json"),
                    rel_path: "package-lock.json".to_string(),
                    exists: true,
                    tracked: false,
                },
            ],
            None,
        );
        assert!(matches!(doc_only, TsChangedPlan::NoChanges { .. }));

        let lock_plan = select_ts_changed_plan(
            jest_dir.path(),
            &[
                GitChangedFile {
                    abs_path: jest_dir.path().join("yarn.lock"),
                    rel_path: "yarn.lock".to_string(),
                    exists: true,
                    tracked: false,
                },
                ch(jest_dir.path(), "src/math.ts"),
            ],
            None,
        );
        assert!(matches!(lock_plan, TsChangedPlan::Targeted { ref changed_files, .. } if changed_files == &vec!["src/math.ts".to_string()]));
        assert!(matches!(
            select_ts_changed_plan(jest_dir.path(), &[ch(jest_dir.path(), "package-lock.json")], None),
            TsChangedPlan::EscalatedFull { .. }
        ));
    }

    #[tokio::test]
    async fn ts_build_changed_handles_non_git_and_fake_jest_end_to_end() {
        let non_git = tempfile::tempdir().unwrap();
        std::fs::write(non_git.path().join("package.json"), "{}").unwrap();
        let backend_ng = TsWorkspaceBackend::new(non_git.path().to_path_buf());
        let ng_res = backend_ng
            .handle_tool("build", json!({ "action": "test", "target": "changed" }))
            .await;
        assert_eq!(ng_res.status, "ok");
        assert!(ng_res.summary.contains("no changes"), "{}", ng_res.summary);

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for args in [
            &["init"][..],
            &["config", "user.email", "test@example.com"][..],
            &["config", "user.name", "Test"][..],
        ] {
            assert!(StdCommand::new("git").current_dir(root).args(args).status().unwrap().success());
        }
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(
            root.join("package.json"),
            r#"{"name":"jest-demo","devDependencies":{"jest":"^29.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("src/app.ts"), "export const a = 1;\n").unwrap();

        let script_js = bin_dir.join("jest.js");
        std::fs::write(
            &script_js,
            "console.log('ARGS=' + process.argv.slice(2).join(' ')); console.log('Tests: 1 passed, 1 total');\n",
        )
        .unwrap();
        if cfg!(windows) {
            std::fs::write(
                bin_dir.join("jest.cmd"),
                format!("@echo off\r\nnode \"{}\" %*\r\n", script_js.display()),
            )
            .unwrap();
        } else {
            let script = bin_dir.join("jest");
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

        assert!(StdCommand::new("git").current_dir(root).args(["add", "."]).status().unwrap().success());
        assert!(StdCommand::new("git").current_dir(root).args(["commit", "-m", "init"]).status().unwrap().success());

        std::fs::write(root.join("src/app.ts"), "export const a = 2;\n").unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let res = backend
            .handle_tool("build", json!({ "action": "test", "target": "changed" }))
            .await;
        assert_eq!(res.status, "ok", "unexpected TS changed error: {}", res.summary);
        let line1 = res.summary.lines().next().unwrap_or("");
        assert!(
            line1.starts_with("PARTIAL CHECK (target=changed): ran jest --findRelatedTests (1 file(s)) for 1 changed file(s)"),
            "unexpected line 1: {line1}"
        );
        let output = res.data.as_ref().unwrap()["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(output.contains("--findRelatedTests src/app.ts"), "{output}");
        assert_eq!(res.data.as_ref().unwrap()["affected"]["changedFiles"], json!(["src/app.ts"]));
        assert_eq!(res.data.as_ref().unwrap()["affected"]["escalated"], json!(false));
    }
}
