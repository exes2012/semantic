use serde_json::{json, Value};

use crate::backend::{get_arg_str, get_str, get_usize, RustWorkspaceBackend};
use crate::bg_build::{
    current_scoped_request_started_unix_ms, current_unix_ms, extract_request_started_unix_ms,
    scope_request_started_unix_ms,
};
use crate::cargo::{run_cargo_tracked, CargoRunOptions, RustCrateInfo};
use crate::cargo_fmt_pre::{attach_fmt_note, run_cargo_fmt_pre_step};
use crate::target_dir::{resolve_effective_target_dir, strip_target_dir_tag};
use crate::{parse_str_list, AgentResult};

use super::{DEFAULT_VERIFY_LIMIT, MAX_VERIFY_LIMIT};

struct ParsedBuildParams {
    action: String,
    is_combo: bool,
    is_check_combo: bool,
    target: Option<String>,
    packages: Vec<String>,
    features: Vec<String>,
    all_features: bool,
    no_default_features: bool,
    target_dir: Option<String>,
    no_run: bool,
    test_target: Option<String>,
    bin_target: Option<String>,
    doc_tests: bool,
    extra_filters: Vec<String>,
    test_args: Vec<String>,
    target_triple: Option<String>,
    exclude: Vec<String>,
    no_fail_fast: bool,
    fmt: bool,
    env_vars: Vec<(String, String)>,
    explicit_filter: Option<String>,
    limit: usize,
    offset: usize,
    severity_filter: Option<String>,
    code_filter: Option<String>,
    strict_lints: bool,
    all_targets: bool,
    deny_warnings: bool,
    lib_only: bool,
    release: bool,
    tests_only: bool,
    workspace_all: bool,
    jobs: Option<u32>,
    timeout_secs: Option<u64>,
    soft_timeout_param: Option<std::time::Duration>,
}

impl ParsedBuildParams {
    fn parse(params: &Value) -> Result<Self, String> {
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
            return Err(format!(
                "Unsupported Rust build action '{action}'. Supported: check, build, test, clippy, build_test, clippy_test, check_test, fmt, fmt_check."
            ));
        }

        let target = get_str(params, "target")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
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
        let is_check_combo =
            matches!(action.as_str(), "check_test" | "build_test" | "build+test");
        let deny_warnings = parse_build_bool(
            params,
            "denyWarnings",
            strict_lints || (is_combo && !is_check_combo),
        );
        let configuration = get_str(params, "configuration")
            .or_else(|| get_arg_str(params, "configuration"))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let release = parse_build_bool(params, "release", false)
            || configuration.is_some_and(|c| c.eq_ignore_ascii_case("release"));

        Ok(Self {
            action,
            is_combo,
            is_check_combo,
            target,
            packages: parse_str_list(params, &["packages", "crates"]),
            features: parse_str_list(params, &["features"]),
            all_features: parse_build_bool(params, "allFeatures", false),
            no_default_features: parse_build_bool(params, "noDefaultFeatures", false),
            target_dir: get_arg_str(params, "targetDir")
                .or_else(|| get_arg_str(params, "target_dir"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            no_run: parse_build_bool(params, "noRun", false),
            test_target: get_arg_str(params, "testTarget")
                .or_else(|| get_arg_str(params, "integrationTest"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            bin_target: get_arg_str(params, "bin")
                .or_else(|| get_arg_str(params, "binTarget"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            doc_tests: parse_build_bool(params, "doc", false),
            extra_filters: parse_str_list(params, &["filters"]),
            test_args: parse_test_args(params),
            target_triple: get_arg_str(params, "targetTriple")
                .or_else(|| get_arg_str(params, "triple"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            exclude: parse_str_list(params, &["exclude", "excludes"]),
            no_fail_fast: parse_build_bool(params, "noFailFast", false),
            fmt: parse_build_bool(params, "fmt", false),
            env_vars: parse_build_env_map(params),
            explicit_filter: get_arg_str(params, "filter")
                .or_else(|| get_arg_str(params, "testName"))
                .or_else(|| get_arg_str(params, "test"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            limit: get_usize(params, "limit")
                .unwrap_or(DEFAULT_VERIFY_LIMIT)
                .clamp(1, MAX_VERIFY_LIMIT),
            offset: get_usize(params, "offset").unwrap_or(0),
            severity_filter: get_arg_str(params, "severity").map(ToString::to_string),
            code_filter: get_arg_str(params, "code").map(ToString::to_string),
            strict_lints,
            all_targets,
            deny_warnings,
            lib_only: parse_build_bool(params, "lib", false),
            release,
            tests_only: parse_build_bool(params, "tests", false),
            workspace_all: parse_build_bool(params, "workspaceMembers", false)
                || parse_build_bool(params, "allMembers", false),
            jobs: parse_build_u64(params, "jobs")
                .and_then(|j| u32::try_from(j).ok())
                .filter(|&j| j >= 1),
            timeout_secs: parse_build_u64(params, "timeoutSec"),
            soft_timeout_param: parse_build_u64(params, "softTimeoutSec")
                .map(|s| std::time::Duration::from_secs(s.clamp(1, 600))),
        })
    }

    fn resolved_test_filter(&self) -> Option<&str> {
        if self.action == "test" || self.is_combo {
            self.explicit_filter.as_deref()
        } else {
            None
        }
    }

    fn single_cargo_options<'a>(
        &'a self,
        owning_crate: Option<&'a RustCrateInfo>,
        test_filter: Option<&'a str>,
    ) -> CargoRunOptions<'a> {
        CargoRunOptions {
            action: &self.action,
            crate_info: owning_crate,
            packages: &self.packages,
            features: &self.features,
            all_features: self.all_features,
            no_default_features: self.no_default_features,
            target_dir: self.target_dir.as_deref(),
            no_run: self.no_run,
            test_filter,
            test_target: self.test_target.as_deref(),
            bin_target: self.bin_target.as_deref(),
            doc_tests: self.doc_tests,
            extra_filters: &self.extra_filters,
            test_args: &self.test_args,
            target_triple: self.target_triple.as_deref(),
            exclude: &self.exclude,
            no_fail_fast: self.no_fail_fast,
            env_vars: &self.env_vars,
            offset: self.offset,
            limit: self.limit,
            severity_filter: self.severity_filter.as_deref(),
            code_filter: self.code_filter.as_deref(),
            is_verify: false,
            all_targets: self.all_targets,
            deny_warnings: self.deny_warnings,
            strict_lints: self.strict_lints,
            lib_only: self.lib_only,
            release: self.release,
            tests_only: self.tests_only,
            workspace_all: self.workspace_all,
            jobs: self.jobs,
            timeout_secs: self.timeout_secs,
            soft_timeout_override: self.soft_timeout_param,
        }
    }
}

impl RustWorkspaceBackend {
    // -------------------------------------------------------------------------
    // Tool: build
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_build(&self, params: &Value) -> AgentResult {
        let request_started_unix_ms = extract_request_started_unix_ms(params)
            .or_else(current_scoped_request_started_unix_ms)
            .unwrap_or_else(current_unix_ms);
        scope_request_started_unix_ms(
            Some(request_started_unix_ms),
            self.handle_build_inner(params),
        )
        .await
    }

    async fn handle_build_inner(&self, params: &Value) -> AgentResult {
        let parsed = match ParsedBuildParams::parse(params) {
            Ok(p) => p,
            Err(msg) => return AgentResult::error(msg),
        };
        if parsed
            .target
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("changed"))
            && !matches!(parsed.action.as_str(), "fmt" | "fmt_check")
        {
            let base_opts = parsed.single_cargo_options(None, parsed.resolved_test_filter());
            return crate::affected::handle_rust_build_changed(
                &self.inner.workspace_root,
                &self.inner.bg_builds,
                base_opts,
                parsed.is_combo,
                parsed.is_check_combo,
                parsed.fmt,
            )
            .await;
        }
        let owning_crate = match parsed.target.as_deref() {
            Some(t) => self.find_owning_crate(t).await,
            None => None,
        };
        let test_filter = parsed.resolved_test_filter().or_else(|| {
            if (parsed.action == "test" || parsed.is_combo) && owning_crate.is_none() {
                parsed.target.as_deref()
            } else {
                None
            }
        });

        let fmt_outcome = if parsed.fmt && !matches!(parsed.action.as_str(), "fmt" | "fmt_check") {
            let target_dir_tag = resolve_effective_target_dir(
                &self.inner.workspace_root,
                parsed.target_dir.as_deref(),
                &parsed.env_vars,
            )
            .summary_tag();
            match run_cargo_fmt_pre_step(
                &self.inner.workspace_root,
                owning_crate.as_ref(),
                &parsed.packages,
                &parsed.env_vars,
                parsed.timeout_secs,
                &target_dir_tag,
            )
            .await
            {
                Ok(out) => Some(out),
                Err(err_res) => return err_res,
            }
        } else {
            None
        };

        if parsed.is_combo {
            let lint_action = if parsed.is_check_combo { "check" } else { "clippy" };
            let lint_res = run_cargo_tracked(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: lint_action,
                    crate_info: owning_crate.as_ref(),
                    packages: &parsed.packages,
                    features: &parsed.features,
                    all_features: parsed.all_features,
                    no_default_features: parsed.no_default_features,
                    target_dir: parsed.target_dir.as_deref(),
                    no_run: false,
                    test_filter: None,
                    test_target: None,
                    bin_target: None,
                    doc_tests: false,
                    extra_filters: &[],
                    test_args: &[],
                    target_triple: parsed.target_triple.as_deref(),
                    exclude: &parsed.exclude,
                    no_fail_fast: false,
                    env_vars: &parsed.env_vars,
                    offset: parsed.offset,
                    limit: parsed.limit,
                    severity_filter: parsed.severity_filter.as_deref(),
                    code_filter: parsed.code_filter.as_deref(),
                    is_verify: false,
                    all_targets: parsed.all_targets,
                    deny_warnings: parsed.deny_warnings,
                    strict_lints: parsed.strict_lints,
                    lib_only: false,
                    release: parsed.release,
                    tests_only: parsed.tests_only,
                    workspace_all: parsed.workspace_all,
                    jobs: parsed.jobs,
                    timeout_secs: parsed.timeout_secs,
                    soft_timeout_override: parsed.soft_timeout_param,
                },
                Some(&self.inner.bg_builds),
            )
            .await;
            let lint_still_running = lint_res
                .data
                .as_ref()
                .and_then(|d| d.get("stillRunning"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if lint_still_running {
                let mut res = lint_res;
                if let Some(ref fmt) = fmt_outcome {
                    attach_fmt_note(&mut res, fmt);
                }
                return res;
            }
            let lint_exit = lint_res
                .data
                .as_ref()
                .and_then(|d| d.get("exitCode"))
                .and_then(Value::as_i64)
                .unwrap_or(if lint_res.status == "ok" { 0 } else { 1 });
            if lint_exit != 0 || lint_res.status != "ok" {
                let mut res = lint_res;
                if let Some(ref fmt) = fmt_outcome {
                    attach_fmt_note(&mut res, fmt);
                }
                return res;
            }

            let test_res = run_cargo_tracked(
                &self.inner.workspace_root,
                CargoRunOptions {
                    action: "test",
                    crate_info: owning_crate.as_ref(),
                    packages: &parsed.packages,
                    features: &parsed.features,
                    all_features: parsed.all_features,
                    no_default_features: parsed.no_default_features,
                    target_dir: parsed.target_dir.as_deref(),
                    no_run: parsed.no_run,
                    test_filter,
                    test_target: parsed.test_target.as_deref(),
                    bin_target: parsed.bin_target.as_deref(),
                    doc_tests: parsed.doc_tests,
                    extra_filters: &parsed.extra_filters,
                    test_args: &parsed.test_args,
                    target_triple: parsed.target_triple.as_deref(),
                    exclude: &parsed.exclude,
                    no_fail_fast: parsed.no_fail_fast,
                    env_vars: &parsed.env_vars,
                    offset: parsed.offset,
                    limit: parsed.limit,
                    severity_filter: None,
                    code_filter: None,
                    is_verify: false,
                    all_targets: false,
                    deny_warnings: false,
                    strict_lints: false,
                    lib_only: parsed.lib_only,
                    release: parsed.release,
                    tests_only: parsed.tests_only,
                    workspace_all: parsed.workspace_all,
                    jobs: parsed.jobs,
                    timeout_secs: parsed.timeout_secs,
                    soft_timeout_override: parsed.soft_timeout_param,
                },
                Some(&self.inner.bg_builds),
            )
            .await;
            let mut merged_data = test_res.data.unwrap_or_else(|| json!({}));
            if let Value::Object(ref mut map) = merged_data {
                map.insert("lintSummary".to_string(), json!(lint_res.summary));
                map.insert("lintExitCode".to_string(), json!(lint_exit));
                if parsed.strict_lints && lint_action == "clippy" {
                    map.insert("lintProfile".to_string(), json!("strict"));
                }
            }
            let lint_summary_head = strip_target_dir_tag(&lint_res.summary);
            let mut res = AgentResult {
                status: test_res.status,
                summary: format!("{lint_summary_head} | {}", test_res.summary),
                data: Some(merged_data),
                version: test_res.version,
                artifact: test_res.artifact.or(lint_res.artifact),
                next: test_res.next,
                degraded: lint_res.degraded || test_res.degraded,
            };
            if let Some(ref fmt) = fmt_outcome {
                attach_fmt_note(&mut res, fmt);
            }
            return res;
        }

        let mut res = run_cargo_tracked(
            &self.inner.workspace_root,
            parsed.single_cargo_options(owning_crate.as_ref(), test_filter),
            Some(&self.inner.bg_builds),
        )
        .await;
        if let Some(ref fmt) = fmt_outcome {
            attach_fmt_note(&mut res, fmt);
        }
        res
    }

    #[cfg(test)]
    pub(crate) async fn preview_build_cargo_args(&self, params: &Value) -> Result<Vec<String>, String> {
        let parsed = ParsedBuildParams::parse(params)?;
        let owning_crate = match parsed.target.as_deref() {
            Some(t) => self.find_owning_crate(t).await,
            None => None,
        };
        let test_filter = parsed.resolved_test_filter().or_else(|| {
            if (parsed.action == "test" || parsed.is_combo) && owning_crate.is_none() {
                parsed.target.as_deref()
            } else {
                None
            }
        });
        Ok(crate::cargo::build_cargo_args(
            &parsed.single_cargo_options(owning_crate.as_ref(), test_filter),
        ))
    }
}

fn parse_test_args(params: &Value) -> Vec<String> {
    let raw = parse_str_list(params, &["testArgs", "extraArgs"]);
    let mut expanded = Vec::with_capacity(raw.len());
    for item in raw {
        if item == "--" || item.starts_with("-- ") || item.starts_with("--\t") {
            expanded.extend(item.split_whitespace().map(ToString::to_string));
        } else {
            expanded.push(item);
        }
    }
    expanded.into_iter().skip_while(|t| t == "--").collect()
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

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;
