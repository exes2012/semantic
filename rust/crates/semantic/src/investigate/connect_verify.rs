use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Value};

use crate::hub::WorkspaceContext;
use crate::types::{AgentResult, AgentResultExt};

use super::graph::{ConnectGraph, EdgeId, EdgeKind, GraphNode, NodeKind};

const MAX_VERIFY_CALL_EDGES: usize = 12;
const VERIFY_EDGE_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Default)]
pub(super) struct VerifySummary {
    pub proven_edges: HashSet<EdgeId>,
    pub dropped_edges: HashSet<EdgeId>,
    pub unavailable_count: usize,
    pub unavailable_reason: Option<String>,
}

enum EdgeVerifyOutcome {
    Proven,
    Dropped,
    Unavailable(String),
}

async fn verify_one_edge(
    ctx: &WorkspaceContext,
    graph: &ConnectGraph,
    eid: Option<EdgeId>,
) -> Option<(EdgeId, EdgeVerifyOutcome)> {
    let eid = eid?;
    let edge = &graph.edges[eid as usize];
    let callee_target = format_callers_target(&graph.nodes[edge.dst as usize]);
    let fut = Box::pin(ctx.read_single_for_slice(json!({
        "target": callee_target,
        "view": "callers",
        "limit": 200,
    })));
    let outcome = match tokio::time::timeout(VERIFY_EDGE_TIMEOUT, fut).await {
        Err(_) => EdgeVerifyOutcome::Unavailable("timeout (8s)".to_string()),
        Ok(res) => classify_callers_response(graph, eid, &res),
    };
    Some((eid, outcome))
}

/// Verifies up to `MAX_VERIFY_CALL_EDGES` Call edges concurrently via the workspace's `callers` view.
pub(super) async fn verify_call_edges(
    ctx: &WorkspaceContext,
    graph: &ConnectGraph,
    participating_edges: &[EdgeId],
) -> VerifySummary {
    let mut call_edges: Vec<EdgeId> = participating_edges
        .iter()
        .copied()
        .filter(|&eid| {
            let edge = &graph.edges[eid as usize];
            edge.kind == EdgeKind::Call
                && matches!(graph.nodes[edge.dst as usize].kind, NodeKind::Def(_))
        })
        .collect();
    call_edges.truncate(MAX_VERIFY_CALL_EDGES);

    if call_edges.is_empty() {
        return VerifySummary::default();
    }

    let results = tokio::join!(
        verify_one_edge(ctx, graph, call_edges.first().copied()),
        verify_one_edge(ctx, graph, call_edges.get(1).copied()),
        verify_one_edge(ctx, graph, call_edges.get(2).copied()),
        verify_one_edge(ctx, graph, call_edges.get(3).copied()),
        verify_one_edge(ctx, graph, call_edges.get(4).copied()),
        verify_one_edge(ctx, graph, call_edges.get(5).copied()),
        verify_one_edge(ctx, graph, call_edges.get(6).copied()),
        verify_one_edge(ctx, graph, call_edges.get(7).copied()),
        verify_one_edge(ctx, graph, call_edges.get(8).copied()),
        verify_one_edge(ctx, graph, call_edges.get(9).copied()),
        verify_one_edge(ctx, graph, call_edges.get(10).copied()),
        verify_one_edge(ctx, graph, call_edges.get(11).copied()),
    );

    let outcomes = [
        results.0, results.1, results.2, results.3, results.4, results.5, results.6, results.7,
        results.8, results.9, results.10, results.11,
    ];

    let mut summary = VerifySummary::default();
    for (eid, outcome) in outcomes.into_iter().flatten() {
        match outcome {
            EdgeVerifyOutcome::Proven => {
                summary.proven_edges.insert(eid);
            }
            EdgeVerifyOutcome::Dropped => {
                summary.dropped_edges.insert(eid);
            }
            EdgeVerifyOutcome::Unavailable(reason) => {
                summary.unavailable_count += 1;
                if summary.unavailable_reason.is_none() {
                    summary.unavailable_reason = Some(reason);
                }
            }
        }
    }
    summary
}

fn format_callers_target(callee: &GraphNode) -> String {
    if callee.file.ends_with(".cs") {
        let sym = if callee.display_name.contains("::") {
            callee.display_name.replace("::", ".")
        } else {
            callee.name.clone()
        };
        return format!("{}::{sym}", callee.file);
    }
    if callee.file.ends_with(".rs") {
        if callee.kind_label == "Method" && callee.display_name.contains("::") {
            return format!("{}::{}", callee.file, callee.display_name);
        }
        return format!("{}::{}", callee.file, callee.name);
    }
    callee.display_name.clone()
}

fn classify_callers_response(
    graph: &ConnectGraph,
    eid: EdgeId,
    res: &AgentResult,
) -> EdgeVerifyOutcome {
    if res.is_error() {
        return EdgeVerifyOutcome::Unavailable(res.summary.clone());
    }
    let Some(data) = res.data.as_ref() else {
        return EdgeVerifyOutcome::Unavailable("empty backend response".to_string());
    };
    let Some(items) = data.get("items").and_then(Value::as_array) else {
        return EdgeVerifyOutcome::Unavailable("backend response missing callers items".to_string());
    };

    let edge = &graph.edges[eid as usize];
    let caller = &graph.nodes[edge.src as usize];

    if items
        .iter()
        .any(|item| caller_matches_item(caller, edge.site_line, item))
    {
        return EdgeVerifyOutcome::Proven;
    }

    if data.get("truncated").and_then(Value::as_bool) == Some(true) {
        return EdgeVerifyOutcome::Unavailable("callers list truncated at 200".to_string());
    }

    EdgeVerifyOutcome::Dropped
}

fn caller_matches_item(caller: &GraphNode, site_line: usize, item: &Value) -> bool {
    let item_file = item
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .replace('\\', "/");

    let file_ok = if item_file.is_empty() {
        false
    } else {
        let cf = caller.file.to_ascii_lowercase();
        let inf = item_file.to_ascii_lowercase();
        cf == inf || cf.ends_with(&format!("/{inf}")) || inf.ends_with(&format!("/{cf}"))
    };
    if !file_ok {
        return false;
    }

    if let Some(line) = item.get("line").and_then(Value::as_u64).map(|n| n as usize) {
        if line >= caller.line.saturating_sub(2) && line <= caller.end_line.saturating_add(2) {
            return true;
        }
    }

    if let Some(sites) = item.get("callSites").and_then(Value::as_array) {
        for cs in sites {
            if let Some(cl) = cs.get("line").and_then(Value::as_u64).map(|n| n as usize) {
                if (cl >= caller.line && cl <= caller.end_line)
                    || cl.abs_diff(site_line) <= 2
                {
                    return true;
                }
            }
        }
    }

    if let Some(calls) = item.get("calls").and_then(Value::as_array) {
        for c in calls {
            if let Some(s) = c.as_str() {
                if let Some((ln_str, _)) = s.split_once(':') {
                    if let Ok(cl) = ln_str.trim().parse::<usize>() {
                        if cl.abs_diff(site_line) <= 2 {
                            return true;
                        }
                    }
                }
            }
        }
    }

    let item_name = item
        .get("name")
        .or_else(|| item.get("containingSymbol"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !item_name.is_empty() {
        let base_name = item_name.split('(').next().unwrap_or(item_name).trim();
        if base_name == caller.name
            || base_name == caller.display_name
            || base_name.ends_with(&format!("::{}", caller.name))
            || base_name.ends_with(&format!(".{}", caller.name))
        {
            return true;
        }
    }

    false
}
