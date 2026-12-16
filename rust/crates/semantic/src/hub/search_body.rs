use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::task::JoinSet;

use crate::file_cache::read_cached_text_file;
use crate::investigate::views::schedule_background_fact_index_warmup;
use crate::routing::{resolve_target_path, split_known_alias};
use crate::types::{is_path_within, AgentResult, AgentResultExt};

use super::extract_search_path_hint;
use super::super::read_guidance::is_guidance_code_file;
use super::super::WorkspaceContext;

const MAX_AUTO_BODY_SPAN_LINES: usize = 25;
const MAX_AUTO_BODY_HITS: usize = 3;
const MAX_AUTO_BODY_RESPONSE_BYTES: usize = 9_000;

pub(super) fn is_search_auto_body_enabled() -> bool {
    !std::env::var("SEMANTIC_SEARCH_AUTO_BODY")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
        .unwrap_or(false)
}

pub(super) fn maybe_warmup_fact_index_for_search(
    ctx: &WorkspaceContext,
    params: &Value,
    kind: &str,
    res: &AgentResult,
) {
    if res.is_error() {
        return;
    }
    if kind == "symbol" {
        if ctx.units.iter().any(|u| u.kind.is_semantic()) || search_result_has_code_file(res) {
            schedule_background_fact_index_warmup(&ctx.anchor.root);
        }
        return;
    }
    let path_hint_is_code = extract_search_path_hint(&ctx.units, params)
        .is_some_and(|p| is_guidance_code_file(Path::new(&p)));
    if path_hint_is_code || search_result_has_code_file(res) {
        schedule_background_fact_index_warmup(&ctx.anchor.root);
    }
}

fn search_result_has_code_file(res: &AgentResult) -> bool {
    res.data
        .as_ref()
        .and_then(|d| d.get("items"))
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().take(15).any(|it| {
                let file_str = it
                    .as_str()
                    .or_else(|| it.get("file").and_then(Value::as_str))
                    .or_else(|| it.get("path").and_then(Value::as_str));
                file_str.is_some_and(|s| is_guidance_code_file(Path::new(s)))
            })
        })
}

/// Attaches inline source bodies to up to 3 top short symbol hits (`span <= 25 lines`)
/// when the client omitted `include`, keeping total compact UTF-8 size <= `min(budget, 9000)`.
pub(super) fn attach_auto_short_bodies(
    ctx: &WorkspaceContext,
    params: &Value,
    res: &mut AgentResult,
) {
    if res.is_error() || !is_search_auto_body_enabled() {
        return;
    }
    let has_explicit_include = params
        .get("include")
        .or_else(|| params.get("arguments").and_then(|a| a.get("include")))
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if has_explicit_include {
        return;
    }

    let client_search_budget = crate::client_budget::current_budget().search;
    let explicit_budget = params
        .get("budget")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let mut max_bytes = client_search_budget.min(MAX_AUTO_BODY_RESPONSE_BYTES);
    if let Some(b) = explicit_budget {
        max_bytes = max_bytes.min(b);
    }

    let base_bytes = crate::format::render_compact("search", res).len();
    if base_bytes >= max_bytes {
        return;
    }

    let item_count = res
        .data
        .as_ref()
        .and_then(|d| d.get("items"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if item_count == 0 {
        return;
    }

    let mut attached = 0usize;
    for idx in 0..item_count {
        if attached >= MAX_AUTO_BODY_HITS {
            break;
        }
        let body_opt = {
            let Some(item) = res
                .data
                .as_ref()
                .and_then(|d| d.get("items"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.get(idx))
            else {
                break;
            };
            extract_short_symbol_body(ctx, item)
        };
        let Some(body) = body_opt else {
            continue;
        };

        let inserted = if let Some(obj) = res
            .data
            .as_mut()
            .and_then(|d| d.get_mut("items"))
            .and_then(Value::as_array_mut)
            .and_then(|arr| arr.get_mut(idx))
            .and_then(Value::as_object_mut)
        {
            obj.insert("snippet".to_string(), Value::String(body));
            true
        } else {
            false
        };
        if !inserted {
            continue;
        }

        let new_bytes = crate::format::render_compact("search", res).len();
        if new_bytes <= max_bytes {
            attached += 1;
        } else {
            if let Some(obj) = res
                .data
                .as_mut()
                .and_then(|d| d.get_mut("items"))
                .and_then(Value::as_array_mut)
                .and_then(|arr| arr.get_mut(idx))
                .and_then(Value::as_object_mut)
            {
                obj.remove("snippet");
            }
            break;
        }
    }
}

fn extract_short_symbol_body(ctx: &WorkspaceContext, item: &Value) -> Option<String> {
    if item.get("snippet").is_some() || item.get("body").is_some() {
        return None;
    }
    let kind = item
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(kind.as_str(), "module" | "mod" | "namespace") {
        return None;
    }
    let file = item
        .get("file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let start_line = item.get("line").and_then(Value::as_u64)? as usize;
    let end_line = item.get("endLine").and_then(Value::as_u64)? as usize;
    if start_line == 0 || end_line < start_line {
        return None;
    }
    let span = end_line - start_line + 1;
    if span > MAX_AUTO_BODY_SPAN_LINES {
        return None;
    }

    let handle_or_id = item
        .get("handle")
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let full_path = split_known_alias(&ctx.units, handle_or_id)
        .map(|(unit, _)| unit.root_dir.join(file))
        .filter(|p| p.is_file())
        .or_else(|| resolve_target_path(&ctx.units, &ctx.anchor.root, file))?;
    if !is_path_within(&ctx.anchor.root, &full_path) || !full_path.is_file() {
        return None;
    }

    let text = read_cached_text_file(&full_path, &ctx.anchor.root).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    if start_line > lines.len() {
        return None;
    }
    let actual_end = end_line.min(lines.len());
    if actual_end < start_line || actual_end - start_line + 1 > MAX_AUTO_BODY_SPAN_LINES {
        return None;
    }

    let mut out = String::new();
    for ln in start_line..=actual_end {
        if ln > start_line {
            out.push('\n');
        }
        out.push_str(&format!("{ln}: {}", lines[ln - 1]));
    }
    (!out.trim().is_empty()).then_some(out)
}

pub(super) async fn enrich_symbol_search_snippets(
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

fn clip_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        text.to_string()
    } else {
        let mut out = lines[..max_lines].join("\n");
        out.push_str(&format!("\n... (+{} lines)", lines.len() - max_lines));
        out
    }
}
