use std::collections::HashSet;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::task::JoinSet;

use crate::hub::WorkspaceContext;
use crate::types::{AgentResult, AgentResultExt};

const DEFAULT_SLICE_BUDGET: usize = 8_500;
const MAX_SLICE_TARGETS: usize = 6;
const DEFAULT_SLICE_LIMIT: usize = 80;
const DEFAULT_SLICE_MAX_LINES: usize = 25;
const DEFAULT_SLICE_CTX_LINES: usize = 2;

/// Semantic program slicer for `context(targets=[...])` / `context(target=...)`.
/// Works uniformly across C# (Roslyn), Rust (`rust-analyzer`), and TypeScript/Angular (TS LSP) by orchestrating
/// parallel bounded semantic `read` views per target within a shared character budget.
pub async fn slice_context(ctx: &Arc<WorkspaceContext>, params: &Value) -> AgentResult {
    let raw_targets = extract_slice_targets(params);
    if raw_targets.is_empty() {
        return AgentResult::error(
            "context(targets=[...]) requires at least one symbol or file target.",
        );
    }

    // Deduplicate targets while preserving order and capping fanout.
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for t in raw_targets {
        let key = t.to_ascii_lowercase();
        if seen.insert(key) {
            targets.push(t);
            if targets.len() >= MAX_SLICE_TARGETS {
                break;
            }
        }
    }

    let task_label = params
        .get("task")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let total_budget = params
        .get("budget")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1_500, 30_000))
        .unwrap_or(DEFAULT_SLICE_BUDGET);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 50))
        .unwrap_or(DEFAULT_SLICE_LIMIT);
    let max_lines = params
        .get("maxLines")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(8, 120))
        .unwrap_or(DEFAULT_SLICE_MAX_LINES);
    let ctx_lines = params
        .get("contextLines")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 8))
        .unwrap_or(DEFAULT_SLICE_CTX_LINES);
    let depth = params
        .get("depth")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 3));
    let explicit_sections = parse_include_sections(params);

    let per_target_budget = (total_budget / targets.len().max(1)).clamp(1_200, 6_000);
    let def_budget = (per_target_budget * 40 / 100).clamp(700, 2_800);
    let graph_budget = per_target_budget.saturating_sub(def_budget).clamp(700, 3_800);

    let mut set: JoinSet<(usize, Value)> = JoinSet::new();
    for (idx, target) in targets.iter().cloned().enumerate() {
        let ctx_clone = Arc::clone(ctx);
        let sections = explicit_sections.clone();
        set.spawn(async move {
            let entry = slice_single_target(
                &ctx_clone,
                &target,
                &sections,
                def_budget,
                graph_budget,
                limit,
                max_lines,
                ctx_lines,
                depth,
            )
            .await;
            (idx, entry)
        });
    }

    let mut ordered: Vec<(usize, Value)> = Vec::with_capacity(targets.len());
    while let Some(joined) = set.join_next().await {
        if let Ok(pair) = joined {
            ordered.push(pair);
        }
    }
    ordered.sort_by_key(|(idx, _)| *idx);

    // Enforce shared character budget across targets and deduplicate repeated graph hits.
    let mut final_entries = Vec::with_capacity(ordered.len());
    let mut used_chars = 0usize;
    let mut truncated = false;
    let mut emitted_sites: HashSet<(String, u64)> = HashSet::new();
    let mut ok_count = 0usize;

    for (_, mut entry) in ordered {
        dedup_entry_sites(&mut entry, &mut emitted_sites);
        let entry_ok = entry
            .get("definition")
            .and_then(|d| d.get("status"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.eq_ignore_ascii_case("error"));
        if entry_ok {
            ok_count += 1;
        }
        let approx = approx_slice_entry_chars(&entry);
        if !final_entries.is_empty() && used_chars + approx > total_budget {
            truncated = true;
            let target_name = entry
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string();
            final_entries.push(json!({
                "target": target_name,
                "budgetSkipped": true
            }));
            continue;
        }
        used_chars += approx;
        final_entries.push(entry);
    }

    let summary = match task_label {
        Some(ref t) => format!(
            "Semantic slice for '{}' ({ok_count}/{} target(s)).",
            clip(t, 60),
            targets.len()
        ),
        None => format!("Semantic slice ({ok_count}/{} target(s)).", targets.len()),
    };

    let mut data = json!({
        "slice": true,
        "budget": total_budget,
        "truncated": truncated,
        "targets": final_entries,
    });
    if let Some(t) = task_label {
        data["task"] = json!(t);
    }

    if ok_count == 0 {
        AgentResult {
            status: "error".to_string(),
            summary,
            data: Some(data),
            version: None,
            artifact: None,
            next: None,
            degraded: false,
        }
    } else {
        AgentResult::ok(summary, data)
    }
}

#[allow(clippy::too_many_arguments)]
async fn slice_single_target(
    ctx: &Arc<WorkspaceContext>,
    target: &str,
    explicit_sections: &[String],
    def_budget: usize,
    graph_budget: usize,
    limit: usize,
    max_lines: usize,
    ctx_lines: usize,
    depth: Option<usize>,
) -> Value {
    let want_def = explicit_sections.is_empty()
        || explicit_sections
            .iter()
            .any(|s| matches!(s.as_str(), "body" | "definition" | "signature"));

    let def_view = if explicit_sections.iter().any(|s| s == "signature")
        && !explicit_sections.iter().any(|s| s == "body" || s == "definition")
    {
        "signature"
    } else {
        "body"
    };

    let def_res = if want_def {
        Some(
            ctx.read_single_for_slice(json!({
                "target": target,
                "view": def_view,
                "budget": def_budget,
            }))
            .await,
        )
    } else {
        None
    };

    // Infer symbol kind from definition payload so `include="auto"` picks the highest-signal graph edges!
    let inferred_kind = def_res
        .as_ref()
        .map(infer_symbol_nature)
        .unwrap_or(SymbolNature::Unknown);

    // Use the resolved handle if available so follow-up graph reads skip ambiguous re-resolution!
    let resolved_handle = def_res
        .as_ref()
        .and_then(|r| r.data.as_ref())
        .and_then(|d| {
            d.get("handle")
                .or_else(|| d.get("id"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or(target)
        .to_string();

    let graph_views: Vec<&str> = if !explicit_sections.is_empty() {
        explicit_sections
            .iter()
            .filter_map(|s| match s.as_str() {
                "implementations" | "impls" => Some("implementations"),
                "callers" => Some("callers"),
                "callees" => Some("callees"),
                "references" | "refs" => Some("references"),
                _ => None,
            })
            .collect()
    } else if def_res.as_ref().is_some_and(AgentResultExt::is_error) {
        Vec::new()
    } else {
        match inferred_kind {
            SymbolNature::TraitOrInterface => vec!["implementations"],
            SymbolNature::Callable => vec!["callers", "callees"],
            SymbolNature::Type => vec!["references"],
            SymbolNature::Unknown => vec!["references"],
        }
    };

    let mut entry = json!({
        "target": target,
        "kind": inferred_kind.as_str(),
    });
    if let Some(ref def) = def_res {
        entry["definition"] = pack_subresult(def);
        // Angular superpower: when slicing a `.component.ts`, automatically attach its paired `.component.html` template!
        if let Some(tpl_rel) = def
            .data
            .as_ref()
            .and_then(|d| d.get("pairedTemplate"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let tpl_target = match resolved_handle.split_once("::ts:") {
                Some((alias, _)) => format!("{alias}::{tpl_rel}"),
                None => tpl_rel.to_string(),
            };
            let tpl_res = ctx
                .read_single_for_slice(json!({
                    "target": tpl_target,
                    "view": "range",
                    "startLine": 1,
                    "endLine": 120,
                    "budget": 2_500,
                }))
                .await;
            if !tpl_res.is_error() {
                entry["pairedTemplate"] = pack_subresult(&tpl_res);
            }
        }
    }

    if !graph_views.is_empty() {
        let per_graph_budget = (graph_budget / graph_views.len().max(1)).clamp(500, 3_500);
        let mut gset: JoinSet<(&'static str, AgentResult)> = JoinSet::new();
        for view in graph_views {
            let view_static: &'static str = match view {
                "implementations" => "implementations",
                "callers" => "callers",
                "callees" => "callees",
                _ => "references",
            };
            let mut req = json!({
                "target": resolved_handle,
                "view": view_static,
                "limit": limit,
                "budget": per_graph_budget,
            });
            match view_static {
                "implementations" => {
                    req["include"] = json!("body");
                    req["maxLines"] = json!(max_lines);
                }
                "callers" | "references" => {
                    req["include"] = json!("context");
                    req["contextLines"] = json!(ctx_lines);
                }
                "callees" => {}
                _ => {}
            }
            if let Some(d) = depth {
                req["depth"] = json!(d);
            }
            let ctx_g = Arc::clone(ctx);
            gset.spawn(async move {
                let res = ctx_g.read_single_for_slice(req).await;
                (view_static, res)
            });
        }
        while let Some(Ok((view_name, res))) = gset.join_next().await {
            entry[view_name] = pack_subresult(&res);
        }
    }

    entry
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SymbolNature {
    TraitOrInterface,
    Callable,
    Type,
    Unknown,
}

impl SymbolNature {
    fn as_str(self) -> &'static str {
        match self {
            Self::TraitOrInterface => "interface/trait",
            Self::Callable => "callable",
            Self::Type => "type",
            Self::Unknown => "symbol",
        }
    }
}

fn infer_symbol_nature(res: &AgentResult) -> SymbolNature {
    let Some(data) = res.data.as_ref() else {
        return SymbolNature::Unknown;
    };
    if let Some(kind) = data.get("kind").and_then(Value::as_str) {
        let k = kind.to_ascii_lowercase();
        if k.contains("trait") || k.contains("interface") {
            return SymbolNature::TraitOrInterface;
        }
        if k.contains("fn") || k.contains("func") || k.contains("method") || k.contains("ctor") {
            return SymbolNature::Callable;
        }
        if k.contains("struct") || k.contains("class") || k.contains("enum") || k.contains("record") {
            return SymbolNature::Type;
        }
    }
    let text = data
        .get("signature")
        .or_else(|| data.get("content"))
        .or_else(|| data.get("body"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let head: String = text.lines().take(6).collect::<Vec<_>>().join(" ");
    if head.contains("trait ") || head.contains("interface ") {
        return SymbolNature::TraitOrInterface;
    }
    if head.contains("fn ") {
        return SymbolNature::Callable;
    }
    if head.contains("struct ")
        || head.contains("enum ")
        || head.contains("class ")
        || head.contains("record ")
    {
        return SymbolNature::Type;
    }
    if head.contains('(') && !head.contains("record ") {
        return SymbolNature::Callable;
    }
    SymbolNature::Unknown
}

fn pack_subresult(res: &AgentResult) -> Value {
    json!({
        "status": res.status,
        "summary": res.summary,
        "data": res.data,
    })
}

fn dedup_entry_sites(entry: &mut Value, emitted: &mut HashSet<(String, u64)>) {
    for section in ["implementations", "callers", "references"] {
        let Some(items) = entry
            .get_mut(section)
            .and_then(|s| s.get_mut("data"))
            .and_then(|d| d.get_mut("items"))
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        for item in items.iter_mut() {
            let file = item
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(0);
            if file.is_empty() || line == 0 {
                continue;
            }
            if !emitted.insert((file, line)) {
                if let Value::Object(ref mut map) = item {
                    map.remove("body");
                    map.remove("context");
                }
            }
        }
    }
}

fn approx_slice_entry_chars(entry: &Value) -> usize {
    let mut total = 120usize;
    for key in ["definition", "implementations", "callers", "callees", "references"] {
        if let Some(sec) = entry.get(key).and_then(|v| v.get("data")) {
            if let Some(s) = sec
                .get("content")
                .or_else(|| sec.get("body"))
                .and_then(Value::as_str)
            {
                total += s.len();
            }
            if let Some(items) = sec.get("items").and_then(Value::as_array) {
                for it in items {
                    total += 80;
                    if let Some(b) = it.get("body").and_then(Value::as_str) {
                        total += b.len();
                    }
                    if let Some(c) = it.get("context").and_then(Value::as_str) {
                        total += c.len();
                    }
                }
            }
        }
    }
    total
}

pub fn has_slice_targets(params: &Value) -> bool {
    params.get("targets").is_some_and(|v| {
        v.as_array()
            .is_some_and(|a| a.iter().any(|x| x.as_str().is_some_and(|s| !s.trim().is_empty())))
    }) || params
        .get("target")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn extract_slice_targets(params: &Value) -> Vec<String> {
    if let Some(arr) = params.get("targets").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
    }
    if let Some(single) = params.get("target").and_then(Value::as_str) {
        let t = single.trim();
        if !t.is_empty() {
            return vec![t.to_string()];
        }
    }
    Vec::new()
}

fn parse_include_sections(params: &Value) -> Vec<String> {
    let raw = params
        .get("include")
        .or_else(|| params.get("arguments").and_then(|a| a.get("include")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return Vec::new();
    }
    raw.split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}
