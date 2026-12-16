use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use crate::hub::WorkspaceContext;
use crate::types::AgentResult;

use super::artifact::{
    extract_source_window, store_investigation_artifact, CandidateRecord, EvidenceRecord,
    ResolvedTargetRecord,
};
use super::connect_summary::{
    append_extra_evidence, build_connect_extras, collect_connect_index_data, render_connect_text,
    ConnectExtras, SummaryRequest,
};
use super::connect_verify::{verify_call_edges, VerifySummary};
use super::graph::{
    ConnectGraph, EdgeConfidence, EdgeId, EdgeKind, GraphNode, NodeId, NodeKind,
};
use super::resolve::{param_bool, param_str, param_usize, DEFAULT_BUDGET, MAX_BUDGET, MIN_BUDGET};
use super::steiner::SteinerResult;
use super::views::LoadedWorkspaceGraph;

const DEFAULT_DEPTH: usize = 4;
const MAX_DEPTH: usize = 8;

#[derive(Debug)]
pub(super) struct ConnectParams {
    pub(super) targets: Vec<String>,
    pub(super) depth: usize,
    pub(super) verify: bool,
    pub(super) include_summary: bool,
    pub(super) exclude_tests: bool,
    pub(super) budget: usize,
}

pub(super) struct RenderedTreeLine {
    pub(super) text: String,
    pub(super) is_edge: bool,
}

pub(super) struct BuiltOutput {
    pub(super) rendered_lines: Vec<RenderedTreeLine>,
    pub(super) evidence: Vec<EvidenceRecord>,
    pub(super) total_edges: usize,
    pub(super) same_node_only: bool,
    pub(super) confidence_counts: ConfidenceCounts,
    pub(super) unreachable_targets: Vec<String>,
    pub(super) tree_nodes: Vec<NodeId>,
    pub(super) tree_config_locs: HashSet<(String, usize)>,
}

#[derive(Default)]
pub(super) struct ConfidenceCounts {
    proven: usize,
    syntactic: usize,
    heuristic: usize,
    weak: usize,
    ambiguous: BTreeMap<u32, usize>,
}

impl ConfidenceCounts {
    fn record(&mut self, conf: EdgeConfidence) {
        match conf {
            EdgeConfidence::Proven => self.proven += 1,
            EdgeConfidence::Syntactic => self.syntactic += 1,
            EdgeConfidence::Heuristic => self.heuristic += 1,
            EdgeConfidence::Weak => self.weak += 1,
            EdgeConfidence::Ambiguous(k) => {
                *self.ambiguous.entry(k).or_insert(0) += 1;
            }
        }
    }

    pub(super) fn summary(&self, total_edges: usize, same_node_only: bool, depth: usize) -> String {
        if total_edges == 0 {
            if same_node_only {
                return "0 hops, same node".to_string();
            }
            return format!("0 paths within depth {depth}");
        }
        let hop_word = if total_edges == 1 { "hop" } else { "hops" };
        let mut parts: Vec<String> = Vec::new();
        let kinds_present = usize::from(self.proven > 0)
            + usize::from(self.syntactic > 0)
            + usize::from(self.heuristic > 0)
            + usize::from(self.weak > 0)
            + self.ambiguous.len();

        if kinds_present == 1 {
            if self.proven > 0 {
                parts.push("all PROVEN".to_string());
            } else if self.syntactic > 0 {
                parts.push("all SYNTACTIC".to_string());
            } else if self.heuristic > 0 {
                parts.push("all HEURISTIC".to_string());
            } else if self.weak > 0 {
                parts.push("all WEAK".to_string());
            } else if let Some((&k, _)) = self.ambiguous.iter().next() {
                parts.push(format!("all AMBIGUOUS({k})"));
            }
        } else {
            if self.proven > 0 {
                parts.push(format!("{} PROVEN", self.proven));
            }
            if self.syntactic > 0 {
                parts.push(format!("{} SYNTACTIC", self.syntactic));
            }
            for (&k, &cnt) in &self.ambiguous {
                parts.push(format!("{cnt} AMBIGUOUS({k})"));
            }
            if self.heuristic > 0 {
                parts.push(format!("{} HEURISTIC", self.heuristic));
            }
            if self.weak > 0 {
                parts.push(format!("{} WEAK", self.weak));
            }
        }

        format!("{total_edges} {hop_word}, {}", parts.join(", "))
    }
}

/// Executes `read(view="connect", ...)` end-to-end against the hub's cached workspace fact index.
pub(super) async fn run_connect(params: &Value, ctx: &WorkspaceContext) -> AgentResult {
    let parsed = match parse_connect_params(params) {
        Ok(p) => p,
        Err(msg) => return AgentResult::error(msg),
    };

    let started = Instant::now();
    let LoadedWorkspaceGraph {
        graph,
        stats,
        timings,
    } = match super::views::load_workspace_graph(&ctx.anchor().root).await {
        Ok(loaded) => loaded,
        Err(msg) => return AgentResult::error(msg),
    };

    let mut resolved_records: Vec<ResolvedTargetRecord> = Vec::with_capacity(parsed.targets.len());
    let mut resolved_targets: Vec<(String, Vec<NodeId>)> = Vec::new();
    let mut unresolved_targets: Vec<String> = Vec::new();

    for raw_target in &parsed.targets {
        let cands = graph.resolve_target(raw_target, parsed.exclude_tests);
        if cands.is_empty() {
            unresolved_targets.push(raw_target.clone());
            resolved_records.push(ResolvedTargetRecord {
                target: raw_target.clone(),
                resolved: false,
                candidates: Vec::new(),
            });
        } else {
            let cand_records = cands
                .iter()
                .map(|&nid| {
                    let n = &graph.nodes[nid as usize];
                    CandidateRecord {
                        label: n.display_name.clone(),
                        kind: n.kind_label.to_string(),
                        file: n.file.clone(),
                        line: n.line,
                    }
                })
                .collect();
            resolved_records.push(ResolvedTargetRecord {
                target: raw_target.clone(),
                resolved: true,
                candidates: cand_records,
            });
            resolved_targets.push((raw_target.clone(), cands));
        }
    }

    let terminal_sets: Vec<Vec<NodeId>> = resolved_targets
        .iter()
        .map(|(_, cands)| cands.clone())
        .collect();

    let mut steiner = if resolved_targets.len() >= 2 {
        graph.compute_steiner_tree(
            &terminal_sets,
            parsed.depth,
            parsed.exclude_tests,
            &HashSet::new(),
        )
    } else {
        SteinerResult::default()
    };

    let mut verify_summary = VerifySummary::default();
    if parsed.verify && !steiner.participating_edges.is_empty() {
        verify_summary =
            verify_call_edges(ctx, &graph, &steiner.participating_edges).await;
        if !verify_summary.dropped_edges.is_empty() {
            steiner = graph.compute_steiner_tree(
                &terminal_sets,
                parsed.depth,
                parsed.exclude_tests,
                &verify_summary.dropped_edges,
            );
        }
    }

    let mut built = build_tree_and_evidence(
        &ctx.anchor().root,
        &graph,
        &resolved_targets,
        &steiner,
        &verify_summary.proven_edges,
        parsed.exclude_tests,
    );

    let summary_requests = if parsed.include_summary {
        build_summary_requests(&graph, &resolved_targets, &built.tree_nodes)
    } else {
        Vec::new()
    };
    let raw_targets_clone = parsed.targets.clone();
    let tree_cfg_locs = built.tree_config_locs.clone();
    let exclude_tests = parsed.exclude_tests;
    let graph_gen = graph.generation;
    let index_data = match super::views::inspect_cached_index(&ctx.anchor().root, move |index| {
        collect_connect_index_data(
            index,
            graph_gen,
            &summary_requests,
            &raw_targets_clone,
            &tree_cfg_locs,
        )
    })
    .await
    {
        Ok(data) => data,
        Err(msg) => return AgentResult::error(msg),
    };
    let extras = if index_data.inputs.is_empty() {
        ConnectExtras {
            summaries: Vec::new(),
            config_hits: index_data.config_hits,
        }
    } else {
        let root_clone = ctx.anchor().root.clone();
        match tokio::task::spawn_blocking(move || {
            build_connect_extras(&root_clone, index_data, exclude_tests)
        })
        .await
        {
            Ok(ex) => ex,
            Err(err) => return AgentResult::error(format!("Connect summary AST worker failed: {err}")),
        }
    };
    let mut extra_snippets = HashMap::new();
    let config_lines = append_extra_evidence(
        &ctx.anchor().root,
        &extras,
        &mut built.evidence,
        &mut extra_snippets,
    );

    let artifact_res = store_investigation_artifact(
        "connect",
        parsed.targets.clone(),
        resolved_records,
        std::mem::take(&mut built.evidence),
    );
    let (artifact_handle, artifact_err) = match artifact_res {
        Ok(h) => (Some(h), None),
        Err(e) => {
            eprintln!("[investigate] {e}");
            (None, Some(e))
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (rendered, budget_truncated) = render_connect_text(
        &parsed,
        &built,
        &extras.summaries,
        &config_lines,
        &unresolved_targets,
        &verify_summary,
        &stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    );

    let header_summary = format!("connect ({} target(s))", parsed.targets.len());

    let mut res = AgentResult::ok(
        header_summary,
        json!({
            "investigation": true,
            "view": "connect",
            "targets": parsed.targets,
            "depth": parsed.depth,
            "verify": parsed.verify,
            "include": if parsed.include_summary { "summary" } else { "tree" },
            "excludeTests": parsed.exclude_tests,
            "edges": built.total_edges,
            "truncated": budget_truncated,
            "artifact": artifact_handle,
            "timings": {
                "indexMs": timings.index_ms,
                "graphBuildMs": timings.graph_build_ms,
                "graphCached": timings.graph_cached,
                "totalMs": elapsed_ms,
            },
            "content": rendered,
        }),
    );
    res.artifact = artifact_handle;
    res
}

fn push_summary_node(
    graph: &ConnectGraph,
    nid: NodeId,
    is_terminal: bool,
    seen: &mut HashSet<NodeId>,
    out: &mut Vec<SummaryRequest>,
) {
    let node = &graph.nodes[nid as usize];
    if !matches!(node.kind_label, "Fn" | "Method" | "Property") {
        return;
    }
    let NodeKind::Def(def_id) = node.kind else {
        return;
    };
    if !seen.insert(nid) {
        return;
    }
    out.push(SummaryRequest {
        is_terminal,
        def_id,
        file: node.file.clone(),
        line: node.line,
        qualified: node.display_name.clone(),
    });
}

fn build_summary_requests(
    graph: &ConnectGraph,
    resolved_targets: &[(String, Vec<NodeId>)],
    tree_nodes: &[NodeId],
) -> Vec<SummaryRequest> {
    let participating: HashSet<NodeId> = tree_nodes.iter().copied().collect();
    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut out = Vec::new();

    for (_, cands) in resolved_targets {
        let in_tree: Vec<NodeId> = cands
            .iter()
            .copied()
            .filter(|nid| participating.contains(nid))
            .collect();
        if !in_tree.is_empty() {
            for nid in in_tree {
                push_summary_node(graph, nid, true, &mut seen, &mut out);
            }
        } else {
            for &nid in cands.iter().take(4) {
                push_summary_node(graph, nid, true, &mut seen, &mut out);
            }
        }
    }

    for &nid in tree_nodes {
        push_summary_node(graph, nid, false, &mut seen, &mut out);
    }

    out
}

fn parse_connect_params(params: &Value) -> Result<ConnectParams, String> {
    let raw_targets = params
        .get("targets")
        .or_else(|| params.get("arguments").and_then(|a| a.get("targets")))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "view='connect' requires `targets` array with 2 to 8 items.".to_string()
        })?;

    let mut targets = Vec::with_capacity(raw_targets.len());
    for item in raw_targets {
        let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("view='connect' `targets` entries must be non-empty strings.".to_string());
        };
        targets.push(s.to_string());
    }

    if !(2..=8).contains(&targets.len()) {
        return Err(format!(
            "view='connect' requires 2 to 8 targets (got {}).",
            targets.len()
        ));
    }

    let depth = param_usize(params, "depth")
        .unwrap_or(DEFAULT_DEPTH)
        .clamp(1, MAX_DEPTH);
    let verify = param_bool(params, "verify").unwrap_or(false);
    let include_summary = match param_str(params, "include")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("summary") => true,
        Some("tree") => false,
        Some(other) => {
            return Err(format!(
                "view='connect' invalid include='{other}' (expected 'summary' or 'tree')."
            ));
        }
    };
    let exclude_tests = param_bool(params, "excludeTests").unwrap_or(true);
    let budget = param_usize(params, "budget")
        .unwrap_or(DEFAULT_BUDGET)
        .clamp(MIN_BUDGET, MAX_BUDGET);

    Ok(ConnectParams {
        targets,
        depth,
        verify,
        include_summary,
        exclude_tests,
        budget,
    })
}

fn build_tree_and_evidence(
    root: &Path,
    graph: &ConnectGraph,
    resolved_targets: &[(String, Vec<NodeId>)],
    steiner: &SteinerResult,
    proven_edges: &HashSet<EdgeId>,
    exclude_tests: bool,
) -> BuiltOutput {
    let mut tree_adj: HashMap<NodeId, Vec<(EdgeId, NodeId, bool)>> = HashMap::new();
    for &eid in &steiner.participating_edges {
        let edge = &graph.edges[eid as usize];
        tree_adj
            .entry(edge.src)
            .or_default()
            .push((eid, edge.dst, false));
        tree_adj
            .entry(edge.dst)
            .or_default()
            .push((eid, edge.src, true));
    }
    for neighbors in tree_adj.values_mut() {
        neighbors.sort_by(|(e1, n1, _), (e2, n2, _)| {
            let edge1 = &graph.edges[*e1 as usize];
            let edge2 = &graph.edges[*e2 as usize];
            edge1
                .site_file
                .cmp(&edge2.site_file)
                .then_with(|| edge1.site_line.cmp(&edge2.site_line))
                .then_with(|| n1.cmp(n2))
                .then_with(|| e1.cmp(e2))
        });
    }

    let mut rendered_lines: Vec<RenderedTreeLine> = Vec::new();
    let mut evidence: Vec<EvidenceRecord> = Vec::new();
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut confidence_counts = ConfidenceCounts::default();
    let mut unreachable_targets: Vec<String> = Vec::new();
    let mut used_edges: HashSet<EdgeId> = HashSet::new();
    let mut labeled_shared_deps: HashSet<NodeId> = HashSet::new();
    let mut total_edges = 0usize;
    let mut same_node_only = false;
    let mut tree_nodes: Vec<NodeId> = Vec::new();
    let mut tree_config_locs: HashSet<(String, usize)> = HashSet::new();

    for comp in &steiner.components {
        if comp.len() < 2 {
            if resolved_targets.len() >= 2 {
                for &ti in comp {
                    unreachable_targets.push(resolved_targets[ti].0.clone());
                }
            }
            continue;
        }

        let Some(root_node) = super::steiner::pick_component_root(
            graph,
            comp,
            steiner,
            resolved_targets,
            &tree_adj,
        ) else {
            continue;
        };

        let is_terminal = comp.iter().any(|&ti| {
            resolved_targets
                .get(ti)
                .is_some_and(|(_, cands)| cands.contains(&root_node))
        });
        let rnode = &graph.nodes[root_node as usize];
        tree_nodes.push(root_node);
        if matches!(rnode.kind, NodeKind::ConfigTok(_)) {
            tree_config_locs.insert((rnode.file.clone(), rnode.line));
        }
        let root_ev_id = format!("E{}", evidence.len() + 1);
        let root_ctx = extract_source_window(root, &rnode.file, rnode.line, 3, &mut snippet_cache);
        evidence.push(EvidenceRecord {
            id: root_ev_id.clone(),
            kind: format!(
                "{}({})",
                if is_terminal { "terminal" } else { "ancestor" },
                rnode.kind_label
            ),
            confidence: if is_terminal { "TERMINAL" } else { "ANCESTOR" }.to_string(),
            label: rnode.display_name.clone(),
            file: rnode.file.clone(),
            line: rnode.line,
            context: root_ctx,
            target_file: None,
            target_line: None,
            target_context: None,
        });
        rendered_lines.push(RenderedTreeLine {
            text: format!(
                "{}  {}  [{root_ev_id}]",
                rnode.display_name,
                format_node_loc(rnode)
            ),
            is_edge: false,
        });

        let has_edges = tree_adj.get(&root_node).is_some_and(|v| !v.is_empty());
        if !has_edges {
            same_node_only = true;
            continue;
        }

        let mut visited_nodes: HashSet<NodeId> = HashSet::new();
        visited_nodes.insert(root_node);
        let mut dfs_ctx = TreeRenderCtx {
            root,
            graph,
            tree_adj: &tree_adj,
            steiner,
            proven_edges,
            exclude_tests,
            used_edges: &mut used_edges,
            visited_nodes: &mut visited_nodes,
            labeled_shared_deps: &mut labeled_shared_deps,
            rendered_lines: &mut rendered_lines,
            evidence: &mut evidence,
            snippet_cache: &mut snippet_cache,
            confidence_counts: &mut confidence_counts,
            total_edges: &mut total_edges,
            tree_nodes: &mut tree_nodes,
            tree_config_locs: &mut tree_config_locs,
        };
        render_dfs(root_node, 1, &mut dfs_ctx);
    }

    BuiltOutput {
        rendered_lines,
        evidence,
        total_edges,
        same_node_only,
        confidence_counts,
        unreachable_targets,
        tree_nodes,
        tree_config_locs,
    }
}

struct TreeRenderCtx<'a> {
    root: &'a Path,
    graph: &'a ConnectGraph,
    tree_adj: &'a HashMap<NodeId, Vec<(EdgeId, NodeId, bool)>>,
    steiner: &'a SteinerResult,
    proven_edges: &'a HashSet<EdgeId>,
    exclude_tests: bool,
    used_edges: &'a mut HashSet<EdgeId>,
    visited_nodes: &'a mut HashSet<NodeId>,
    labeled_shared_deps: &'a mut HashSet<NodeId>,
    rendered_lines: &'a mut Vec<RenderedTreeLine>,
    evidence: &'a mut Vec<EvidenceRecord>,
    snippet_cache: &'a mut HashMap<String, Vec<String>>,
    confidence_counts: &'a mut ConfidenceCounts,
    total_edges: &'a mut usize,
    tree_nodes: &'a mut Vec<NodeId>,
    tree_config_locs: &'a mut HashSet<(String, usize)>,
}

fn render_dfs(curr: NodeId, depth: usize, ctx: &mut TreeRenderCtx<'_>) {
    let Some(all_neighbors) = ctx.tree_adj.get(&curr) else {
        return;
    };
    let children: Vec<(EdgeId, NodeId, bool)> = all_neighbors
        .iter()
        .copied()
        .filter(|(eid, _, _)| !ctx.used_edges.contains(eid))
        .collect();

    let count = children.len();
    for (idx, (eid, child_id, reversed)) in children.into_iter().enumerate() {
        if !ctx.used_edges.insert(eid) {
            continue;
        }
        let edge = &ctx.graph.edges[eid as usize];
        let parent_node = &ctx.graph.nodes[curr as usize];
        let child_node = &ctx.graph.nodes[child_id as usize];
        ctx.tree_nodes.push(child_id);
        if matches!(child_node.kind, NodeKind::ConfigTok(_)) {
            ctx.tree_config_locs
                .insert((child_node.file.clone(), child_node.line));
        }

        let conf = if ctx.steiner.weak_edges.contains(&eid) {
            EdgeConfidence::Weak
        } else if ctx.proven_edges.contains(&eid) {
            EdgeConfidence::Proven
        } else {
            edge.confidence(ctx.exclude_tests)
        };
        ctx.confidence_counts.record(conf);
        *ctx.total_edges += 1;

        let shared_dep_name = if conf == EdgeConfidence::Weak {
            match ctx.steiner.shared_dep_by_edge.get(&eid).copied() {
                Some(dep_id)
                    if (dep_id == child_node.id || (depth == 1 && dep_id == parent_node.id))
                        && ctx.labeled_shared_deps.insert(dep_id) =>
                {
                    Some(ctx.graph.nodes[dep_id as usize].display_name.as_str())
                }
                _ => None,
            }
        } else {
            None
        };

        let ev_id = format!("E{}", ctx.evidence.len() + 1);
        let site_ctx = extract_source_window(
            ctx.root,
            &edge.site_file,
            edge.site_line,
            3,
            ctx.snippet_cache,
        );
        let target_ctx = if child_node.file != edge.site_file || child_node.line != edge.site_line
        {
            extract_source_window(
                ctx.root,
                &child_node.file,
                child_node.line,
                3,
                ctx.snippet_cache,
            )
        } else {
            None
        };

        let verb = edge.kind.verb(reversed);
        let ev_label = match shared_dep_name {
            Some(dep) => format!(
                "{} {} {} (via shared dependency {dep})",
                parent_node.display_name, verb, child_node.display_name
            ),
            None => format!(
                "{} {} {}",
                parent_node.display_name, verb, child_node.display_name
            ),
        };
        ctx.evidence.push(EvidenceRecord {
            id: ev_id.clone(),
            kind: edge.kind.as_str().to_string(),
            confidence: conf.label(),
            label: ev_label,
            file: edge.site_file.clone(),
            line: edge.site_line,
            context: site_ctx,
            target_file: Some(child_node.file.clone()),
            target_line: Some(child_node.line),
            target_context: target_ctx,
        });

        let loc = format_edge_location(edge.kind, edge.site_file.as_str(), edge.site_line, child_node);
        let branch = if idx + 1 < count { '├' } else { '└' };
        let indent = " ".repeat(depth);
        let line_text = match shared_dep_name {
            Some(dep) => format!(
                "{indent}{branch} {verb} {}  {loc}  via shared dependency {dep}  {} [{ev_id}]",
                child_node.display_name,
                conf.label()
            ),
            None => format!(
                "{indent}{branch} {verb} {}  {loc}  {} [{ev_id}]",
                child_node.display_name,
                conf.label()
            ),
        };
        ctx.rendered_lines.push(RenderedTreeLine {
            text: line_text,
            is_edge: true,
        });

        if ctx.visited_nodes.insert(child_id) {
            render_dfs(child_id, depth + 1, ctx);
        }
    }
}

fn format_node_loc(node: &GraphNode) -> String {
    if matches!(node.kind, NodeKind::Def(_)) {
        format!("{}:{}-{}", node.file, node.line, node.end_line)
    } else {
        format!("{}:{}", node.file, node.line)
    }
}

fn format_edge_location(
    kind: EdgeKind,
    site_file: &str,
    site_line: usize,
    child: &GraphNode,
) -> String {
    let child_loc = format_node_loc(child);
    if kind == EdgeKind::KeyMatch
        || (child.file == site_file && child.line == site_line && child.end_line == site_line)
    {
        return child_loc;
    }
    if child.file == site_file {
        format!("{child_loc} (@:{site_line})")
    } else {
        format!("{child_loc} (@{site_file}:{site_line})")
    }
}
