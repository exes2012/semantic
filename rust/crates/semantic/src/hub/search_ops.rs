use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use rust_backend::build_log::{parse_build_log_target, search_build_log};

use crate::fast_search::run_fast_search;
use crate::routing::{resolve_target_path, split_known_alias};
use crate::types::{AgentResult, AgentResultExt, WorkspaceUnit, WorkspaceUnitKind};

use super::{str_param, WorkspaceContext};

impl WorkspaceContext {
    pub(super) async fn handle_search(&self, ctx_arc: &Arc<WorkspaceContext>, params: Value) -> AgentResult {
        if let Some(queries) = extract_batch_queries(&params) {
            return self.handle_search_batch(ctx_arc, queries, &params).await;
        }
        self.handle_search_single(ctx_arc, params).await
    }

    async fn handle_search_batch(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        queries: Vec<String>,
        base_params: &Value,
    ) -> AgentResult {
        if queries.is_empty() {
            return AgentResult::error("search(queries=[...]) requires at least one query.");
        }
        let mut seen = HashSet::new();
        let deduped: Vec<String> = queries
            .into_iter()
            .filter(|q| seen.insert(q.to_ascii_lowercase()))
            .take(12)
            .collect();

        let total_budget = base_params
            .get("budget")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1_000, 32_000))
            .unwrap_or_else(|| crate::client_budget::current_budget().search);
        let default_per_query_limit = (24 / deduped.len().max(1)).clamp(5, 15);
        let sem = Arc::new(Semaphore::new(8));
        let mut set: JoinSet<(usize, String, AgentResult)> = JoinSet::new();

        for (idx, q) in deduped.into_iter().enumerate() {
            let ctx = Arc::clone(ctx_arc);
            let permit_sem = Arc::clone(&sem);
            let mut single = base_params.clone();
            if let Value::Object(ref mut map) = single {
                map.remove("queries");
                map.insert("query".to_string(), Value::String(q.clone()));
                map.entry("limit".to_string())
                    .or_insert_with(|| json!(default_per_query_limit));
            }
            set.spawn(async move {
                let _permit = permit_sem.acquire_owned().await.ok();
                let res = ctx.handle_search_single(&ctx, single).await;
                (idx, q, res)
            });
        }

        let mut ordered: Vec<(usize, String, AgentResult)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(item) = joined {
                ordered.push(item);
            }
        }
        ordered.sort_by_key(|(idx, _, _)| *idx);

        let mut ok_count = 0usize;
        let mut used_chars = 0usize;
        let mut truncated = false;
        let mut items: Vec<Value> = Vec::with_capacity(ordered.len());

        for (_, q, res) in ordered {
            if !res.is_error() {
                ok_count += 1;
            }
            let approx_len = crate::format::render_compact("search", &res).len();
            if !items.is_empty() && used_chars + approx_len > total_budget {
                truncated = true;
                items.push(json!({
                    "query": q,
                    "status": "ok",
                    "summary": "Skipped payload due to shared batch search budget; query directly if needed.",
                    "data": { "budgetSkipped": true },
                }));
                continue;
            }
            used_chars += approx_len;
            items.push(json!({
                "query": q,
                "status": res.status,
                "summary": res.summary,
                "data": res.data,
            }));
        }

        let total = items.len();
        AgentResult::ok(
            format!("Batch search: {ok_count}/{total} query(s) succeeded."),
            json!({
                "batch": true,
                "total": total,
                "succeeded": ok_count,
                "truncated": truncated,
                "items": items,
            }),
        )
    }

    async fn handle_search_single(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        params: Value,
    ) -> AgentResult {
        if let Some(scope) = str_param(&params, "scope") {
            if parse_build_log_target(scope).is_some() {
                return dispatch_build_log_search(scope, &params);
            }
        }
        let kind = str_param(&params, "kind")
            .unwrap_or("symbol")
            .to_ascii_lowercase();

        let has_project_arg = params
            .get("arguments")
            .and_then(|a| a.get("project"))
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

        if matches!(kind.as_str(), "text" | "regex" | "file") && !has_project_arg {
            let anchor = self.anchor.root.clone();
            let units = self.units.clone();
            return tokio::task::spawn_blocking(move || run_fast_search(&anchor, &units, &params))
                .await
                .unwrap_or_else(|e| AgentResult::error(format!("Search worker failed: {e}")));
        }

        let exclude_tests = params
            .get("excludeTests")
            .or_else(|| params.get("arguments").and_then(|a| a.get("excludeTests")))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let include_spec = params
            .get("include")
            .or_else(|| params.get("arguments").and_then(|a| a.get("include")))
            .and_then(Value::as_str)
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let want_body = include_spec.split(',').any(|s| s.trim() == "body");
        let want_context = include_spec.split(',').any(|s| s.trim() == "context");
        let context_lines = params
            .get("contextLines")
            .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(1, 5))
            .unwrap_or(2);
        let max_lines = params
            .get("maxLines")
            .or_else(|| params.get("arguments").and_then(|a| a.get("maxLines")))
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(5, 80))
            .unwrap_or(25);

        let mut res = self.handle_symbol_search(params).await;
        if exclude_tests && !res.is_error() {
            res = self.filter_symbol_search_exclude_tests(res);
        }
        if (want_body || want_context) && !res.is_error() {
            self.enrich_symbol_search_snippets(ctx_arc, &mut res, want_body, context_lines, max_lines)
                .await;
        }
        res
    }

    async fn enrich_symbol_search_snippets(
        &self,
        ctx_arc: &Arc<WorkspaceContext>,
        res: &mut AgentResult,
        want_body: bool,
        context_lines: usize,
        max_lines: usize,
    ) {
        let Some(Value::Object(ref mut data)) = res.data else {
            return;
        };
        let Some(items) = data.get_mut("items").and_then(Value::as_array_mut) else {
            return;
        };
        if items.is_empty() {
            return;
        }

        let max_enrich = items.len().min(5);
        let mut set: JoinSet<(usize, Option<String>)> = JoinSet::new();
        for (idx, item) in items.iter().take(max_enrich).enumerate() {
            let file = item
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
            let handle = item
                .get("handle")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(ToString::to_string);
            let ctx = Arc::clone(ctx_arc);

            set.spawn(async move {
                let snippet = if want_body {
                    let target = handle
                        .filter(|h| !h.is_empty())
                        .unwrap_or_else(|| format!("{file}:{line}"));
                    let body_res = ctx
                        .handle_read_single(json!({
                            "target": target,
                            "view": "body",
                            "budget": 1_800,
                        }))
                        .await;
                    body_res
                        .data
                        .as_ref()
                        .and_then(|d| {
                            d.get("body")
                                .or_else(|| d.get("content"))
                                .and_then(Value::as_str)
                        })
                        .map(|s| clip_lines(s, max_lines))
                } else if !file.is_empty() && line > 0 {
                    let start = line.saturating_sub(context_lines).max(1);
                    let end = line + context_lines;
                    let range_res = ctx
                        .handle_read_single(json!({
                            "target": format!("{file}:{start}-{end}"),
                            "budget": 1_200,
                        }))
                        .await;
                    range_res
                        .data
                        .as_ref()
                        .and_then(|d| d.get("content").and_then(Value::as_str))
                        .map(ToString::to_string)
                } else {
                    None
                };
                (idx, snippet)
            });
        }

        let mut collected: Vec<(usize, String)> = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok((idx, Some(snip))) = joined {
                if !snip.trim().is_empty() {
                    collected.push((idx, snip));
                }
            }
        }
        collected.sort_by_key(|(idx, _)| *idx);

        let mut used_chars = 0usize;
        const MAX_ENRICH_CHARS: usize = 5_500;
        for (idx, snip) in collected {
            if used_chars > 0 && used_chars + snip.len() > MAX_ENRICH_CHARS {
                break;
            }
            used_chars += snip.len();
            if let Some(Value::Object(ref mut obj)) = items.get_mut(idx) {
                obj.insert("snippet".to_string(), Value::String(snip));
            }
        }
    }

    fn filter_symbol_search_exclude_tests(&self, mut res: AgentResult) -> AgentResult {
        let Some(Value::Object(ref mut data)) = res.data else {
            return res;
        };
        let Some(Value::Array(items)) = data.get_mut("items") else {
            return res;
        };
        let before = items.len();
        let mut cfg_cache: HashMap<PathBuf, Vec<(usize, usize)>> = HashMap::new();
        items.retain(|item| {
            let file = item
                .get("file")
                .or_else(|| item.get("path"))
                .or_else(|| item.get("filePath"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if file.is_empty() {
                return true;
            }
            if crate::fast_search::is_strict_test_path(file) {
                return false;
            }
            if file.to_ascii_lowercase().ends_with(".rs") {
                if let Some(line) = item.get("line").and_then(Value::as_u64) {
                    if let Some(full) = resolve_target_path(&self.units, &self.anchor.root, file) {
                        let ranges = cfg_cache.entry(full.clone()).or_insert_with(|| {
                            std::fs::read_to_string(&full)
                                .map(|s| rust_backend::reads::rust_cfg_test_ranges(&s))
                                .unwrap_or_default()
                        });
                        let l = line as usize;
                        if ranges.iter().any(|&(s, e)| l >= s && l <= e) {
                            return false;
                        }
                    }
                }
            }
            true
        });
        let after = items.len();
        if after != before {
            let removed = before - after;
            data.insert("returned".to_string(), json!(after));
            if let Some(prev_total) = data.get("total").and_then(Value::as_u64) {
                data.insert(
                    "total".to_string(),
                    json!((prev_total as usize).saturating_sub(removed)),
                );
            }
            res.summary = format!(
                "{} (excludeTests filtered {} test match(es); {} shown).",
                res.summary.trim_end_matches('.'),
                removed,
                after
            );
        }
        res
    }

    async fn handle_symbol_search(&self, mut params: Value) -> AgentResult {

        if str_param(&params, "scope").is_none() {
            if let Some(q) = str_param(&params, "query").map(ToOwned::to_owned) {
                if let Some((unit, rest)) = split_known_alias(&self.units, &q) {
                    if let Value::Object(ref mut map) = params {
                        map.insert("scope".to_string(), json!(unit.alias));
                        map.insert("query".to_string(), json!(rest));
                    }
                }
            }
        }

        let scope = str_param(&params, "scope").map(ToOwned::to_owned);
        let semantic_units: Vec<&WorkspaceUnit> = self
            .units
            .iter()
            .filter(|u| u.kind.is_semantic())
            .collect();

        if semantic_units.is_empty() {
            return AgentResult::error(
                "No Rust or .NET semantic units discovered for symbol search. Use kind=\"text\" or kind=\"file\".",
            );
        }

        if let Some(ref sc) = scope {
            let unit_target = if let Some((u, rest)) = split_known_alias(&self.units, sc) {
                if !rest.trim().is_empty() {
                    if let Value::Object(ref mut map) = params {
                        let args = map
                            .entry("arguments".to_string())
                            .or_insert_with(|| json!({}));
                        if let Value::Object(ref mut amap) = args {
                            amap.entry("path".to_string())
                                .or_insert_with(|| json!(rest.trim()));
                        }
                        map.insert("scope".to_string(), json!(u.alias));
                    }
                }
                Some(u)
            } else {
                semantic_units
                    .iter()
                    .copied()
                    .find(|u| u.alias.eq_ignore_ascii_case(sc))
            };

            if let Some(unit) = unit_target {
                return self.call_unit(unit, "search", params).await;
            }
        }

        if semantic_units.len() == 1 {
            return self.call_unit(semantic_units[0], "search", params).await;
        }

        // Avoid spawning extra daemons for auxiliary standalone `.csproj` units on bare fanout
        // when at least one `.sln` or `Cargo.toml` unit already exists in this workspace.
        let has_primary_unit = semantic_units
            .iter()
            .any(|u| matches!(u.kind, WorkspaceUnitKind::Solution | WorkspaceUnitKind::RustWorkspace));
        let fanout_targets: Vec<&WorkspaceUnit> = if has_primary_unit {
            semantic_units
                .iter()
                .copied()
                .filter(|u| u.kind != WorkspaceUnitKind::Project)
                .collect()
        } else {
            semantic_units.clone()
        };
        if fanout_targets.len() == 1 {
            return self.call_unit(fanout_targets[0], "search", params).await;
        }

        let query = str_param(&params, "query").unwrap_or("").to_string();
        let offset = params.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
        let limit = (params.get("limit").and_then(Value::as_u64).unwrap_or(30) as usize)
            .clamp(1, 2000);

        let mut fanout_params = params.clone();
        if let Value::Object(ref mut map) = fanout_params {
            map.remove("offset");
            map.insert("limit".to_string(), json!(offset + limit));
        }

        let outcomes = self
            .fanout_units(&fanout_targets, "search", fanout_params)
            .await;

        let mut all_items: Vec<Value> = Vec::new();
        let mut total_count = 0usize;
        let mut any_truncated = false;
        let mut failures = Map::new();
        let mut searched_aliases = Vec::new();

        for (alias, res) in outcomes {
            searched_aliases.push(alias.clone());
            if res.is_error() {
                failures.insert(alias, json!(res.summary));
                continue;
            }
            if let Some(Value::Object(mut data)) = res.data {
                let unit_items = match data.remove("items") {
                    Some(Value::Array(arr)) => arr,
                    _ => Vec::new(),
                };
                let unit_total = data
                    .get("total")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(unit_items.len());
                let unit_trunc = data
                    .get("truncated")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                total_count += unit_total;
                any_truncated |= unit_trunc;
                all_items.extend(unit_items);
            }
        }

        let q_lower = query.to_ascii_lowercase();
        all_items.sort_by(|a, b| {
            let sa = symbol_match_rank(a, &q_lower);
            let sb = symbol_match_rank(b, &q_lower);
            sb.cmp(&sa)
        });

        let start = offset.min(all_items.len());
        let end = (start + limit).min(all_items.len());
        let page: Vec<Value> = all_items.drain(start..end).collect();
        let more = all_items.len() > start || (any_truncated && total_count > offset + page.len());

        let mut data = Map::new();
        data.insert("returned".to_string(), json!(page.len()));
        data.insert("total".to_string(), json!(total_count));
        data.insert("truncated".to_string(), json!(more));
        if more {
            data.insert("nextOffset".to_string(), json!(offset + page.len()));
        }
        if !failures.is_empty() {
            data.insert("failures".to_string(), Value::Object(failures.clone()));
        }
        data.insert("items".to_string(), Value::Array(page));

        if failures.len() == searched_aliases.len() {
            return AgentResult {
                status: "error".to_string(),
                summary: format!(
                    "Symbol search failed across all units ({}).",
                    searched_aliases.join(", ")
                ),
                data: Some(Value::Object(data)),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }

        let summary = format!(
            "{} match(es) across {}.",
            data["returned"],
            searched_aliases.join(", ")
        );
        AgentResult::ok(summary, Value::Object(data))
    }
}

pub(super) fn extract_search_path_hint(units: &[WorkspaceUnit], params: &Value) -> Option<String> {
    if let Some(scope) = str_param(params, "scope") {
        if !units.iter().any(|u| u.alias.eq_ignore_ascii_case(scope))
            && split_known_alias(units, scope).is_none()
            && (scope.contains('/') || scope.contains('\\') || Path::new(scope).is_absolute())
        {
            return Some(scope.to_string());
        }
    }
    if let Some(p) = params
        .get("arguments")
        .and_then(|a| a.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if p.contains('/') || p.contains('\\') || Path::new(p).is_absolute() {
            return Some(p.to_string());
        }
    }
    None
}

pub(super) fn strip_glob_tail(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in norm.split('/') {
        if seg.contains('*') || seg.contains('?') {
            break;
        }
        parts.push(seg);
    }
    parts.join("/")
}

pub(super) fn extract_batch_queries(params: &Value) -> Option<Vec<String>> {
    let arr = params
        .get("queries")
        .or_else(|| params.get("arguments").and_then(|a| a.get("queries")))
        .and_then(Value::as_array)?;
    let list: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}


pub(super) fn dispatch_build_log_search(scope: &str, params: &Value) -> AgentResult {
    let query = str_param(params, "query").unwrap_or("");
    let kind = str_param(params, "kind")
        .unwrap_or("text")
        .to_ascii_lowercase();
    let is_regex = kind == "regex";
    let context_lines = params
        .get("contextLines")
        .or_else(|| params.get("arguments").and_then(|a| a.get("contextLines")))
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(10))
        .unwrap_or(2);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(30);
    let offset = params
        .get("offset")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0);
    search_build_log(scope, query, is_regex, context_lines, limit, offset)
}

pub(super) fn clip_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        text.to_string()
    } else {
        let mut out = lines[..max_lines].join("\n");
        out.push_str(&format!("\n... (+{} lines)", lines.len() - max_lines));
        out
    }
}


pub(super) fn symbol_match_rank(item: &Value, query_lower: &str) -> u8 {
    let Some(name) = item.get("name").and_then(Value::as_str) else {
        return 0;
    };
    let lower = name.to_ascii_lowercase();
    let no_params = lower.split('(').next().unwrap_or(&lower).trim();
    let short = no_params
        .rsplit("::")
        .next()
        .and_then(|s| s.rsplit('.').next())
        .unwrap_or(no_params);
    if lower == query_lower
        || no_params == query_lower
        || short == query_lower
        || no_params.ends_with(&format!(".{query_lower}"))
        || no_params.ends_with(&format!("::{query_lower}"))
    {
        3
    } else if short.starts_with(query_lower) || no_params.starts_with(query_lower) {
        2
    } else if lower.contains(query_lower) {
        1
    } else {
        0
    }
}
