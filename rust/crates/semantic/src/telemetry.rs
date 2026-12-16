use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::types::AgentResult;

const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
const SLOW_CALL_THRESHOLD_MS: u64 = 5_000;

/// Resolves the telemetry directory (`SEMANTIC_TELEMETRY_DIR` override for tests,
/// otherwise `%LOCALAPPDATA%/semantic/telemetry` on Windows or `$HOME/.local/share/semantic/telemetry`).
pub fn telemetry_dir() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("SEMANTIC_TELEMETRY_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        if !local.trim().is_empty() {
            return Some(PathBuf::from(local).join("semantic").join("telemetry"));
        }
    }
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|h| {
            PathBuf::from(h)
                .join(".local")
                .join("share")
                .join("semantic")
                .join("telemetry")
        })
}

fn telemetry_enabled() -> bool {
    !std::env::var("SEMANTIC_TELEMETRY")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
        .unwrap_or(false)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn clip(s: &str, max: usize) -> String {
    let one_line = s.replace(['\r', '\n'], " ");
    let trimmed = one_line.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn workspace_label(root: &Path) -> String {
    root.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| root.display().to_string())
}

fn append_jsonl(path: &Path, entry: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_path = path.with_extension("lock");
    let _lock = acquire_telemetry_lock(&lock_path);
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let rotated = path.with_extension("1.jsonl");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(path, &rotated);
        }
    }
    let mut line = serde_json::to_string(entry).unwrap_or_else(|_| "{}".to_string());
    line.push('\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(line.as_bytes())?;
    file.flush()
}

struct TelemetryLockGuard {
    path: PathBuf,
}

impl Drop for TelemetryLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_telemetry_lock(lock_path: &Path) -> Option<TelemetryLockGuard> {
    for _ in 0..15 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock_path)
        {
            Ok(_) => {
                return Some(TelemetryLockGuard {
                    path: lock_path.to_path_buf(),
                });
            }
            Err(_) => {
                if let Ok(meta) = fs::metadata(lock_path) {
                    if let Ok(modified) = meta.modified() {
                        if modified.elapsed().map(|d| d.as_secs() >= 10).unwrap_or(false) {
                            let _ = fs::remove_file(lock_path);
                            continue;
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    None
}

fn is_result_truncated(res: &AgentResult) -> bool {
    let Some(data) = res.data.as_ref() else {
        return false;
    };
    data.get("truncated").and_then(Value::as_bool) == Some(true)
        || data.get("bodyTruncated").and_then(Value::as_bool) == Some(true)
        || data
            .get("diagnostics")
            .and_then(|d| d.get("truncated"))
            .and_then(Value::as_bool)
            == Some(true)
}

fn extract_op_or_view(tool: &str, params: &Value) -> String {
    let key = match tool {
        "workspace" | "build" => "action",
        "search" => "kind",
        "read" => "view",
        "refactor" => "operation",
        "cleanup" => "profile",
        "verify" => "scope",
        _ => "action",
    };
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default()
}

fn extract_target_hint(params: &Value) -> Option<String> {
    if let Some(t) = params
        .get("target")
        .or_else(|| params.get("query"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(clip(t, 120));
    }
    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
        let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).take(3).collect();
        if !joined.is_empty() {
            return Some(clip(&format!("batch[{}]: {}", arr.len(), joined.join(", ")), 120));
        }
    }
    if let Some(arr) = params
        .get("edits")
        .or_else(|| params.get("arguments").and_then(|a| a.get("edits")))
        .and_then(Value::as_array)
    {
        return Some(format!("edits[{}]", arr.len()));
    }
    None
}

fn collect_anomaly_reasons(
    res: &AgentResult,
    is_error: bool,
    output_chars: usize,
    duration_ms: u64,
) -> Vec<&'static str> {
    let mut reasons: Vec<&'static str> = Vec::new();
    if is_error {
        reasons.push("error");
    }
    if res
        .data
        .as_ref()
        .and_then(|d| d.get("clientPayloadDropped"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        reasons.push("client_payload_dropped");
    }
    if res.degraded {
        reasons.push("degraded");
    }
    if duration_ms >= SLOW_CALL_THRESHOLD_MS {
        reasons.push("slow");
    }
    if output_chars >= crate::client_budget::current_budget().near_spill {
        reasons.push("near_spill");
    }
    if is_result_truncated(res) {
        reasons.push("truncated");
    }
    reasons
}

/// Zero-I/O-on-happy-path passive anomaly logger called once per MCP `tools/call`.
/// Records ONLY errors, dropped payloads, degraded fallbacks, slow calls (>=5s), near-spills (>=9.5 KB), or truncations.
/// Never stores raw source code blobs or secret payloads.
pub fn record_call_anomaly(
    tool: &str,
    params: &Value,
    workspace_root: &Path,
    res: &AgentResult,
    is_error: bool,
    output_chars: usize,
    duration_ms: u64,
) {
    if !telemetry_enabled() {
        return;
    }
    let tool_lower = tool.to_ascii_lowercase();
    let op = extract_op_or_view(&tool_lower, params);
    if tool_lower == "workspace" && matches!(op.as_str(), "feedback" | "telemetry") {
        return;
    }

    let reasons = collect_anomaly_reasons(res, is_error, output_chars, duration_ms);
    if reasons.is_empty() {
        return;
    }

    let Some(dir) = telemetry_dir() else {
        return;
    };
    write_call_anomaly_in_dir(
        &dir,
        &tool_lower,
        &op,
        params,
        workspace_root,
        res,
        reasons,
        output_chars,
        duration_ms,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_call_anomaly_in_dir(
    dir: &Path,
    tool_lower: &str,
    op: &str,
    params: &Value,
    workspace_root: &Path,
    res: &AgentResult,
    reasons: Vec<&'static str>,
    output_chars: usize,
    duration_ms: u64,
) {
    let mut entry = json!({
        "ts": now_unix_secs(),
        "tool": tool_lower,
        "op": op,
        "workspace": workspace_label(workspace_root),
        "durationMs": duration_ms,
        "status": res.status,
        "outputChars": output_chars,
        "reasons": reasons,
        "summary": clip(&res.summary, 240),
    });
    if let Some(t) = extract_target_hint(params) {
        entry["target"] = json!(t);
    }
    let _ = append_jsonl(&dir.join("friction.jsonl"), &entry);
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn record_call_anomaly_in_dir(
    dir: &Path,
    tool: &str,
    params: &Value,
    workspace_root: &Path,
    res: &AgentResult,
    is_error: bool,
    output_chars: usize,
    duration_ms: u64,
) {
    let tool_lower = tool.to_ascii_lowercase();
    let op = extract_op_or_view(&tool_lower, params);
    if tool_lower == "workspace" && matches!(op.as_str(), "feedback" | "telemetry") {
        return;
    }
    let reasons = collect_anomaly_reasons(res, is_error, output_chars, duration_ms);
    if reasons.is_empty() {
        return;
    }
    write_call_anomaly_in_dir(
        dir,
        &tool_lower,
        &op,
        params,
        workspace_root,
        res,
        reasons,
        output_chars,
        duration_ms,
    );
}

/// Records an explicit qualitative feedback / friction note submitted by an agent via `workspace(action="feedback")`.
pub fn record_agent_feedback(params: &Value, workspace_root: &Path) -> AgentResult {
    let Some(dir) = telemetry_dir() else {
        return AgentResult::error("Could not resolve local telemetry directory.");
    };
    record_agent_feedback_in_dir(&dir, params, workspace_root)
}

fn record_agent_feedback_in_dir(dir: &Path, params: &Value, workspace_root: &Path) -> AgentResult {
    let args = params.get("arguments").filter(|v| v.is_object());
    let get_field = |keys: &[&str]| -> Option<String> {
        for &k in keys {
            if let Some(s) = params
                .get(k)
                .or_else(|| args.and_then(|a| a.get(k)))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_string());
            }
        }
        None
    };

    let Some(message) = get_field(&["message", "description", "note", "issue", "problem"]) else {
        return AgentResult::error(
            "workspace(action=\"feedback\") requires arguments.message describing what failed or felt awkward (plus optional category, tool, suggestion).",
        );
    };

    let raw_cat = get_field(&["category", "target", "kind"])
        .unwrap_or_else(|| "ergonomics".to_string())
        .to_ascii_lowercase();
    let category = match raw_cat.as_str() {
        "bug" | "error" | "crash" => "bug",
        "missing_feature" | "feature" | "missing" => "missing_feature",
        "fallback" | "read_file" | "edit_file" => "fallback",
        "slow" | "perf" | "performance" => "slow",
        "ergonomics" | "ux" | "dx" => "ergonomics",
        _ => "other",
    };

    let tool = get_field(&["tool", "failedTool", "operation"]);
    let suggestion = get_field(&["suggestion", "fix", "proposal"]);
    let ts = now_unix_secs();
    let id = format!("fb:{ts:x}");

    let mut entry = json!({
        "id": id,
        "ts": ts,
        "category": category,
        "workspace": workspace_label(workspace_root),
        "message": clip(&message, 400),
    });
    if let Some(ref t) = tool {
        entry["tool"] = json!(clip(t, 80));
    }
    if let Some(ref s) = suggestion {
        entry["suggestion"] = json!(clip(s, 400));
    }

    if let Err(e) = append_jsonl(&dir.join("feedback.jsonl"), &entry) {
        return AgentResult::error(format!("Failed to record feedback: {e}"));
    }

    AgentResult::ok(
        format!("Feedback recorded ({id}, category={category})."),
        json!({
            "recorded": true,
            "id": id,
            "category": category,
            "path": dir.join("feedback.jsonl").display().to_string(),
        }),
    )
}

/// Reads and aggregates `friction.jsonl` and `feedback.jsonl` into a compact triage report.
pub fn handle_telemetry_report(params: &Value) -> AgentResult {
    let Some(dir) = telemetry_dir() else {
        return AgentResult::error("Could not resolve local telemetry directory.");
    };
    handle_telemetry_report_in_dir(&dir, params)
}

fn handle_telemetry_report_in_dir(dir: &Path, params: &Value) -> AgentResult {
    let args = params.get("arguments").filter(|v| v.is_object());
    let clear = params
        .get("clear")
        .or_else(|| args.and_then(|a| a.get("clear")))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let friction_path = dir.join("friction.jsonl");
    let feedback_path = dir.join("feedback.jsonl");
    let audit_path = dir.join("transcript_audit.jsonl");

    if clear {
        let _ = fs::remove_file(&friction_path);
        let _ = fs::remove_file(&feedback_path);
        let _ = fs::remove_file(&audit_path);
        return AgentResult::ok(
            "Cleared semantic telemetry and feedback logs.",
            json!({ "cleared": true, "dir": dir.display().to_string() }),
        );
    }

    let limit = params
        .get("limit")
        .or_else(|| args.and_then(|a| a.get("limit")))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 50))
        .unwrap_or(15);

    let friction_rows = read_recent_jsonl(&friction_path, 2_000);
    let feedback_rows = read_recent_jsonl(&feedback_path, 2_000);

    let mut reason_counts: HashMap<String, usize> = HashMap::new();
    let mut error_groups: HashMap<(String, String), (usize, String)> = HashMap::new();
    let mut slow_calls: Vec<(u64, String, String, String)> = Vec::new();

    for row in &friction_rows {
        let tool = row.get("tool").and_then(Value::as_str).unwrap_or("?");
        let op = row.get("op").and_then(Value::as_str).unwrap_or("");
        let call_key = if op.is_empty() {
            tool.to_string()
        } else {
            format!("{tool}({op})")
        };
        let ws = row
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let summary = row.get("summary").and_then(Value::as_str).unwrap_or("");
        let dur = row.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
        let target = row
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if let Some(reasons) = row.get("reasons").and_then(Value::as_array) {
            for r in reasons.iter().filter_map(Value::as_str) {
                *reason_counts.entry(r.to_string()).or_insert(0) += 1;
                if r == "error" {
                    let norm_sum = clip(summary, 110);
                    let entry = error_groups
                        .entry((call_key.clone(), norm_sum))
                        .or_insert_with(|| (0, ws.clone()));
                    entry.0 += 1;
                    entry.1 = ws.clone();
                } else if r == "slow" {
                    slow_calls.push((dur, call_key.clone(), ws.clone(), target.clone()));
                }
            }
        }
    }

    let mut top_errors: Vec<((String, String), (usize, String))> = error_groups.into_iter().collect();
    top_errors.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| a.0 .0.cmp(&b.0 .0)));
    let top_errors_json: Vec<Value> = top_errors
        .into_iter()
        .take(limit)
        .map(|((call, summary), (count, ws))| {
            json!({ "call": call, "count": count, "workspace": ws, "summary": summary })
        })
        .collect();

    slow_calls.sort_by_key(|b| std::cmp::Reverse(b.0));
    let slowest_json: Vec<Value> = slow_calls
        .into_iter()
        .take(8)
        .map(|(ms, call, ws, target)| {
            json!({ "call": call, "durationMs": ms, "workspace": ws, "target": target })
        })
        .collect();

    let recent_feedback: Vec<Value> = feedback_rows
        .iter()
        .rev()
        .take(limit)
        .cloned()
        .collect();
    let recent_audits: Vec<Value> = read_recent_jsonl(&audit_path, 200)
        .into_iter()
        .rev()
        .take(5)
        .collect();

    let mut payload = json!({
        "telemetry": true,
        "dir": dir.display().to_string(),
        "totalAnomalies": friction_rows.len(),
        "totalFeedback": feedback_rows.len(),
        "byReason": reason_counts,
        "topErrors": top_errors_json,
        "slowestCalls": slowest_json,
        "recentFeedback": recent_feedback,
    });
    if !recent_audits.is_empty() {
        payload["transcriptAudit"] = json!(recent_audits);
    }

    AgentResult::ok(
        format!(
            "Telemetry summary: {} anomaly event(s), {} agent feedback note(s).",
            friction_rows.len(),
            feedback_rows.len()
        ),
        payload,
    )
}

fn read_recent_jsonl(path: &Path, max_lines: usize) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = all.len().saturating_sub(max_lines);
    all[start..]
        .iter()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::render_compact;
    use tempfile::tempdir;

    #[test]
    fn happy_fast_call_writes_zero_files_while_anomalies_log_sanitized_entries() {
        let dir = tempdir().unwrap();
        let ws = PathBuf::from(r"C:\repo\demo-app");

        // 1. Fast clean call -> zero I/O, no friction.jsonl created.
        let clean = AgentResult::ok("OK: read App.cs", json!({ "content": "ok" }));
        record_call_anomaly_in_dir(
            dir.path(),
            "read",
            &json!({ "view": "outline", "target": "App.cs" }),
            &ws,
            &clean,
            false,
            420,
            35,
        );
        assert!(
            !dir.path().join("friction.jsonl").exists(),
            "Clean fast call must not write friction.jsonl"
        );

        // 2. Error + slow call with code/oldText payload -> logged WITHOUT leaking code blobs.
        let err_res = AgentResult::error("Safe delete rejected: 2 live reference(s).");
        record_call_anomaly_in_dir(
            dir.path(),
            "refactor",
            &json!({
                "operation": "edit",
                "target": "src/lib.rs",
                "arguments": {
                    "oldText": "SECRET_RAW_SOURCE_BLOB_DO_NOT_LOG",
                    "code": "ANOTHER_SECRET_CODE_PAYLOAD"
                }
            }),
            &ws,
            &err_res,
            true,
            180,
            6_200,
        );

        // 3. Degraded + near_spill + truncated call.
        let mut deg = AgentResult::ok("Fallback read", json!({ "truncated": true }));
        deg.degraded = true;
        record_call_anomaly_in_dir(
            dir.path(),
            "search",
            &json!({ "kind": "symbol", "query": "Formatter" }),
            &ws,
            &deg,
            false,
            9_800,
            120,
        );

        let raw = fs::read_to_string(dir.path().join("friction.jsonl")).unwrap();
        assert!(!raw.contains("SECRET_RAW_SOURCE_BLOB_DO_NOT_LOG"));
        assert!(!raw.contains("ANOTHER_SECRET_CODE_PAYLOAD"));
        assert_eq!(raw.lines().count(), 2);

        // 4. Explicit agent feedback validation + persistence.
        let bad_fb = record_agent_feedback_in_dir(dir.path(), &json!({ "action": "feedback" }), &ws);
        assert_eq!(bad_fb.status, "error");

        let ok_fb = record_agent_feedback_in_dir(
            dir.path(),
            &json!({
                "action": "feedback",
                "target": "fallback",
                "arguments": {
                    "tool": "read",
                    "message": "outline missed macro-generated struct",
                    "suggestion": "expand derive macros in outline"
                }
            }),
            &ws,
        );
        assert_eq!(ok_fb.status, "ok");

        // 5. Telemetry triage report + compact rendering + clear.
        let report = handle_telemetry_report_in_dir(dir.path(), &json!({ "action": "telemetry" }));
        assert_eq!(report.status, "ok");
        let data = report.data.as_ref().unwrap();
        assert_eq!(data["totalAnomalies"], 2);
        assert_eq!(data["totalFeedback"], 1);
        assert_eq!(data["byReason"]["error"], 1);
        assert_eq!(data["byReason"]["slow"], 1);
        assert_eq!(data["byReason"]["degraded"], 1);
        assert_eq!(data["byReason"]["near_spill"], 1);
        assert_eq!(data["byReason"]["truncated"], 1);

        let compact = render_compact("workspace", &report);
        assert!(compact.contains("topErrors:"), "{compact}");
        assert!(compact.contains("refactor(edit) (demo-app)"), "{compact}");
        assert!(compact.contains("slowestCalls:"), "{compact}");
        assert!(compact.contains("6200ms refactor(edit)"), "{compact}");
        assert!(compact.contains("recentFeedback:"), "{compact}");
        assert!(
            compact.contains("[fallback] read (demo-app): outline missed macro-generated struct -> expand derive macros in outline"),
            "{compact}"
        );

        let cleared = handle_telemetry_report_in_dir(
            dir.path(),
            &json!({ "action": "telemetry", "arguments": { "clear": true } }),
        );
        assert_eq!(cleared.status, "ok");
        assert!(!dir.path().join("friction.jsonl").exists());
        assert!(!dir.path().join("feedback.jsonl").exists());
    }

    #[test]
    fn append_jsonl_lockfile_prevents_line_corruption_under_parallel_writers() {
        let dir = tempdir().unwrap();
        let log_path = dir.path().join("concurrent.jsonl");

        let mut handles = Vec::new();
        for tid in 0..8usize {
            let p = log_path.clone();
            handles.push(std::thread::spawn(move || {
                for seq in 0..25usize {
                    let row = json!({
                        "thread": tid,
                        "seq": seq,
                        "msg": "concurrent-append-payload-integrity-check"
                    });
                    append_jsonl(&p, &row).unwrap();
                }
            }));
        }
        for h in handles {
            h.join().expect("writer thread panicked");
        }

        let raw = fs::read_to_string(&log_path).expect("log file must exist");
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        // DERIVATION: 8 writer threads * 25 rows each = 200 intact JSON lines.
        assert_eq!(lines.len(), 200, "expected 200 lines without dropped/interleaved writes");
        for (idx, line) in lines.iter().enumerate() {
            let parsed: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("corrupted JSONL at line {}: {e} -> {line}", idx + 1));
            assert_eq!(parsed["msg"], "concurrent-append-payload-integrity-check");
        }
    }

    #[test]
    fn telemetry_report_surfaces_transcript_audit_entries() {
        let dir = tempdir().unwrap();
        let audit_path = dir.path().join("transcript_audit.jsonl");
        append_jsonl(
            &audit_path,
            &json!({
                "ts": "2026-12-15T10:00:00Z",
                "sessions": 12,
                "mcpCalls": 420,
                "mcpErrors": 5,
                "mcpTruncated": 44,
                "spills": 7,
                "pagingChains": 9,
                "codeReadFile": 18,
                "codeWriteFile": 4,
                "codeEditFile": 2,
                "shellBuildBypasses": 6
            }),
        )
        .unwrap();
        let report = handle_telemetry_report_in_dir(dir.path(), &json!({ "action": "telemetry" }));
        assert_eq!(report.status, "ok");
        let compact = render_compact("workspace", &report);
        assert!(
            compact.contains("transcriptAudit:") && compact.contains("sessions=12") && compact.contains("shellBypass=6"),
            "expected transcriptAudit block in compact telemetry:\n{compact}"
        );
    }

    #[test]
    fn dropped_client_payload_records_client_payload_dropped_reason() {
        let dir = tempdir().unwrap();
        let ws = PathBuf::from(r"C:\repo\demo-app");
        let mut err = AgentResult::error("The call reached the server with empty arguments (arguments=[null], target=null).");
        err.data = Some(json!({ "clientPayloadDropped": true }));
        record_call_anomaly_in_dir(
            dir.path(),
            "refactor",
            &json!({ "operation": "edit", "arguments": [null], "target": null }),
            &ws,
            &err,
            true,
            180,
            12,
        );

        let report = handle_telemetry_report_in_dir(dir.path(), &json!({ "action": "telemetry" }));
        let data = report.data.as_ref().unwrap();
        assert_eq!(data["byReason"]["client_payload_dropped"], 1);
        assert_eq!(data["byReason"]["error"], 1);
    }
}
