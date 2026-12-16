//! Hub-side glue for background Rust `cargo check -p <pkg>` verification.
//!
//! Keeps `hub/mod.rs`, `format.rs`, and `mcp.rs` tiny by centralizing:
//! - deciding when a tool call cancels an in-flight background check,
//! - scheduling background checks after applied Rust `refactor` operations,
//! - attaching finished reports to the next tool response (JSON + compact text).

use std::path::PathBuf;

use rust_backend::bg_build::BgBuildReport;
use rust_backend::bg_verify::{BgVerifyManager, BgVerifyReport, DEFAULT_BG_VERIFY_DEBOUNCE_MS};
use serde_json::{json, Value};

use crate::types::{AgentResult, AgentResultExt, WorkspaceUnit};

/// Returns `true` when this incoming tool call should cancel any running or pending
/// background `cargo check` before running (prevents `.cargo-lock` contention and stale reports).
pub fn should_cancel_before_dispatch(tool_lower: &str, params: &Value) -> bool {
    match tool_lower {
        "build" => true,
        "verify" => {
            let level = params
                .get("level")
                .or_else(|| params.get("view"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            level == "cargo"
        }
        "refactor" | "cleanup" => is_mutating_refactor_call(params),
        _ => false,
    }
}

fn is_mutating_refactor_call(params: &Value) -> bool {
    let op = params
        .get("operation")
        .or_else(|| params.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(op.as_str(), "commit" | "undo") {
        return true;
    }
    let mode = params
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("preview")
        .trim()
        .to_ascii_lowercase();
    matches!(mode.as_str(), "apply" | "commit")
}

/// Inspects an applied `refactor` result and, when it mutated Rust code without synchronous
/// cargo verification (`verifyMode == "lsp-only"` or structural Rust refactor like `extract_module`/`move_items`/`rename`),
/// schedules a debounced background `cargo check -p <touched_packages>`.
///
/// Returns `true` if a background check was scheduled for this call (so we don't also try to
/// attach a report to the same call).
pub fn maybe_schedule_after_refactor(
    bg_verify: &BgVerifyManager,
    units: &[WorkspaceUnit],
    params: &Value,
    res: &mut AgentResult,
) -> bool {
    if res.is_error() {
        return false;
    }
    let Some(data) = res.data.as_ref() else {
        return false;
    };
    let applied = res.status.eq_ignore_ascii_case("applied")
        || data
            .get("mode")
            .and_then(Value::as_str)
            .is_some_and(|m| m.eq_ignore_ascii_case("applied"));
    if !applied {
        return false;
    }

    let verify_mode = data
        .get("verifyMode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cargo_timed_out = data
        .get("cargoTimedOut")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let op = params
        .get("operation")
        .or_else(|| params.get("action"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    // Respect explicit verify=false ("none") and completed synchronous verify="cargo".
    // When synchronous cargo verification timed out (`cargoTimedOut: true`), schedule
    // background `cargo check` so its result attaches to the next call.
    if verify_mode == "none" || (verify_mode == "cargo" && !cargo_timed_out) {
        return false;
    }

    // Collect touched `.rs` files from the result payload.
    let touched_rs: Vec<String> = data
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|p| p.to_ascii_lowercase().ends_with(".rs"))
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let is_rust_edit = verify_mode == "lsp-only"
        || !touched_rs.is_empty()
        || data
            .get("undoId")
            .and_then(Value::as_str)
            .is_some_and(|id| id.contains("rust::"));
    if !is_rust_edit {
        return false;
    }

    // Pick the Rust unit root owning the edited files (or sole Rust unit in workspace).
    let rust_root: Option<PathBuf> = units
        .iter()
        .filter(|u| u.kind.is_rust())
        .find(|u| {
            touched_rs.iter().any(|f| {
                let norm = f.replace('\\', "/");
                u.root_dir.join(&norm).exists()
            })
        })
        .or_else(|| units.iter().find(|u| u.kind.is_rust()))
        .map(|u| u.root_dir.clone());
    let Some(rust_root) = rust_root else {
        return false;
    };

    let packages: Vec<String> = data
        .get("touchedPackages")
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

    let label = if !touched_rs.is_empty() {
        if touched_rs.len() == 1 {
            format!("{} '{}'", if op.is_empty() { "edit" } else { &op }, touched_rs[0])
        } else {
            format!("{} {} file(s)", if op.is_empty() { "edit" } else { &op }, touched_rs.len())
        }
    } else {
        if op.is_empty() { "edit".to_string() } else { op }
    };

    let debounce_ms = if cargo_timed_out {
        0
    } else {
        std::env::var("SEMANTIC_BG_VERIFY_DEBOUNCE_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|ms| ms.min(2_000))
            .unwrap_or(DEFAULT_BG_VERIFY_DEBOUNCE_MS)
    };

    let Some(gen_id) = bg_verify.schedule(rust_root, packages.clone(), label, debounce_ms) else {
        return false;
    };

    let pkg_note = if packages.is_empty() {
        "workspace".to_string()
    } else {
        packages
            .iter()
            .map(|p| format!("-p {p}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    if let Some(Value::Object(ref mut map)) = res.data {
        map.insert(
            "bgVerifyScheduled".to_string(),
            json!({
                "generation": gen_id,
                "packages": packages,
            }),
        );
    }
    if !cargo_timed_out {
        res.summary.push_str(&format!(
            " [bg cargo check {pkg_note} started; result attaches to next call]"
        ));
    }
    true
}

/// Attaches a completed background verification report onto `res.data["bgVerify"]`.
pub fn attach_report(res: &mut AgentResult, report: BgVerifyReport) {
    let val = report.to_json();
    match res.data {
        Some(Value::Object(ref mut map)) => {
            map.insert("bgVerify".to_string(), val);
        }
        None => {
            res.data = Some(json!({ "bgVerify": val }));
        }
        Some(_) => {}
    }
}

/// Attaches completed soft-timeout background build reports onto `res.data["bgBuilds"]` (merging with any existing entries).
pub fn attach_bg_builds(res: &mut AgentResult, reports: Vec<BgBuildReport>) {
    if reports.is_empty() {
        return;
    }
    let vals: Vec<Value> = reports.into_iter().map(|r| r.to_json()).collect();
    attach_bg_build_values(res, vals);
}

/// Attaches raw JSON background build report objects onto `res.data["bgBuilds"]` (merging with any existing entries).
pub fn attach_bg_build_values(res: &mut AgentResult, mut vals: Vec<Value>) {
    if vals.is_empty() {
        return;
    }
    match res.data {
        Some(Value::Object(ref mut map)) => {
            if let Some(Value::Array(existing)) = map.get_mut("bgBuilds") {
                existing.append(&mut vals);
            } else {
                map.insert("bgBuilds".to_string(), Value::Array(vals));
            }
        }
        None => {
            res.data = Some(json!({ "bgBuilds": vals }));
        }
        Some(_) => {}
    }
}

/// Renders `data["bgVerify"]` and `data["bgBuilds"]` (if present) into compact text output.
pub fn append_bg_verify_notice(data: &Value, out: &mut String) {
    if let Some(bg) = data.get("bgVerify").and_then(Value::as_object) {
        render_bg_verify_object(bg, out);
    }
    if let Some(builds) = data.get("bgBuilds").and_then(Value::as_array) {
        for b in builds {
            let timed_out = b.get("timedOut").and_then(Value::as_bool).unwrap_or(false);
            let exit = b.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
            let summary = b
                .get("summary")
                .and_then(Value::as_str)
                .or_else(|| b.get("label").and_then(Value::as_str))
                .unwrap_or("background build finished");
            let artifact = b.get("artifact").and_then(Value::as_str).unwrap_or("");
            let tag = if timed_out {
                "BG BUILD TIMED OUT"
            } else if exit != 0 {
                "BG BUILD FAILED"
            } else {
                "BG BUILD FINISHED"
            };
            if artifact.is_empty() {
                out.push_str(&format!("\n{tag}: {summary}"));
            } else {
                out.push_str(&format!("\n{tag}: {summary} [LOG: {artifact}]"));
            }
        }
    }
}

fn render_bg_verify_object(bg: &serde_json::Map<String, Value>, out: &mut String) {
    let status = bg.get("status").and_then(Value::as_str).unwrap_or("ok");
    let label = bg.get("editLabel").and_then(Value::as_str).unwrap_or("previous edit");
    let dur = bg
        .get("durationSeconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let errs = bg.get("errorCount").and_then(Value::as_u64).unwrap_or(0);
    let warns = bg.get("warningCount").and_then(Value::as_u64).unwrap_or(0);
    let pkg_scope = bg
        .get("packages")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|p| format!("-p {p}"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "workspace".to_string());

    match status {
        "failed" => {
            out.push_str(&format!(
                "\nBG CARGO CHECK FAILED (after {label}, {pkg_scope}, {dur:.1}s): {errs} error(s), {warns} warning(s)"
            ));
            if let Some(diags) = bg.get("diagnostics").and_then(Value::as_array) {
                for d in diags.iter().take(10) {
                    let sev = d
                        .get("severity")
                        .and_then(Value::as_str)
                        .unwrap_or("Error");
                    let sev_tag = if sev.eq_ignore_ascii_case("error") { "E" } else { "W" };
                    let code = d.get("code").and_then(Value::as_str).unwrap_or("");
                    let file = d.get("file").and_then(Value::as_str).unwrap_or("");
                    let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
                    let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
                    let loc = if file.is_empty() {
                        String::new()
                    } else if line > 0 {
                        format!("{file}:{line}: ")
                    } else {
                        format!("{file}: ")
                    };
                    if code.is_empty() {
                        out.push_str(&format!("\n  {sev_tag} {loc}{msg}"));
                    } else {
                        out.push_str(&format!("\n  {sev_tag} {code} {loc}{msg}"));
                    }
                }
            }
            if let Some(hints) = bg.get("hints").and_then(Value::as_array) {
                if !hints.is_empty() {
                    out.push_str("\n  BG HINTS:");
                    for h in hints.iter().take(4) {
                        if let Some(s) = h.as_str() {
                            out.push_str(&format!("\n    {s}"));
                        }
                    }
                }
            }
        }
        "lock_busy" => {
            let lock_msg = bg
                .get("lockMessage")
                .and_then(Value::as_str)
                .unwrap_or("another cargo process holds the build lock");
            out.push_str(&format!(
                "\nBG CARGO CHECK SKIPPED (lock busy after {label}, {pkg_scope}, {dur:.1}s): {lock_msg}; run build(action=\"check\") when free."
            ));
        }
        "timed_out" => {
            out.push_str(&format!(
                "\nBG CARGO CHECK TIMED OUT (after {label}, {pkg_scope}, >{dur:.1}s): run build(action=\"check\") manually."
            ));
        }
        _ => {
            out.push_str(&format!(
                "\nBG CARGO CHECK OK (after {label}, {pkg_scope}, {dur:.1}s): 0 error(s), {warns} warning(s)."
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::WorkspaceUnitKind;
    use std::time::Duration;

    #[tokio::test]
    async fn maybe_schedule_after_refactor_runs_bg_check_when_cargo_verify_timed_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"hook_timeout_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn broken() -> i32 { \"not_an_int\" }\n",
        )
        .unwrap();

        let units = vec![WorkspaceUnit {
            alias: "rust".to_string(),
            kind: WorkspaceUnitKind::RustWorkspace,
            root_dir: root.to_path_buf(),
            entry_point: root.join("Cargo.toml"),
            referenced_project_dirs: Vec::new(),
            configuration: None,
        }];
        let params = json!({
            "operation": "edit",
            "target": "src/lib.rs",
            "mode": "apply",
            "arguments": { "verify": "cargo" }
        });

        let mgr = BgVerifyManager::new();
        let mut completed_cargo = AgentResult::ok(
            "Applied edit 'src/lib.rs'. Diagnostics: 0 error(s), 0 warning(s).",
            json!({
                "mode": "applied",
                "verifyMode": "cargo",
                "files": ["src/lib.rs"],
                "touchedPackages": ["hook_timeout_fx"],
                "undoId": "rust::1"
            }),
        );
        assert!(
            !maybe_schedule_after_refactor(&mgr, &units, &params, &mut completed_cargo),
            "completed synchronous verify='cargo' must NOT re-schedule bgVerify"
        );

        let mut timed_out_cargo = AgentResult::ok(
            "Applied edit 'src/lib.rs'. VERIFY: cargo check still running after 22s; result will attach to your next call (edit is applied).",
            json!({
                "mode": "applied",
                "verifyMode": "cargo",
                "cargoTimedOut": true,
                "verifyIncomplete": true,
                "files": ["src/lib.rs"],
                "touchedPackages": ["hook_timeout_fx"],
                "undoId": "rust::2"
            }),
        );
        assert!(
            maybe_schedule_after_refactor(&mgr, &units, &params, &mut timed_out_cargo),
            "timed-out verify='cargo' MUST schedule bgVerify"
        );
        assert!(timed_out_cargo.data.as_ref().unwrap().get("bgVerifyScheduled").is_some());
        assert!(
            mgr.wait_until_ready(Duration::from_secs(30)).await,
            "bg cargo check did not finish"
        );
        let report = mgr.take_completed().expect("bgVerify report");
        assert_eq!(report.status, "failed");
        assert!(report.error_count >= 1);
    }

    #[tokio::test]
    async fn hub_edit_verify_timeout_schedules_bg_check_and_attaches_to_next_call() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"hub_edit_timeout_fx\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("build.rs"),
            r#"use std::path::Path;
fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let marker = Path::new(&manifest_dir).join("target").join("slow_once.marker");
    if !marker.exists() {
        let _ = std::fs::create_dir_all(marker.parent().unwrap());
        let _ = std::fs::write(&marker, "1");
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}
"#,
        )
        .unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn ok() -> i32 {\n    1\n}\n").unwrap();

        let hub = crate::hub::Hub::discover(Some(root), None).unwrap();
        let edit_res = rust_backend::scope_test_verify_timeout_ms(
            Some(900),
            hub.dispatch(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/lib.rs",
                    "mode": "apply",
                    "arguments": {
                        "autoImport": false,
                        "verify": "cargo",
                        "verifyTimeoutSec": 5,
                        "oldText": "    1",
                        "newText": "    \"type_mismatch\""
                    }
                }),
            ),
        )
        .await;
        assert_eq!(edit_res.status, "ok", "edit failed: {}", edit_res.summary);
        assert!(
            edit_res.summary.contains(
                "VERIFY: cargo check still running after 5s; result will attach to your next call (edit is applied)"
            ),
            "unexpected summary: {}",
            edit_res.summary
        );
        assert!(
            edit_res
                .data
                .as_ref()
                .and_then(|d| d.get("bgVerifyScheduled"))
                .is_some(),
            "expected bgVerifyScheduled on timed-out verify='cargo': {:?}",
            edit_res.data
        );

        assert!(
            hub.wait_bg_verify_for_root(root, Duration::from_secs(30))
                .await,
            "bg cargo check did not complete"
        );

        let next_res = hub
            .dispatch("workspace", json!({ "action": "status" }))
            .await;
        let bg = next_res
            .data
            .as_ref()
            .and_then(|d| d.get("bgVerify"))
            .expect("bgVerify must attach to next Hub call after verifyTimeoutSec");
        assert_eq!(bg["status"], "failed");
        assert!(bg["errorCount"].as_u64().unwrap_or(0) >= 1);

        hub.shutdown().await;
    }
}
