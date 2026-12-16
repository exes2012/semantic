use serde_json::{json, Value};

use crate::backend::{get_arg_str, get_str, get_usize, RustWorkspaceBackend};
use crate::cargo::{run_cargo, CargoRunOptions};
use crate::AgentResult;

use super::{DEFAULT_VERIFY_LIMIT, MAX_VERIFY_LIMIT};

impl RustWorkspaceBackend {
    // -------------------------------------------------------------------------
    // Tool: build
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_build(&self, params: &Value) -> AgentResult {
        let action = get_str(params, "action")
            .unwrap_or("check")
            .trim()
            .to_ascii_lowercase();
        let is_combo = matches!(
            action.as_str(),
            "clippy_test" | "clippy+test" | "check_test" | "build_test" | "build+test" | "verify"
        );
        if !is_combo
            && !matches!(
                action.as_str(),
                "check" | "build" | "test" | "clippy" | "fmt" | "fmt_check"
            )
        {
            return AgentResult::error(format!(
                "Unsupported Rust build action '{action}'. Supported: check, build, test, clippy, build_test, clippy_test, check_test, fmt, fmt_check."
            ));
        }

        let target = get_str(params, "target").map(str::trim).filter(|s| !s.is_empty());
        let owning_crate = match target {
            Some(t) => self.find_owning_crate(t).await,
            None => None,
        };
        let packages = parse_build_str_list(params, &["packages", "crates"]);
        let features = parse_build_str_list(params, &["features"]);
        let all_features = parse_build_bool(params, "allFeatures", false);
        let no_default_features = parse_build_bool(params, "noDefaultFeatures", false);
        let target_dir = get_arg_str(params, "targetDir")
            .or_else(|| get_arg_str(params, "target_dir"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let no_run = parse_build_bool(params, "noRun", false);
        let test_target = get_arg_str(params, "testTarget")
            .or_else(|| get_arg_str(params, "integrationTest"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bin_target = get_arg_str(params, "bin")
            .or_else(|| get_arg_str(params, "binTarget"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let doc_tests = parse_build_bool(params, "doc", false);
        let extra_filters = parse_build_str_list(params, &["filters"]);
        let test_args = parse_build_str_list(params, &["testArgs", "extraArgs"]);
        let target_triple = get_arg_str(params, "targetTriple")
            .or_else(|| get_arg_str(params, "triple"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let exclude = parse_build_str_list(params, &["exclude", "excludes"]);
        let no_fail_fast = parse_build_bool(params, "noFailFast", false);
        let env_vars = parse_build_env_map(params);
        let explicit_filter = get_arg_str(params, "filter")
            .or_else(|| get_arg_str(params, "testName"))
            .or_else(|| get_arg_str(params, "test"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let test_filter = if action == "test" || is_combo {
            explicit_filter.or_else(|| if owning_crate.is_none() { target } else { None })
        } else {
            None
        };
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_VERIFY_LIMIT)
            .clamp(1, MAX_VERIFY_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);
        let severity_filter = get_arg_str(params, "severity");
        let code_filter = get_arg_str(params, "code");
        let strict_lints = parse_build_bool(params, "strict", false)
            || get_arg_str(params, "lintProfile")
                .or_else(|| get_str(params, "lintProfile"))
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("strict"));
        let explicit_all_targets = params
            .get("arguments")
            .and_then(|a| a.get("allTargets"))
            .or_else(|| params.get("allTargets"))
            .and_then(Value::as_bool);
        // Strict clippy profile targets production crates (lib/bins) by default so `unwrap_used`
        // catches production footguns without breaking unit/integration tests.
        let all_targets = explicit_all_targets.unwrap_or(is_combo && !strict_lints);
        let is_check_combo = matches!(action.as_str(), "check_test" | "build_test" | "build+test");
        let deny_warnings = parse_build_bool(
            params,
            "denyWarnings",
            strict_lints || (is_combo && !is_check_combo),
        );
        let lib_only = parse_build_bool(params, "lib", false);
        let configuration = get_str(params, "configuration")
            .or_else(|| get_arg_str(params, "configuration"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let release = parse_build_bool(params, "release", false)
            || configuration.is_some_and(|c| c.eq_ignore_ascii_case("release"));
        let tests_only = parse_build_bool(params, "tests", false);
        let workspace_all = parse_build_bool(params, "workspaceMembers", false)
            || parse_build_bool(params, "allMembers", false);
        let jobs = parse_build_u64(params, "jobs")
            .and_then(|j| u32::try_from(j).ok())
            .filter(|&j| j >= 1);
        let timeout_secs = parse_build_u64(params, "timeoutSec");
        let soft_timeout_param = parse_build_u64(params, "softTimeoutSec")
            .map(|s| std::time::Duration::from_secs(s.clamp(1, 600)));

        if is_combo {
            let combo_started = std::time::Instant::now();
            let soft_total =
                soft_timeout_param.unwrap_or_else(crate::bg_build::resolve_soft_build_timeout);
            let lint_action = if is_check_combo { "check" } else { "clippy" };
            let lint_res = run_cargo(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: lint_action,
                    crate_info: owning_crate.as_ref(),
                    packages: &packages,
                    features: &features,
                    all_features,
                    no_default_features,
                    target_dir,
                    no_run: false,
                    test_filter: None,
                    test_target: None,
                    bin_target: None,
                    doc_tests: false,
                    extra_filters: &[],
                    test_args: &[],
                    target_triple,
                    exclude: &exclude,
                    no_fail_fast: false,
                    env_vars: &env_vars,
                    offset,
                    limit,
                    severity_filter,
                    code_filter,
                    is_verify: false,
                    all_targets,
                    deny_warnings,
                    strict_lints,
                    lib_only: false,
                    release,
                    tests_only,
                    workspace_all,
                    jobs,
                    timeout_secs,
                    soft_timeout_override: Some(soft_total),
                },
            )
            .await;
            let lint_still_running = lint_res
                .data
                .as_ref()
                .and_then(|d| d.get("stillRunning"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if lint_still_running {
                return lint_res;
            }
            let lint_exit = lint_res
                .data
                .as_ref()
                .and_then(|d| d.get("exitCode"))
                .and_then(Value::as_i64)
                .unwrap_or(if lint_res.status == "ok" { 0 } else { 1 });
            if lint_exit != 0 || lint_res.status != "ok" {
                return lint_res;
            }

            let remaining_soft = soft_total
                .saturating_sub(combo_started.elapsed())
                .max(std::time::Duration::from_millis(500));
            let test_res = run_cargo(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: "test",
                    crate_info: owning_crate.as_ref(),
                    packages: &packages,
                    features: &features,
                    all_features,
                    no_default_features,
                    target_dir,
                    no_run,
                    test_filter,
                    test_target,
                    bin_target,
                    doc_tests,
                    extra_filters: &extra_filters,
                    test_args: &test_args,
                    target_triple,
                    exclude: &exclude,
                    no_fail_fast,
                    env_vars: &env_vars,
                    offset,
                    limit,
                    severity_filter: None,
                    code_filter: None,
                    is_verify: false,
                    all_targets: false,
                    deny_warnings: false,
                    strict_lints: false,
                    lib_only,
                    release,
                    tests_only,
                    workspace_all,
                    jobs,
                    timeout_secs,
                    soft_timeout_override: Some(remaining_soft),
                },
            )
            .await;
            let mut merged_data = test_res.data.unwrap_or_else(|| json!({}));
            if let Value::Object(ref mut map) = merged_data {
                map.insert("lintSummary".to_string(), json!(lint_res.summary));
                map.insert("lintExitCode".to_string(), json!(lint_exit));
                if strict_lints && lint_action == "clippy" {
                    map.insert("lintProfile".to_string(), json!("strict"));
                }
            }
            return AgentResult {
                status: test_res.status,
                summary: format!("{} | {}", lint_res.summary, test_res.summary),
                data: Some(merged_data),
                version: test_res.version,
                artifact: test_res.artifact.or(lint_res.artifact),
                next: test_res.next,
                degraded: lint_res.degraded || test_res.degraded,
            };
        }

        run_cargo(
            &self.inner.workspace_root,
            CargoRunOptions {
                action: &action,
                crate_info: owning_crate.as_ref(),
                packages: &packages,
                features: &features,
                all_features,
                no_default_features,
                target_dir,
                no_run,
                test_filter,
                test_target,
                bin_target,
                doc_tests,
                extra_filters: &extra_filters,
                test_args: &test_args,
                target_triple,
                exclude: &exclude,
                no_fail_fast,
                env_vars: &env_vars,
                offset,
                limit,
                severity_filter,
                code_filter,
                is_verify: false,
                all_targets,
                deny_warnings,
                strict_lints,
                lib_only,
                release,
                tests_only,
                workspace_all,
                jobs,
                timeout_secs,
                soft_timeout_override: soft_timeout_param,
            },
        )
        .await
    }
}

pub(super) fn parse_build_bool(params: &Value, key: &str, default: bool) -> bool {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        _ => default,
    }
}

pub(super) fn parse_build_u64(params: &Value, key: &str) -> Option<u64> {
    let raw = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

pub(super) fn parse_build_str_list(params: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for &key in keys {
        let raw = params
            .get(key)
            .or_else(|| params.get("arguments").and_then(|a| a.get(key)));
        match raw {
            Some(Value::Array(arr)) => {
                for v in arr {
                    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        out.push(s.to_string());
                    }
                }
            }
            Some(Value::String(s)) => {
                for part in s.split_whitespace() {
                    if !part.is_empty() {
                        out.push(part.to_string());
                    }
                }
            }
            _ => {}
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

pub(super) fn parse_build_env_map(params: &Value) -> Vec<(String, String)> {
    let raw = params
        .get("env")
        .or_else(|| params.get("arguments").and_then(|a| a.get("env")));
    let Some(Value::Object(map)) = raw else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(map.len());
    for (k, v) in map {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let val = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        out.push((key.to_string(), val));
    }
    out
}
