use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use rust_backend::build_log::{parse_build_log_target, read_build_log};

use crate::file_cache::read_cached_text_file;
use crate::routing::{
    looks_like_file_path, parse_line_range_checked, parse_target_line_spec, resolve_target_path,
    route_unit, split_known_alias, strip_line_spec, LineSpecParse, RouteDecision,
};
use crate::session_cache::SessionWorkingSet;
use crate::syntax::{
    missing_file_error, read_file_content, read_file_range, syntax_outline, syntax_skeleton,
};
use crate::types::{is_path_within, AgentResult, AgentResultExt, WorkspaceUnit};

use super::{str_param, WorkspaceContext};

impl WorkspaceContext {
    pub(super) fn try_handle_read_sync(&self, params: &Value) -> Option<AgentResult> {
        if has_batch_targets(params) {
            return None;
        }
        let raw_target = str_param(params, "target").unwrap_or("").trim();
        if raw_target.is_empty() {
            return Some(AgentResult::error("target is required for read."));
        }
        if parse_build_log_target(raw_target).is_some() {
            return Some(dispatch_build_log_read(raw_target, params));
        }
        let raw_view = str_param(params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        let budget = params.get("budget").and_then(Value::as_u64).map(|v| v as usize);
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);

        let explicit_range = match parse_read_explicit_range(params, &self.units, raw_target, &raw_view) {
            Ok(r) => r,
            Err(msg) => return Some(AgentResult::error(msg)),
        };

        let unaliased = match split_known_alias(&self.units, raw_target) {
            Some((_, rest)) => rest,
            None => raw_target,
        };
        let (_, target_line_spec) = strip_line_spec(unaliased);
        let resolved_path = resolve_target_path(&self.units, &self.anchor.root, raw_target);

        if let Some(ref p) = resolved_path {
            if !is_path_within(&self.anchor.root, p) {
                return Some(AgentResult::error(format!(
                    "Access denied: path '{raw_target}' is outside workspace '{}'.",
                    self.anchor.root.display()
                )));
            }
        }

        if let Some((start, end)) = explicit_range {
            let path = match resolved_path {
                Some(p) => p,
                None => return Some(AgentResult::error(format!("File not found: '{raw_target}'."))),
            };
            if !path.is_file() {
                return Some(missing_file_error(&path, &self.anchor.root, raw_target));
            }
            return Some(read_file_range(&path, &self.anchor.root, start, end, budget));
        }

        if matches!(raw_view.as_str(), "content" | "raw") {
            let path = match resolved_path {
                Some(p) => p,
                None => return Some(AgentResult::error(format!("File not found: '{raw_target}'."))),
            };
            if !path.is_file() {
                return Some(missing_file_error(&path, &self.anchor.root, raw_target));
            }
            return Some(read_file_content(&path, &self.anchor.root, offset, limit, budget));
        }

        if raw_view == "skeleton" {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return Some(syntax_skeleton(path, &self.anchor.root, budget));
                }
                if looks_like_file_path(unaliased) {
                    return Some(missing_file_error(path, &self.anchor.root, raw_target));
                }
            }
        }

        if matches!(raw_view.as_str(), "outline" | "auto") && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if !path.is_file() {
                    if looks_like_file_path(unaliased) {
                        return Some(missing_file_error(path, &self.anchor.root, raw_target));
                    }
                } else {
                    let ext = path
                        .extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    let route = route_unit(
                        &self.units,
                        &self.anchor.root,
                        Some(raw_target),
                        self.active_alias().as_deref(),
                    );
                    if let RouteDecision::Unit(unit) = route {
                        let backend_matches_ext =
                            (unit.kind.is_rust() && ext == "rs") || (unit.kind.is_dotnet() && ext == "cs");
                        if backend_matches_ext && self.is_unit_warm_fast(unit) {
                            return None;
                        }
                    }
                    return Some(syntax_outline(path, &self.anchor.root, offset, limit));
                }
            }
        }

        None
    }

    pub(super) async fn handle_read(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        params: Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        if let Some(batch) = extract_batch_targets(&params) {
            return self
                .handle_read_batch(ctx_arc, batch, &params, session_cache)
                .await;
        }
        self.handle_read_single(params).await
    }

    async fn handle_read_batch(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        targets: Vec<String>,
        base_params: &Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        if targets.is_empty() {
            return AgentResult::error("read(targets=[...]) requires at least one target.");
        }
        // Within-batch deduplication: avoid reading identical targets twice in the same call.
        let mut seen = HashSet::new();
        let deduped_targets: Vec<String> = targets
            .into_iter()
            .filter(|t| seen.insert(t.to_ascii_lowercase()))
            .collect();

        let total_budget = base_params
            .get("budget")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1_000, 40_000))
            .unwrap_or(9_000);
        // Allow 1.5x proportional share per item (clamped within total_budget) so short items
        // let medium items in the same batch finish without premature truncation while preserving the <10KB anti-spill cap.
        let per_item_budget = (total_budget.saturating_mul(3)
            / (deduped_targets.len().max(1) * 2))
            .clamp(1_200, 6_000.min(total_budget));

        // Execute batch targets concurrently (bounded to 8 in-flight workers) while preserving order
        // and applying per-item disk-mtime-validated session deduplication when available.
        let sem = Arc::new(Semaphore::new(8));
        let mut set: JoinSet<(usize, String, AgentResult)> = JoinSet::new();
        for (idx, target) in deduped_targets.into_iter().enumerate() {
            let ctx = Arc::clone(ctx_arc);
            let permit_sem = Arc::clone(&sem);
            let cache_opt = session_cache.cloned();
            let dedup_req = cache_opt.as_ref().and_then(|_| {
                SessionWorkingSet::build_batch_item_request(&target, base_params, &self.anchor.root)
            });
            let mut single = base_params.clone();
            if let Value::Object(ref mut map) = single {
                map.remove("targets");
                map.remove("session");
                map.remove("dedup");
                map.remove("force");
                map.insert("target".to_string(), Value::String(target.clone()));
                map.entry("budget".to_string())
                    .or_insert_with(|| json!(per_item_budget));
            }
            set.spawn(async move {
                if let (Some(ref cache), Some(ref req)) = (&cache_opt, &dedup_req) {
                    if let Some(hit) = cache.try_hit(req) {
                        return (idx, target, hit);
                    }
                }
                let _permit = permit_sem.acquire_owned().await.ok();
                let res = ctx.handle_read_single(single).await;
                if let (Some(ref cache), Some(ref req)) = (&cache_opt, &dedup_req) {
                    cache.record_read(req, &res, &ctx.anchor.root);
                }
                (idx, target, res)
            });
        }

        let mut ordered: Vec<(usize, String, AgentResult)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(entry) = joined {
                ordered.push(entry);
            }
        }
        ordered.sort_by_key(|(idx, _, _)| *idx);

        let mut results: Vec<(String, AgentResult)> = Vec::with_capacity(ordered.len());
        let mut ok_count = 0usize;
        let mut used_chars = 0usize;
        let mut truncated = false;

        for (_, target, res) in ordered {
            if !res.is_error() {
                ok_count += 1;
            }
            let approx_len = crate::format::render_compact("read", &res).len();
            if !results.is_empty() && used_chars + approx_len > total_budget {
                truncated = true;
                results.push((
                    target,
                    AgentResult::ok(
                        "Skipped payload due to shared batch budget; read directly if needed.",
                        json!({ "budgetSkipped": true }),
                    ),
                ));
                continue;
            }
            used_chars += approx_len;
            results.push((target, res));
        }

        let total = results.len();
        let items: Vec<Value> = results
            .into_iter()
            .map(|(t, r)| {
                json!({
                    "target": t,
                    "status": r.status,
                    "summary": r.summary,
                    "data": r.data,
                })
            })
            .collect();

        AgentResult::ok(
            format!("Batch read: {ok_count}/{total} target(s) succeeded."),
            json!({
                "batch": true,
                "total": total,
                "succeeded": ok_count,
                "truncated": truncated,
                "items": items,
            }),
        )
    }

    pub(super) async fn handle_read_single(&self, params: Value) -> AgentResult {
        let raw_target = str_param(&params, "target")
            .unwrap_or("")
            .trim()
            .to_string();
        if raw_target.is_empty() {
            return AgentResult::error("target (or targets array) is required for read.");
        }
        if parse_build_log_target(&raw_target).is_some() {
            return dispatch_build_log_read(&raw_target, &params);
        }

        let raw_view = str_param(&params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        let budget = params.get("budget").and_then(Value::as_u64).map(|v| v as usize);
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);

        let explicit_range = match parse_read_explicit_range(&params, &self.units, &raw_target, &raw_view) {
            Ok(r) => r,
            Err(msg) => return AgentResult::error(msg),
        };

        let (unaliased_target, _) = match split_known_alias(&self.units, &raw_target) {
            Some((u, rest)) => (rest.to_string(), Some(u)),
            None => (raw_target.clone(), None),
        };
        let (_, target_line_spec) = strip_line_spec(&unaliased_target);
        let resolved_path = resolve_target_path(&self.units, &self.anchor.root, &raw_target);

        if let Some(ref p) = resolved_path {
            if !is_path_within(&self.anchor.root, p) {
                return AgentResult::error(format!(
                    "Access denied: path '{raw_target}' is outside workspace '{}'.",
                    self.anchor.root.display()
                ));
            }
        }

        if let Some((start, end)) = explicit_range {
            let Some(path) = resolved_path else {
                return AgentResult::error(format!("File not found: '{raw_target}'."));
            };
            if !path.is_file() {
                return missing_file_error(&path, &self.anchor.root, &raw_target);
            }
            return read_file_range(&path, &self.anchor.root, start, end, budget);
        }

        if matches!(raw_view.as_str(), "content" | "raw") {
            let Some(path) = resolved_path else {
                return AgentResult::error(format!("File not found: '{raw_target}'."));
            };
            if !path.is_file() {
                return missing_file_error(&path, &self.anchor.root, &raw_target);
            }
            return read_file_content(&path, &self.anchor.root, offset, limit, budget);
        }

        if raw_view == "body" && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return read_file_content(path, &self.anchor.root, offset, limit, budget);
                }
                if looks_like_file_path(&unaliased_target) {
                    return missing_file_error(path, &self.anchor.root, &raw_target);
                }
            }
        }

        if raw_view == "skeleton" {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return syntax_skeleton(path, &self.anchor.root, budget);
                }
                if looks_like_file_path(&unaliased_target) {
                    return missing_file_error(path, &self.anchor.root, &raw_target);
                }
            }
        }

        if matches!(raw_view.as_str(), "outline" | "auto") && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if !path.is_file() {
                    if looks_like_file_path(&unaliased_target) {
                        return missing_file_error(path, &self.anchor.root, &raw_target);
                    }
                } else {
                    // For `view="auto"` on short files (<=90 lines & <=4 KB), return full numbered source in 1 shot
                    // instead of forcing a follow-up range read. Explicit `view="outline"` preserves outline semantics.
                    if raw_view == "auto" {
                        if let Ok(meta) = std::fs::metadata(path) {
                            if meta.len() <= 4_096 {
                                if let Ok(txt) = read_cached_text_file(path, &self.anchor.root) {
                                    if txt.lines().count() <= 90 {
                                        return read_file_content(path, &self.anchor.root, offset, limit, budget);
                                    }
                                }
                            }
                        }
                    }
                    let ext = path
                        .extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    let route = route_unit(
                        &self.units,
                        &self.anchor.root,
                        Some(&raw_target),
                        self.active_alias().as_deref(),
                    );
                    if let RouteDecision::Unit(unit) = route {
                        let backend_matches_ext = (unit.kind.is_rust() && ext == "rs")
                            || (unit.kind.is_dotnet() && ext == "cs")
                            || (unit.kind.is_frontend()
                                && matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts" | "html"));
                        if backend_matches_ext
                            && (unit.kind.is_frontend() || self.is_unit_warm(unit).await)
                        {
                            let mut fwd = params.clone();
                            if let Value::Object(ref mut m) = fwd {
                                m.insert("view".to_string(), json!("outline"));
                            }
                            let res = self.call_unit(unit, "read", fwd).await;
                            if !res.is_error() {
                                return res;
                            }
                        }
                    }
                    return syntax_outline(path, &self.anchor.root, offset, limit);
                }
            }
        }

        if let Some(ref path) = resolved_path {
            if !path.is_file() && looks_like_file_path(&unaliased_target) {
                return missing_file_error(path, &self.anchor.root, &raw_target);
            }
        }

        self.forward_with_bare_symbol_fallback("read", params, Some(&raw_target))
            .await
    }

    pub(crate) async fn read_single_for_slice(&self, params: Value) -> AgentResult {
        self.handle_read_single(params).await
    }
}

pub(super) fn parse_read_explicit_range(
    params: &Value,
    units: &[WorkspaceUnit],
    raw_target: &str,
    raw_view: &str,
) -> Result<Option<(usize, Option<usize>)>, String> {
    let top_start = params
        .get("startLine")
        .or_else(|| params.get("arguments").and_then(|a| a.get("startLine")))
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let top_end = params
        .get("endLine")
        .or_else(|| params.get("arguments").and_then(|a| a.get("endLine")))
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    if let Some(s) = top_start {
        if s == 0 {
            return Err("Invalid startLine '0': line numbers are 1-based (>= 1).".to_string());
        }
        if let Some(e) = top_end {
            if e == 0 || e < s {
                return Err(format!(
                    "Invalid line range {s}-{e}: endLine must be >= startLine and >= 1."
                ));
            }
        }
        return Ok(Some((s, top_end)));
    }

    match parse_line_range_checked(raw_view) {
        LineSpecParse::Invalid(msg) => return Err(msg),
        LineSpecParse::Valid(s, e) => return Ok(Some((s, e))),
        LineSpecParse::None => {}
    }

    let unaliased = match split_known_alias(units, raw_target) {
        Some((_, rest)) => rest,
        None => raw_target,
    };
    if !crate::routing::is_symbol_target(unaliased) {
        match parse_target_line_spec(unaliased) {
            (_, LineSpecParse::Invalid(msg)) => return Err(msg),
            (_, LineSpecParse::Valid(s, Some(e))) => return Ok(Some((s, Some(e)))),
            (_, LineSpecParse::Valid(s, None)) if matches!(raw_view, "range" | "lines") => {
                return Ok(Some((s, None)));
            }
            _ => {}
        }
    }

    if matches!(raw_view, "range" | "lines") {
        return Ok(Some((1, None)));
    }

    Ok(None)
}


pub(super) fn has_batch_targets(params: &Value) -> bool {
    params.get("targets").is_some_and(Value::is_array)
        || params.get("target").is_some_and(Value::is_array)
}

pub(super) fn first_batch_target(params: &Value) -> Option<&str> {
    params
        .get("targets")
        .or_else(|| params.get("target"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find_map(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}


pub(super) fn extract_batch_targets(params: &Value) -> Option<Vec<String>> {
    let arr = params
        .get("targets")
        .and_then(Value::as_array)
        .or_else(|| params.get("target").and_then(Value::as_array))?;
    let list: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    Some(list)
}


pub(super) fn dispatch_build_log_read(raw_target: &str, params: &Value) -> AgentResult {
    let start_line = params
        .get("startLine")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let end_line = params
        .get("endLine")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let query = params
        .get("query")
        .or_else(|| params.get("arguments").and_then(|a| a.get("query")))
        .and_then(Value::as_str);
    let context_lines = params
        .get("contextLines")
        .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(10))
        .unwrap_or(3);
    let budget = params.get("budget").and_then(Value::as_u64).map(|n| n as usize);
    read_build_log(raw_target, start_line, end_line, query, context_lines, budget)
}

