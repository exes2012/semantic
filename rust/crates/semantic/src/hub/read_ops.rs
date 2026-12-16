use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use rust_backend::build_log::{parse_build_log_target, read_build_log};

use crate::file_cache::read_cached_text_file;
use crate::routing::{
    degrade_target_line_col, looks_like_file_path, parse_line_range_checked,
    parse_target_line_spec, resolve_target_path, route_unit, split_known_alias, strip_line_spec,
    LineSpecParse, RouteDecision,
};
use crate::session_cache::{DedupRequest, SessionWorkingSet};
use crate::syntax::{
    missing_file_error, read_file_content_with_reserve, read_file_range_with_reserve,
    syntax_outline_opts, syntax_skeleton,
};
use crate::types::{is_path_within, AgentResult, AgentResultExt, WorkspaceUnit};

use super::read_fallback::{
    annotate_resolved_fallback, resolve_rust_module_fallback, RustModuleFallback,
};
#[path = "read_questions.rs"]
mod read_questions;
use super::{str_param, WorkspaceContext};

impl WorkspaceContext {
    pub(super) fn try_handle_read_sync(&self, params: &Value) -> Option<AgentResult> {
        if has_batch_targets(params) || read_questions::has_questions_param(params) {
            return None;
        }
        let raw_target = str_param(params, "target").unwrap_or("").trim();
        if raw_target.is_empty() {
            return Some(AgentResult::error("target is required for read."));
        }
        if parse_build_log_target(raw_target).is_some() {
            return Some(dispatch_build_log_read(raw_target, params));
        }
        if crate::investigate::artifact::is_investigation_artifact_target(raw_target) {
            return Some(crate::investigate::artifact::read_investigation_artifact(
                raw_target, params,
            ));
        }
        let raw_view = str_param(params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        if crate::investigate::views::is_investigation_view(&raw_view) {
            return None;
        }
        let budget = params.get("budget").and_then(Value::as_u64).map(|v| v as usize);
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);
        let exclude_tests = crate::compact_read::parse_exclude_tests_flag(params);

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

        let mut fallback_info: Option<RustModuleFallback> = None;
        let resolved_path = match resolved_path {
            Some(p) if !p.is_file() => {
                if let Some(fb) = resolve_rust_module_fallback(&p, &self.anchor.root, raw_target) {
                    let resolved = fb.path.clone();
                    fallback_info = Some(fb);
                    Some(resolved)
                } else {
                    Some(p)
                }
            }
            other => other,
        };
        let finish = |mut res: AgentResult| {
            if let Some(ref fb) = fallback_info {
                annotate_resolved_fallback(&mut res, fb);
            }
            res
        };
        if let Some(ref path) = resolved_path {
            let route_target = fallback_info
                .as_ref()
                .map(|fb| fb.resolved_rel.as_str())
                .unwrap_or(raw_target);
            self.maybe_warmup_rust_for_path(path, route_target);
        }

        if let Some((start, end)) = explicit_range {
            let path = match resolved_path {
                Some(p) => p,
                None => return Some(AgentResult::error(format!("File not found: '{raw_target}'."))),
            };
            if !path.is_file() {
                return Some(missing_file_error(&path, &self.anchor.root, raw_target));
            }
            return Some(finish(read_file_range_with_reserve(
                &path,
                &self.anchor.root,
                start,
                end,
                budget,
                exclude_tests,
                0,
            )));
        }

        if matches!(raw_view.as_str(), "content" | "raw") {
            let path = match resolved_path {
                Some(p) => p,
                None => return Some(AgentResult::error(format!("File not found: '{raw_target}'."))),
            };
            if !path.is_file() {
                return Some(missing_file_error(&path, &self.anchor.root, raw_target));
            }
            return Some(finish(read_file_content_with_reserve(
                &path,
                &self.anchor.root,
                offset,
                limit,
                budget,
                exclude_tests,
                0,
            )));
        }

        if raw_view == "skeleton" {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return Some(finish(syntax_skeleton(path, &self.anchor.root, budget)));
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
                    let route_target = fallback_info
                        .as_ref()
                        .map(|fb| fb.resolved_rel.as_str())
                        .unwrap_or(raw_target);
                    let route = route_unit(
                        &self.units,
                        &self.anchor.root,
                        Some(route_target),
                        self.active_alias().as_deref(),
                    );
                    if let RouteDecision::Unit(unit) = route {
                        let backend_matches_ext =
                            (unit.kind.is_rust() && ext == "rs") || (unit.kind.is_dotnet() && ext == "cs");
                        if backend_matches_ext && self.is_unit_warm_fast(unit) && !exclude_tests {
                            return None;
                        }
                    }
                    return Some(finish(syntax_outline_opts(
                        path,
                        &self.anchor.root,
                        offset,
                        limit,
                        exclude_tests,
                    )));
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
        if let Some(res) = read_questions::try_handle_read_questions(ctx_arc, &params).await {
            return res;
        }
        let raw_view = str_param(&params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        if !crate::investigate::views::is_investigation_view(&raw_view) {
            if let Some(batch) = extract_batch_targets(&params) {
                return self
                    .handle_read_batch(ctx_arc, batch, &params, session_cache)
                    .await;
            }
        }
        self.handle_read_single_guided(params, session_cache).await
    }

    async fn handle_read_batch(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        targets: Vec<BatchReadItem>,
        base_params: &Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        if targets.is_empty() {
            return AgentResult::error("read(targets=[...]) requires at least one target.");
        }
        // Within-batch deduplication: avoid reading identical target+range specs twice in the same call.
        let mut seen = HashSet::new();
        let deduped_targets: Vec<BatchReadItem> = targets
            .into_iter()
            .filter(|t| seen.insert(t.dedup_key()))
            .collect();

        let client_budget = crate::client_budget::current_budget();
        let total_budget = base_params
            .get("budget")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1_000, client_budget.max_explicit_budget))
            .unwrap_or(client_budget.batch_read);
        // Allow 1.5x proportional share per item (clamped within total_budget) so short items
        // let medium items in the same batch finish without premature truncation while respecting the client's cap.
        let per_item_ceiling = (total_budget * 2 / 3).max(6_000).min(total_budget);
        let per_item_budget = (total_budget.saturating_mul(3)
            / (deduped_targets.len().max(1) * 2))
            .clamp(1_200.min(per_item_ceiling), per_item_ceiling);

        // Execute batch targets concurrently (bounded to 8 in-flight workers) while preserving order
        // and applying per-item disk-mtime-validated session deduplication when available.
        let sem = Arc::new(Semaphore::new(8));
        let mut set: JoinSet<(usize, String, Value, AgentResult, Option<DedupRequest>)> = JoinSet::new();
        for (idx, item) in deduped_targets.into_iter().enumerate() {
            let ctx = Arc::clone(ctx_arc);
            let permit_sem = Arc::clone(&sem);
            let cache_opt = session_cache.cloned();
            let display_target = item.display_label();
            let mut single = base_params.clone();
            if let Value::Object(ref mut map) = single {
                map.remove("targets");
                map.insert("target".to_string(), Value::String(item.target.clone()));
                if let Some(ref v) = item.view {
                    map.insert("view".to_string(), Value::String(v.clone()));
                }
                if let Some(s) = item.start_line {
                    map.insert("startLine".to_string(), json!(s));
                }
                if let Some(e) = item.end_line {
                    map.insert("endLine".to_string(), json!(e));
                }
                map.entry("budget".to_string())
                    .or_insert_with(|| json!(per_item_budget));
            }
            // Build dedup request BEFORE stripping batch-level `session`/`dedup`/`force`.
            let dedup_req = cache_opt.as_ref().and_then(|_| {
                SessionWorkingSet::build_batch_item_request(&item.target, &single, &self.anchor.root)
            });
            let item_meta_params = single.clone();
            if let Value::Object(ref mut map) = single {
                map.remove("session");
                map.remove("dedup");
                map.remove("force");
                map.remove(super::GUIDANCE_SESSION_KEY);
                map.remove(super::GUIDANCE_SKIP_KEY);
            }
            set.spawn(async move {
                if let (Some(ref cache), Some(ref req)) = (&cache_opt, &dedup_req) {
                    if let Some(hit) = cache.try_hit(req) {
                        return (idx, display_target, item_meta_params, hit, None);
                    }
                }
                let _permit = permit_sem.acquire_owned().await.ok();
                let res = ctx.handle_read_single(single).await;
                (idx, display_target, item_meta_params, res, dedup_req)
            });
        }

        let mut ordered: Vec<(usize, String, Value, AgentResult, Option<DedupRequest>)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(entry) = joined {
                ordered.push(entry);
            }
        }
        ordered.sort_by_key(|(idx, _, _, _, _)| *idx);

        let mut results: Vec<(String, AgentResult)> = Vec::with_capacity(ordered.len());
        let mut emitted_paging: HashSet<String> = HashSet::new();
        let (mut ok_count, mut error_count, mut any_degraded, mut used_chars, mut truncated) =
            (0usize, 0usize, false, 0usize, false);

        for (_, target, item_params, mut res, dedup_req) in ordered {
            let is_err = res.is_error();
            if is_err { error_count += 1; } else { ok_count += 1; }
            any_degraded |= res.degraded;
            let approx_len = crate::format::render_compact("read", &res).len();
            if !is_err && !results.is_empty() && used_chars + approx_len > total_budget {
                truncated = true;
                results.push((target, AgentResult::ok(
                    "Skipped payload due to shared batch budget; read directly if needed.",
                    json!({ "budgetSkipped": true }),
                )));
                continue;
            }
            let final_len = super::read_guidance::apply_batch_item_guidance(
                self, &item_params, base_params, dedup_req.as_ref(), session_cache, &mut res,
                used_chars, approx_len, total_budget, &mut emitted_paging,
            );
            used_chars += final_len;
            if let (Some(cache), Some(ref req)) = (session_cache, &dedup_req) {
                cache.record_read(req, &res, &self.anchor.root);
            }
            results.push((target, res));
        }

        let total = results.len();
        let items: Vec<Value> = results
            .into_iter()
            .map(|(t, r)| json!({ "target": t, "status": r.status, "summary": r.summary, "data": r.data, "degraded": r.degraded }))
            .collect();
        let status = if ok_count == 0 { "error" } else if error_count > 0 { "partial" } else { "ok" };
        let mut out = AgentResult::ok(format!("Batch read: {ok_count}/{total} target(s) succeeded."), json!({ "batch": true, "total": total, "succeeded": ok_count, "failed": error_count, "degraded": any_degraded, "truncated": truncated, "items": items })).with_degraded(any_degraded);
        out.status = status.to_string();
        out
    }

    pub(super) async fn handle_read_single(&self, params: Value) -> AgentResult {
        self.handle_read_single_with_reserve(params, 0).await
    }

    pub(super) async fn handle_read_single_with_reserve(&self, params: Value, tail_reserve: usize) -> AgentResult {
        let raw_target = str_param(&params, "target")
            .unwrap_or("")
            .trim()
            .to_string();
        if !raw_target.is_empty() {
            if parse_build_log_target(&raw_target).is_some() {
                return dispatch_build_log_read(&raw_target, &params);
            }
            if crate::investigate::artifact::is_investigation_artifact_target(&raw_target) {
                return crate::investigate::artifact::read_investigation_artifact(
                    &raw_target,
                    &params,
                );
            }
        }

        let raw_view = str_param(&params, "view")
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        if crate::investigate::views::is_investigation_view(&raw_view) {
            return crate::investigate::views::run(&raw_view, &params, self).await;
        }
        if raw_target.is_empty() {
            return AgentResult::error("target (or targets array) is required for read.");
        }
        let budget = params.get("budget").and_then(Value::as_u64).map(|v| v as usize);
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = params.get("limit").and_then(Value::as_u64).map(|v| v as usize);
        let exclude_tests = crate::compact_read::parse_exclude_tests_flag(&params);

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

        let mut fallback_info: Option<RustModuleFallback> = None;
        let resolved_path = match resolved_path {
            Some(p) if !p.is_file() => {
                if let Some(fb) = resolve_rust_module_fallback(&p, &self.anchor.root, &raw_target) {
                    let resolved = fb.path.clone();
                    fallback_info = Some(fb);
                    Some(resolved)
                } else {
                    Some(p)
                }
            }
            other => other,
        };
        let finish = |mut res: AgentResult| {
            if let Some(ref fb) = fallback_info {
                annotate_resolved_fallback(&mut res, fb);
            }
            res
        };
        if let Some(ref path) = resolved_path {
            let route_target = fallback_info
                .as_ref()
                .map(|fb| fb.resolved_rel.as_str())
                .unwrap_or(raw_target.as_str());
            self.maybe_warmup_rust_for_path(path, route_target);
        }

        if let Some((start, end)) = explicit_range {
            let Some(path) = resolved_path else {
                return AgentResult::error(format!("File not found: '{raw_target}'."));
            };
            if !path.is_file() {
                return missing_file_error(&path, &self.anchor.root, &raw_target);
            }
            return finish(read_file_range_with_reserve(
                &path,
                &self.anchor.root,
                start,
                end,
                budget,
                exclude_tests,
                tail_reserve,
            ));
        }

        if matches!(raw_view.as_str(), "content" | "raw") {
            let Some(path) = resolved_path else {
                return AgentResult::error(format!("File not found: '{raw_target}'."));
            };
            if !path.is_file() {
                return missing_file_error(&path, &self.anchor.root, &raw_target);
            }
            return finish(read_file_content_with_reserve(
                &path,
                &self.anchor.root,
                offset,
                limit,
                budget,
                exclude_tests,
                tail_reserve,
            ));
        }

        if raw_view == "body" && target_line_spec.is_none() {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return finish(read_file_content_with_reserve(
                        path,
                        &self.anchor.root,
                        offset,
                        limit,
                        budget,
                        exclude_tests,
                        0,
                    ));
                }
                if looks_like_file_path(&unaliased_target) {
                    return missing_file_error(path, &self.anchor.root, &raw_target);
                }
            }
        }

        if raw_view == "skeleton" {
            if let Some(ref path) = resolved_path {
                if path.is_file() {
                    return finish(syntax_skeleton(path, &self.anchor.root, budget));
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
                                        return finish(read_file_content_with_reserve(
                                            path,
                                            &self.anchor.root,
                                            offset,
                                            limit,
                                            budget,
                                            exclude_tests,
                                            0,
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    let ext = path
                        .extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                        .unwrap_or_default();
                    let route_target = fallback_info
                        .as_ref()
                        .map(|fb| fb.resolved_rel.as_str())
                        .unwrap_or(raw_target.as_str());
                    let route = route_unit(
                        &self.units,
                        &self.anchor.root,
                        Some(route_target),
                        self.active_alias().as_deref(),
                    );
                    if let RouteDecision::Unit(unit) = route {
                        let backend_matches_ext = (unit.kind.is_rust() && ext == "rs")
                            || (unit.kind.is_dotnet() && ext == "cs")
                            || (unit.kind.is_frontend()
                                && matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts" | "html"));
                        if backend_matches_ext
                            && !exclude_tests
                            && (unit.kind.is_frontend() || self.is_unit_warm(unit).await)
                        {
                            let mut fwd = params.clone();
                            if let Value::Object(ref mut m) = fwd {
                                m.insert("view".to_string(), json!("outline"));
                                if let Some(ref fb) = fallback_info {
                                    m.insert("target".to_string(), json!(fb.resolved_rel));
                                }
                            }
                            let res = self.call_unit(unit, "read", fwd).await;
                            if !res.is_error() {
                                return finish(res);
                            }
                        }
                    }
                    return finish(syntax_outline_opts(
                        path,
                        &self.anchor.root,
                        offset,
                        limit,
                        exclude_tests,
                    ));
                }
            }
        }

        if let Some(ref path) = resolved_path {
            if !path.is_file() && looks_like_file_path(&unaliased_target) {
                return missing_file_error(path, &self.anchor.root, &raw_target);
            }
        }

        let mut fwd_params = params;
        let degraded_text_target = if fallback_info.is_none()
            && resolved_path.as_ref().is_some_and(|p| p.is_file())
            && matches!(
                raw_view.as_str(),
                "range" | "lines" | "content" | "raw" | "outline" | "auto" | "skeleton"
            ) {
            degrade_target_line_col(&self.units, &raw_target)
        } else {
            None
        };
        let forward_target_owned: String;
        let forward_target = if let Some(ref fb) = fallback_info {
            if let Value::Object(ref mut m) = fwd_params {
                m.insert("target".to_string(), json!(fb.resolved_rel));
            }
            fb.resolved_rel.as_str()
        } else if let Some(degraded) = degraded_text_target {
            if let Value::Object(ref mut m) = fwd_params {
                m.insert("target".to_string(), json!(degraded));
            }
            forward_target_owned = degraded;
            forward_target_owned.as_str()
        } else {
            raw_target.as_str()
        };
        finish(
            self.forward_with_bare_symbol_fallback("read", fwd_params, Some(forward_target))
                .await,
        )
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

pub(super) struct BatchReadItem {
    pub(super) target: String,
    pub(super) view: Option<String>,
    pub(super) start_line: Option<usize>,
    pub(super) end_line: Option<usize>,
}

impl BatchReadItem {
    fn dedup_key(&self) -> String {
        format!(
            "{}|{:?}|{:?}|{:?}",
            self.target.to_ascii_lowercase(),
            self.view.as_deref().map(str::to_ascii_lowercase),
            self.start_line,
            self.end_line
        )
    }

    fn display_label(&self) -> String {
        match (self.start_line, self.end_line) {
            (Some(s), Some(e)) => format!("{}:{s}-{e}", self.target),
            (Some(s), None) => format!("{}:{s}", self.target),
            _ => self.target.clone(),
        }
    }
}

pub(super) fn first_batch_target(params: &Value) -> Option<&str> {
    params
        .get("targets")
        .or_else(|| params.get("target"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find_map(|item| {
                item.as_str()
                    .or_else(|| item.get("target").and_then(Value::as_str))
                    .or_else(|| item.get("path").and_then(Value::as_str))
            })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn extract_batch_targets(params: &Value) -> Option<Vec<BatchReadItem>> {
    let arr = params
        .get("targets")
        .and_then(Value::as_array)
        .or_else(|| params.get("target").and_then(Value::as_array))?;
    let mut list = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            list.push(BatchReadItem {
                target: s.to_string(),
                view: None,
                start_line: None,
                end_line: None,
            });
        } else if let Some(obj) = item.as_object() {
            let Some(t) = obj
                .get("target")
                .or_else(|| obj.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let view = obj
                .get("view")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let start_line = obj
                .get("startLine")
                .or_else(|| obj.get("start_line"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let end_line = obj
                .get("endLine")
                .or_else(|| obj.get("end_line"))
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            list.push(BatchReadItem {
                target: t.to_string(),
                view,
                start_line,
                end_line,
            });
        }
    }
    Some(list)
}


pub(super) fn dispatch_build_log_read(raw_target: &str, params: &Value) -> AgentResult {
    let start_line = params.get("startLine").and_then(Value::as_u64).map(|n| n as usize);
    let end_line = params.get("endLine").and_then(Value::as_u64).map(|n| n as usize);
    let query = params.get("query").or_else(|| params.get("arguments").and_then(|a| a.get("query"))).and_then(Value::as_str);
    let context_lines = params
        .get("contextLines")
        .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(10))
        .unwrap_or(3);
    let budget = params.get("budget").and_then(Value::as_u64).map(|n| n as usize);
    read_build_log(raw_target, start_line, end_line, query, context_lines, budget)
}

