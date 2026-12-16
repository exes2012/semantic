use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use rust_backend::affected::{
    collect_git_changed_files_excluding, is_untracked_lockfile, GitChangedFilesResult,
};
use rust_backend::target_dir::resolve_effective_target_dir;
use serde_json::{json, Value};

use crate::routing::{route_unit, RouteDecision};
use crate::types::{AgentResult, WorkspaceUnit};

use super::build_routing::{is_build_relevant_file, unit_supports_action};
use super::WorkspaceContext;

impl WorkspaceContext {
    /// Routes `build(target="changed", ...)` across multi-unit repos without misinterpreting
    /// `"changed"` as a unit alias or test filter, merging affected runs when multiple units change.
    pub(super) async fn handle_build_changed(
        &self,
        params: Value,
        action: Option<&str>,
    ) -> AgentResult {
        if let Some(unit) = self.unique_forced_unit_for_changed(action, &params) {
            return self.call_unit(unit, "build", params).await;
        }

        let semantic_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_semantic()).collect();
        if semantic_units.len() <= 1 {
            return self.forward_single_tool("build", params, None).await;
        }

        let extra_ignored = self.collect_changed_ignored_target_dirs(&params);
        let changed_files = match collect_git_changed_files_excluding(&self.anchor.root, &extra_ignored).await {
            GitChangedFilesResult::NotGitRepo(reason) => {
                return AgentResult::ok(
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
            }
            GitChangedFilesResult::Files { files, .. } => files,
        };

        let mut per_unit_files: BTreeMap<String, (&WorkspaceUnit, Vec<String>)> = BTreeMap::new();
        let mut all_relevant_files: Vec<String> = Vec::new();
        for f in &changed_files {
            if is_untracked_lockfile(f) || !is_build_relevant_file(&f.rel_path) {
                continue;
            }
            all_relevant_files.push(f.rel_path.clone());
            if let RouteDecision::Unit(u) =
                route_unit(&self.units, &self.anchor.root, Some(&f.rel_path), None)
            {
                if u.kind.is_semantic() {
                    let key = u.alias.to_ascii_lowercase();
                    per_unit_files
                        .entry(key)
                        .or_insert_with(|| (u, Vec::new()))
                        .1
                        .push(f.rel_path.clone());
                }
            }
        }

        if all_relevant_files.is_empty() {
            return AgentResult::ok(
                "no changes (0 build-relevant changed files; nothing to run).".to_string(),
                json!({
                    "affected": {
                        "changedFiles": [],
                        "packages": [],
                        "testTargets": [],
                        "escalated": false,
                        "reason": "no build-relevant changes",
                    }
                }),
            );
        }

        let mut supported: Vec<&WorkspaceUnit> = Vec::new();
        let mut unsupported: Vec<&WorkspaceUnit> = Vec::new();
        for (unit, _) in per_unit_files.values() {
            if unit_supports_action(unit, action) {
                supported.push(*unit);
            } else {
                unsupported.push(*unit);
            }
        }

        if supported.is_empty() {
            let skipped: Vec<&str> = unsupported.iter().map(|u| u.alias.as_str()).collect();
            let act = action.unwrap_or("test");
            let msg = if skipped.is_empty() {
                "no changes (0 changed files mapped to semantic units; nothing to run)."
                    .to_string()
            } else {
                format!(
                    "no changes (0 changed files in units supporting '{act}'; skipped unit(s): {}).",
                    skipped.join(", ")
                )
            };
            return AgentResult::ok(
                msg,
                json!({
                    "affected": {
                        "changedFiles": all_relevant_files,
                        "packages": [],
                        "testTargets": [],
                        "escalated": false,
                        "reason": "no matching unit for action",
                    }
                }),
            );
        }

        if supported.len() == 1 && unsupported.is_empty() {
            return self.call_unit(supported[0], "build", params).await;
        }

        let unit_results = self.fanout_units(&supported, "build", params).await;
        merge_hub_changed_results(unit_results, &unsupported, &all_relevant_files)
    }

    fn collect_changed_ignored_target_dirs(&self, params: &Value) -> Vec<PathBuf> {
        let args = params.get("arguments");
        let target_dir = args
            .and_then(|a| a.get("targetDir"))
            .or_else(|| params.get("targetDir"))
            .and_then(Value::as_str);
        let env_pairs: Vec<(String, String)> = args
            .and_then(|a| a.get("env"))
            .or_else(|| params.get("env"))
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        self.units
            .iter()
            .filter(|u| u.kind.is_rust())
            .map(|u| {
                PathBuf::from(resolve_effective_target_dir(&u.root_dir, target_dir, &env_pairs).path)
            })
            .collect()
    }

    fn unique_forced_unit_for_changed(
        &self,
        action: Option<&str>,
        params: &Value,
    ) -> Option<&WorkspaceUnit> {
        let rust_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_rust()).collect();
        let dotnet_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_dotnet()).collect();
        let fe_units: Vec<&WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_frontend()).collect();

        let has_arg = |k: &str| {
            params.get(k).is_some()
                || params.get("arguments").and_then(|a| a.get(k)).is_some()
        };
        let has_rust_arg = [
            "packages",
            "crates",
            "features",
            "allFeatures",
            "noDefaultFeatures",
            "targetDir",
            "target_dir",
            "noRun",
            "release",
            "tests",
            "workspaceMembers",
            "allMembers",
            "jobs",
            "lib",
            "testTarget",
            "integrationTest",
            "bin",
            "binTarget",
            "doc",
            "filters",
            "testArgs",
            "extraArgs",
            "targetTriple",
            "triple",
            "exclude",
            "excludes",
            "noFailFast",
            "allTargets",
            "denyWarnings",
            "lintProfile",
            "strict",
        ]
        .iter()
        .any(|k| has_arg(k));
        if has_rust_arg && rust_units.len() == 1 {
            return Some(rust_units[0]);
        }
        if ["noRestore", "noBuild"].iter().any(|k| has_arg(k)) && dotnet_units.len() == 1 {
            return Some(dotnet_units[0]);
        }
        if has_arg("tsconfig") && fe_units.len() == 1 {
            return Some(fe_units[0]);
        }
        if matches!(
            action,
            Some("check" | "clippy" | "clippy+test" | "fmt" | "fmt_check")
        ) && rust_units.len() == 1
        {
            return Some(rust_units[0]);
        }
        if matches!(action, Some("restore" | "rebuild")) && dotnet_units.len() == 1 {
            return Some(dotnet_units[0]);
        }
        if matches!(action, Some("typecheck" | "ngc" | "tsc" | "lint")) && fe_units.len() == 1 {
            return Some(fe_units[0]);
        }
        None
    }
}

fn merge_hub_changed_results(
    results: Vec<(String, AgentResult)>,
    unsupported: &[&WorkspaceUnit],
    all_relevant_files: &[String],
) -> AgentResult {
    let mut status = "ok";
    let mut degraded = false;
    let mut artifact: Option<String> = None;
    let mut next: Vec<String> = Vec::new();

    let mut packages: BTreeSet<String> = BTreeSet::new();
    let mut test_targets: BTreeSet<String> = BTreeSet::new();
    let mut any_escalated = false;
    let mut any_partial = false;
    let mut esc_reasons: Vec<String> = Vec::new();
    let mut ran_segments: Vec<String> = Vec::new();
    let mut not_run_segments: Vec<String> = Vec::new();
    let mut detail_lines: Vec<String> = Vec::new();
    let mut merged_lines: Vec<Value> = Vec::new();
    let mut merged_items: Vec<Value> = Vec::new();
    let mut merged_failed: Vec<Value> = Vec::new();
    let mut unit_entries: Vec<Value> = Vec::new();

    for (alias, res) in results {
        let first_line = res.summary.lines().next().unwrap_or("").trim();
        if res.status == "ok" && first_line.starts_with("no changes") {
            detail_lines.push(format!("[{alias}] {}", res.summary));
            continue;
        }
        if res.status != "ok" {
            status = "error";
        }
        degraded |= res.degraded;
        if let Some(a) = res.artifact {
            artifact = Some(a);
        }
        if let Some(n) = res.next {
            next.extend(n);
        }
        detail_lines.push(format!("[{alias}] {}", res.summary));

        if let Some((ran_part, not_run_part)) = parse_partial_line1(first_line) {
            any_partial = true;
            ran_segments.push(format!("[{alias}] {ran_part}"));
            if !not_run_part.is_empty() {
                not_run_segments.push(format!("{alias}: {not_run_part}"));
            }
        } else if let Some(reason) = parse_escalated_line1(first_line) {
            any_escalated = true;
            esc_reasons.push(format!("{alias}: {reason}"));
            ran_segments.push(format!("[{alias}] full"));
        } else {
            ran_segments.push(format!("[{alias}] ran"));
        }

        if let Some(ref d) = res.data {
            if let Some(aff) = d.get("affected") {
                if let Some(arr) = aff.get("packages").and_then(Value::as_array) {
                    for p in arr.iter().filter_map(Value::as_str) {
                        packages.insert(p.to_string());
                    }
                }
                if let Some(arr) = aff.get("testTargets").and_then(Value::as_array) {
                    for t in arr.iter().filter_map(Value::as_str) {
                        test_targets.insert(t.to_string());
                    }
                }
                if aff.get("escalated").and_then(Value::as_bool) == Some(true) {
                    any_escalated = true;
                    if let Some(r) = aff.get("reason").and_then(Value::as_str) {
                        let tagged = format!("{alias}: {r}");
                        if !esc_reasons.contains(&tagged) {
                            esc_reasons.push(tagged);
                        }
                    }
                }
            }
            if let Some(arr) = d.get("lines").and_then(Value::as_array) {
                merged_lines.extend(arr.iter().cloned());
            }
            if let Some(arr) = d.get("items").and_then(Value::as_array) {
                merged_items.extend(arr.iter().cloned());
            }
            if let Some(arr) = d.get("failedTests").and_then(Value::as_array) {
                merged_failed.extend(arr.iter().cloned());
            }
            unit_entries.push(json!({
                "alias": alias,
                "status": res.status,
                "summary": res.summary,
                "data": d,
            }));
        }
    }

    if !unsupported.is_empty() {
        let skipped: Vec<&str> = unsupported.iter().map(|u| u.alias.as_str()).collect();
        not_run_segments.push(format!("{} unsupported unit(s) ({})", skipped.len(), skipped.join(", ")));
    }

    if ran_segments.is_empty() {
        return AgentResult::ok(
            "no changes (0 affected targets across workspace units; nothing to run).".to_string(),
            json!({
                "affected": {
                    "changedFiles": all_relevant_files,
                    "packages": [],
                    "testTargets": [],
                    "escalated": false,
                    "reason": "no changes",
                }
            }),
        );
    }

    let reason_val = if esc_reasons.is_empty() {
        Value::Null
    } else {
        Value::String(esc_reasons.join("; "))
    };
    let header = if any_escalated && !any_partial {
        format!("FULL RUN (target=changed escalated: {})", esc_reasons.join("; "))
    } else {
        let not_run = if not_run_segments.is_empty() {
            "0 other unit(s)".to_string()
        } else {
            not_run_segments.join("; ")
        };
        format!(
            "PARTIAL CHECK (target=changed): ran {} for {} changed file(s); not run: {not_run}",
            ran_segments.join(" + "),
            all_relevant_files.len(),
        )
    };

    let mut data = json!({
        "affected": {
            "changedFiles": all_relevant_files,
            "packages": packages.into_iter().collect::<Vec<_>>(),
            "testTargets": test_targets.into_iter().collect::<Vec<_>>(),
            "escalated": any_escalated,
            "reason": reason_val,
        },
        "units": unit_entries,
    });
    if !merged_lines.is_empty() {
        data["lines"] = Value::Array(merged_lines);
    }
    if !merged_items.is_empty() {
        data["items"] = Value::Array(merged_items);
    }
    if !merged_failed.is_empty() {
        data["failedTests"] = Value::Array(merged_failed);
    }

    AgentResult {
        status: status.to_string(),
        summary: format!("{header}\n{}", detail_lines.join("\n")),
        data: Some(data),
        version: None,
        artifact,
        next: (!next.is_empty()).then_some(next),
        degraded,
    }
}

fn parse_partial_line1(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix("PARTIAL CHECK (target=changed): ran ")?;
    let (ran_and_count, not_run) = rest.split_once("; not run: ")?;
    let (ran, _) = ran_and_count.rsplit_once(" for ")?;
    Some((ran.trim(), not_run.trim()))
}

fn parse_escalated_line1(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("FULL RUN (target=changed escalated: ")?;
    Some(rest.strip_suffix(')').unwrap_or(rest).trim())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command as StdCommand;

    use serde_json::json;

    use crate::hub::Hub;

    fn git(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}{}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn hub_target_changed_routes_single_and_merges_multi_unit_without_filter_leak() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        git(root, &["init"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Test"]);

        // Unit 1: Rust workspace under engine/ with a <- b + c
        std::fs::write(root.join(".gitignore"), "engine/target/\nweb/node_modules/\n").unwrap();
        std::fs::write(
            root.join("engine/Cargo.toml").tap_mkdir(),
            "[workspace]\nmembers = [\"a\", \"b\", \"c\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        for n in ["a", "b", "c"] {
            std::fs::create_dir_all(root.join(format!("engine/{n}/src"))).unwrap();
        }
        std::fs::write(
            root.join("engine/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("engine/a/src/lib.rs"),
            "pub fn base() -> i32 { 5 }\n#[test] fn a_ok() { assert_eq!(base(), 5); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("engine/b/Cargo.toml"),
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\na = { path = \"../a\" }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("engine/b/src/lib.rs"),
            "#[test] fn b_ok() { assert_eq!(a::base(), 5); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("engine/c/Cargo.toml"),
            "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("engine/c/src/lib.rs"),
            "#[test] fn c_must_not_run() { panic!(\"c ran unexpectedly\"); }\n",
        )
        .unwrap();

        // Unit 2: Frontend TS with fake local jest
        std::fs::create_dir_all(root.join("web/src")).unwrap();
        std::fs::create_dir_all(root.join("web/node_modules/.bin")).unwrap();
        std::fs::write(
            root.join("web/package.json"),
            r#"{"name":"web","devDependencies":{"jest":"^29.0.0","typescript":"^5.0.0"}}"#,
        )
        .unwrap();
        std::fs::write(root.join("web/tsconfig.json"), "{}").unwrap();
        std::fs::write(root.join("web/src/ui.ts"), "export const ui = 1;\n").unwrap();
        let jest_js = root.join("web/node_modules/.bin/jest.js");
        std::fs::write(
            &jest_js,
            "console.log('JEST_ARGS=' + process.argv.slice(2).join(' ')); console.log('Tests: 1 passed, 1 total');\n",
        )
        .unwrap();
        if cfg!(windows) {
            std::fs::write(
                root.join("web/node_modules/.bin/jest.cmd"),
                format!("@echo off\r\nnode \"{}\" %*\r\n", jest_js.display()),
            )
            .unwrap();
        } else {
            let p = root.join("web/node_modules/.bin/jest");
            std::fs::write(&p, format!("#!/bin/sh\nnode \"{}\" \"$@\"\n", jest_js.display())).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&p, perms).unwrap();
            }
        }

        let _ = StdCommand::new("cargo")
            .current_dir(root.join("engine"))
            .args(["generate-lockfile"])
            .output();

        git(root, &["add", "."]);
        git(root, &["commit", "-m", "init"]);

        let hub = Hub::discover(Some(root), None).expect("hub");

        // 1. Clean (even with untracked Cargo.lock / target / package-lock.json / dist) -> no changes
        std::fs::create_dir_all(root.join("engine/target/debug")).unwrap();
        std::fs::write(root.join("engine/target/debug/gen.rs"), "// gen\n").unwrap();
        std::fs::create_dir_all(root.join("web/dist")).unwrap();
        std::fs::write(root.join("web/dist/app.js"), "// out\n").unwrap();
        std::fs::write(root.join("web/package-lock.json"), "{}\n").unwrap();
        let clean = hub
            .dispatch("build", json!({ "action": "test", "target": "changed" }))
            .await;
        assert_eq!(clean.status, "ok", "{}", clean.summary);
        assert!(clean.summary.contains("no changes"), "{}", clean.summary);

        // 2. Only Rust a/src changed -> routes to engine, runs a & b, not c
        std::fs::write(
            root.join("engine/a/src/lib.rs"),
            "pub fn base() -> i32 { 5 }\n#[test] fn a_ok() { assert_eq!(base(), 5); }\n// edited\n",
        )
        .unwrap();
        let only_rust = hub
            .dispatch("build", json!({ "action": "test", "target": "changed" }))
            .await;
        assert_eq!(only_rust.status, "ok", "{}", only_rust.summary);
        assert!(
            only_rust
                .summary
                .lines()
                .next()
                .unwrap_or("")
                .starts_with("PARTIAL CHECK (target=changed): ran -p a -p b for 1 changed file(s); not run: 1 other package(s)"),
            "{}",
            only_rust.summary
        );

        // 3. Also edit web/src/ui.ts -> multi-unit merge runs both engine and web!
        std::fs::write(root.join("web/src/ui.ts"), "export const ui = 2;\n").unwrap();
        let both = hub
            .dispatch("build", json!({ "action": "test", "target": "changed" }))
            .await;
        assert_eq!(both.status, "ok", "merged multi-unit failed: {}", both.summary);
        let both_l1 = both.summary.lines().next().unwrap_or("");
        assert!(
            both_l1.starts_with("PARTIAL CHECK (target=changed): ran ")
                && both_l1.contains("[engine]")
                && both_l1.contains("[web]")
                && both_l1.contains("for 2 changed file(s); not run:"),
            "unexpected merged line 1: {both_l1}"
        );
        let both_aff = &both.data.as_ref().unwrap()["affected"];
        assert_eq!(both_aff["escalated"], json!(false));
        let pkgs = both_aff["packages"].as_array().unwrap();
        assert!(pkgs.contains(&json!("a")) && pkgs.contains(&json!("b")));

        // 4. Explicit alias prefix `engine::changed` scopes to engine only even when web is dirty
        let aliased = hub
            .dispatch(
                "build",
                json!({ "action": "test", "target": "engine::changed" }),
            )
            .await;
        assert_eq!(aliased.status, "ok", "{}", aliased.summary);
        assert!(
            aliased
                .summary
                .lines()
                .next()
                .unwrap_or("")
                .starts_with("PARTIAL CHECK (target=changed): ran -p a -p b"),
            "{}",
            aliased.summary
        );

        hub.shutdown().await;
    }

    trait TapMkdir: Sized {
        fn tap_mkdir(self) -> Self;
    }

    impl TapMkdir for std::path::PathBuf {
        fn tap_mkdir(self) -> Self {
            if let Some(p) = self.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            self
        }
    }
}
