use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::routing::split_file_symbol;
use super::artifact::{extract_source_window, EvidenceRecord};
use super::body_summary::BodySummaryFacts;
use super::connect::{BuiltOutput, ConnectParams};
use super::connect_verify::VerifySummary;
use super::graph::parse_string_key_target;
use super::model::{Def, DefId, DefKind, IndexStats, Occ, OccKind};
use super::normalize::{is_trivial_call, shorten_receiver_text};
use super::resolve::format_index_footer;
use super::timeline::collect_body_events;
use super::{is_stop_name, normalize_ident, FactIndex};

const MAX_CALLS_PER_SUMMARY: usize = 8;
const MAX_KEYS_PER_SUMMARY: usize = 8;
const MAX_WRITES_PER_SUMMARY: usize = 8;
pub(super) const MAX_AUTO_CONFIG_HITS: usize = 3;

#[derive(Clone)]
pub(super) struct SummaryRequest {
    pub(super) is_terminal: bool,
    pub(super) def_id: DefId,
    pub(super) file: String,
    pub(super) line: usize,
    pub(super) qualified: String,
}

pub(super) struct BodySummaryBlock {
    pub(super) is_terminal: bool,
    pub(super) file: String,
    pub(super) line: usize,
    pub(super) lines: Vec<String>,
    pub(super) compact_label: String,
}

#[derive(Clone)]
pub(super) struct AutoConfigHit {
    pub(super) target: String,
    pub(super) file: String,
    pub(super) line: usize,
    pub(super) display: String,
}

pub(super) struct ConnectExtras {
    pub(super) summaries: Vec<BodySummaryBlock>,
    pub(super) config_hits: Vec<AutoConfigHit>,
}

pub(super) struct ResolvedSummaryInput {
    pub(super) is_terminal: bool,
    pub(super) def: Def,
    pub(super) occs: Vec<Occ>,
}

pub(super) struct ConnectIndexData {
    pub(super) inputs: Vec<ResolvedSummaryInput>,
    pub(super) config_hits: Vec<AutoConfigHit>,
}

pub(super) fn collect_connect_index_data(
    index: &FactIndex,
    expected_gen: u64,
    requests: &[SummaryRequest],
    raw_targets: &[String],
    tree_config_locs: &HashSet<(String, usize)>,
) -> ConnectIndexData {
    let mut inputs = Vec::with_capacity(requests.len());
    let mut seen_defs: HashSet<DefId> = HashSet::new();

    for req in requests {
        let Some(def) = resolve_summary_def(index, expected_gen, req) else {
            continue;
        };
        if !seen_defs.insert(def.id) {
            continue;
        }
        inputs.push(ResolvedSummaryInput {
            is_terminal: req.is_terminal,
            def: def.clone(),
            occs: index.occurrences_in(def.id).to_vec(),
        });
    }

    let config_hits = collect_auto_config_hits(index, raw_targets, tree_config_locs);
    ConnectIndexData {
        inputs,
        config_hits,
    }
}

pub(super) fn build_connect_extras(
    root: &Path,
    data: ConnectIndexData,
    exclude_tests: bool,
) -> ConnectExtras {
    let mut file_cache: HashMap<String, String> = HashMap::new();
    let mut summaries = Vec::with_capacity(data.inputs.len());
    for input in data.inputs {
        let facts = match collect_body_events(root, &input.def, &mut file_cache) {
            Ok(col) => Some(col.summary),
            Err(err) => {
                eprintln!("[investigate/summary] {err}");
                None
            }
        };
        if let Some(block) = build_body_summary_block(
            &input.def,
            &input.occs,
            facts.as_ref(),
            input.is_terminal,
            exclude_tests,
        ) {
            summaries.push(block);
        }
    }
    ConnectExtras {
        summaries,
        config_hits: data.config_hits,
    }
}

fn resolve_summary_def<'a>(
    index: &'a FactIndex,
    expected_gen: u64,
    req: &SummaryRequest,
) -> Option<&'a Def> {
    if index.generation() == expected_gen {
        if let Some(d) = index.def(req.def_id) {
            return Some(d);
        }
    }
    index
        .defs()
        .iter()
        .find(|d| d.file == req.file && d.line == req.line && d.qualified == req.qualified)
}

pub(super) fn build_body_summary_block(
    def: &Def,
    occs: &[Occ],
    facts: Option<&BodySummaryFacts>,
    is_terminal: bool,
    exclude_tests: bool,
) -> Option<BodySummaryBlock> {
    if def.kind == DefKind::Property && occs.is_empty() && def.exits.is_empty() {
        return None;
    }

    let mut used_guards = facts
        .map(|f| vec![false; f.call_guards.len()])
        .unwrap_or_default();
    let mut call_first: HashMap<String, (usize, usize, Option<String>)> = HashMap::new();
    let mut key_first: HashMap<String, (usize, usize)> = HashMap::new();
    let mut write_first: HashMap<String, (usize, usize)> = HashMap::new();

    for (seq, occ) in occs.iter().enumerate() {
        if exclude_tests && occ.test {
            continue;
        }
        match occ.kind {
            OccKind::Call => {
                let raw_callee = match occ.qualifier.as_deref() {
                    Some(q) if occ.is_method_call => format!("{q}.{}", occ.name),
                    Some(q) => format!("{q}::{}", occ.name),
                    None => occ.name.clone(),
                };
                if is_trivial_call(&raw_callee, &occ.name) {
                    continue;
                }
                let guard = facts
                    .and_then(|f| f.take_call_guard(&mut used_guards, occ.line, &occ.name));
                let display = match occ.qualifier.as_deref() {
                    Some(q) if occ.is_method_call => {
                        format!("{}.{}", shorten_receiver_text(q), occ.name)
                    }
                    Some(q) if q.chars().count() > 28 => {
                        let tail = q.rsplit("::").next().unwrap_or(q);
                        format!("{tail}::{}", occ.name)
                    }
                    Some(q) => format!("{q}::{}", occ.name),
                    None => occ.name.clone(),
                };
                call_first
                    .entry(display)
                    .and_modify(|(ln, _, g)| {
                        if occ.line < *ln {
                            *ln = occ.line;
                            *g = guard.clone();
                        }
                    })
                    .or_insert((occ.line, seq, guard));
            }
            OccKind::Literal if occ.key_arg => {
                key_first
                    .entry(occ.name.clone())
                    .and_modify(|(ln, _)| *ln = (*ln).min(occ.line))
                    .or_insert((occ.line, seq));
            }
            OccKind::FieldWrite => {
                let display = match occ.qualifier.as_deref() {
                    Some(q) => format!("{}.{}", shorten_receiver_text(q), occ.name),
                    None => occ.name.clone(),
                };
                write_first
                    .entry(display)
                    .and_modify(|(ln, _)| *ln = (*ln).min(occ.line))
                    .or_insert((occ.line, seq));
            }
            _ => {}
        }
    }

    let mut calls_vec: Vec<(usize, usize, String, Option<String>)> = call_first
        .into_iter()
        .map(|(name, (ln, seq, g))| (ln, seq, name, g))
        .collect();
    calls_vec.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let calls_overflow = calls_vec.len() > MAX_CALLS_PER_SUMMARY;
    calls_vec.truncate(MAX_CALLS_PER_SUMMARY);

    let keys_sorted = sort_deduped_items(key_first, MAX_KEYS_PER_SUMMARY);
    let writes_sorted = sort_deduped_items(write_first, MAX_WRITES_PER_SUMMARY);

    let calls_str = if calls_vec.is_empty() {
        "—".to_string()
    } else {
        let mut s = calls_vec
            .iter()
            .map(|(ln, _, name, guard)| match guard.as_deref() {
                Some(g) => format!("{name} :{ln} (if {g})"),
                None => format!("{name} :{ln}"),
            })
            .collect::<Vec<_>>()
            .join(", ");
        if calls_overflow {
            s.push_str(" …");
        }
        s
    };

    let keys_str = format_item_list(&keys_sorted.0, keys_sorted.1);
    let writes_str = format_item_list(&writes_sorted.0, writes_sorted.1);
    let exits_str = format_exits(def.exits);

    let line1 = format!("{}  {}:{}-{}", def.qualified, def.file, def.line, def.end_line);
    let mut lines = vec![line1, format!("  calls: {calls_str}")];
    let mut label_parts = vec![format!("calls: {calls_str}")];
    if let Some(f) = facts {
        let (when_items, when_ov) = f.format_when_items();
        if !when_items.is_empty() {
            let w = format_dot_list(&when_items, when_ov);
            lines.push(format!("  when: {w}"));
            label_parts.push(format!("when: {w}"));
        }
        let (set_items, set_ov) = f.format_sets_items();
        if !set_items.is_empty() {
            let s = format_dot_list(&set_items, set_ov);
            lines.push(format!("  sets: {s}"));
            label_parts.push(format!("sets: {s}"));
        }
    }
    lines.push(format!(
        "  keys: {keys_str}   writes: {writes_str}   exits: {exits_str}"
    ));
    label_parts.push(format!(
        "keys: {keys_str}; writes: {writes_str}; exits: {exits_str}"
    ));
    let compact_label = format!("{} ({})", def.qualified, label_parts.join("; "));

    Some(BodySummaryBlock {
        is_terminal,
        file: def.file.clone(),
        line: def.line,
        lines,
        compact_label,
    })
}

fn format_dot_list(items: &[String], overflow: bool) -> String {
    let mut s = items.join(" · ");
    if overflow {
        s.push_str(" …");
    }
    s
}

fn sort_deduped_items(map: HashMap<String, (usize, usize)>, max: usize) -> (Vec<String>, bool) {
    let mut items: Vec<(usize, usize, String)> = map
        .into_iter()
        .map(|(name, (ln, seq))| (ln, seq, name))
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let overflow = items.len() > max;
    items.truncate(max);
    (items.into_iter().map(|(_, _, n)| n).collect(), overflow)
}

fn format_item_list(items: &[String], overflow: bool) -> String {
    if items.is_empty() {
        return "—".to_string();
    }
    let mut s = items.join(", ");
    if overflow {
        s.push_str(" …");
    }
    s
}

fn format_exits(exits: super::model::ExitCounts) -> String {
    if exits.is_empty() {
        return "—".to_string();
    }
    let mut parts = Vec::with_capacity(3);
    if exits.returns > 0 {
        parts.push(format!("return ×{}", exits.returns));
    }
    if exits.tries > 0 {
        parts.push(format!("? ×{}", exits.tries));
    }
    if exits.throws > 0 {
        parts.push(format!("throw ×{}", exits.throws));
    }
    parts.join(", ")
}

fn collect_auto_config_hits(
    index: &FactIndex,
    raw_targets: &[String],
    tree_config_locs: &HashSet<(String, usize)>,
) -> Vec<AutoConfigHit> {
    let mut hits = Vec::new();
    let mut global_seen: HashSet<(String, usize, String)> = HashSet::new();

    for raw in raw_targets {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || parse_string_key_target(trimmed).is_some()
            || split_file_symbol(trimmed).is_some()
        {
            continue;
        }
        let tail = trimmed
            .rsplit("::")
            .next()
            .unwrap_or(trimmed)
            .rsplit('.')
            .next()
            .unwrap_or(trimmed)
            .trim();
        if is_stop_name(tail) {
            continue;
        }
        let norm = normalize_ident(tail);
        if norm.len() < 2 {
            continue;
        }

        let mut per_target = 0usize;
        for tok in index.config_tokens(&norm) {
            if tree_config_locs.contains(&(tok.file.clone(), tok.line)) {
                continue;
            }
            let display = super::shape_consts::format_config_tok_label(tok);
            if !global_seen.insert((tok.file.clone(), tok.line, display.clone())) {
                continue;
            }
            hits.push(AutoConfigHit {
                target: trimmed.to_string(),
                file: tok.file.clone(),
                line: tok.line,
                display,
            });
            per_target += 1;
            if per_target >= MAX_AUTO_CONFIG_HITS {
                break;
            }
        }
    }

    hits
}

pub(super) fn append_extra_evidence(
    root: &Path,
    extras: &ConnectExtras,
    evidence: &mut Vec<EvidenceRecord>,
    snippet_cache: &mut HashMap<String, Vec<String>>,
) -> Vec<String> {
    for sum in &extras.summaries {
        let ev_id = format!("E{}", evidence.len() + 1);
        evidence.push(EvidenceRecord {
            id: ev_id,
            kind: "body-summary".to_string(),
            confidence: if sum.is_terminal {
                "TERMINAL".to_string()
            } else {
                "PATH_NODE".to_string()
            },
            label: sum.compact_label.clone(),
            file: sum.file.clone(),
            line: sum.line,
            context: Some(sum.lines.join("\n")),
            target_file: None,
            target_line: None,
            target_context: None,
        });
    }

    let mut config_lines = Vec::new();
    if !extras.config_hits.is_empty() {
        config_lines.push("config (HEURISTIC):".to_string());
        for hit in &extras.config_hits {
            let ev_id = format!("E{}", evidence.len() + 1);
            let ctx = extract_source_window(root, &hit.file, hit.line, 3, snippet_cache);
            evidence.push(EvidenceRecord {
                id: ev_id.clone(),
                kind: "ConfigKey".to_string(),
                confidence: "HEURISTIC".to_string(),
                label: format!("{} -> {} ({})", hit.target, hit.display, hit.file),
                file: hit.file.clone(),
                line: hit.line,
                context: ctx,
                target_file: None,
                target_line: None,
                target_context: None,
            });
            config_lines.push(format!(
                "  {} -> {}:{} ({})  [{ev_id}]",
                hit.target, hit.file, hit.line, hit.display
            ));
        }
    }
    config_lines
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_connect_text(
    params: &ConnectParams,
    built: &BuiltOutput,
    summary_blocks: &[BodySummaryBlock],
    config_lines: &[String],
    unresolved_targets: &[String],
    verify_summary: &VerifySummary,
    stats: &IndexStats,
    elapsed_ms: u64,
    artifact_handle: Option<&str>,
    artifact_err: Option<&str>,
) -> (String, bool) {
    let mut header = format!(
        "{}   ({})",
        params.targets.join(" -> "),
        built
            .confidence_counts
            .summary(built.total_edges, built.same_node_only, params.depth)
    );
    if !verify_summary.dropped_edges.is_empty() {
        header.push_str(&format!(
            "; verify: {} unconfirmed call edge(s) dropped",
            verify_summary.dropped_edges.len()
        ));
    }
    if verify_summary.unavailable_count > 0 {
        let reason = verify_summary
            .unavailable_reason
            .as_deref()
            .unwrap_or("backend unavailable/timed out");
        header.push_str(&format!(
            "; verify: {} edge(s) unverified ({reason}; kept syntactic labels)",
            verify_summary.unavailable_count
        ));
    }

    let mut tail_lines: Vec<String> = Vec::new();
    if !built.unreachable_targets.is_empty() {
        tail_lines.push(format!(
            "unreachable: {} (no path within depth {})",
            built.unreachable_targets.join(", "),
            params.depth
        ));
    }
    if !unresolved_targets.is_empty() {
        tail_lines.push(format!(
            "unresolved: {} (not found in index)",
            unresolved_targets.join(", ")
        ));
    }
    tail_lines.extend(format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle,
        artifact_err,
    ));

    let tail_block = tail_lines.join("\n");
    let trunc_reserve = 48usize;
    let fixed_len = header.len() + 1 + tail_block.len() + 1;

    let mut out = String::new();
    out.push_str(&header);

    let mut included_edges = 0usize;
    let mut truncated = false;
    let mut tree_truncated = false;

    for (idx, line) in built.rendered_lines.iter().enumerate() {
        let needed = 1 + line.text.len();
        let has_more_after = idx + 1 < built.rendered_lines.len();
        let reserve = if has_more_after {
            tail_block.len() + 1 + trunc_reserve
        } else {
            tail_block.len() + 1
        };
        if out.len() + needed + reserve > params.budget && idx > 0 {
            truncated = true;
            tree_truncated = true;
            let remaining_edges = built.total_edges.saturating_sub(included_edges).max(1);
            out.push_str(&format!("\n... +{remaining_edges} more edges in artifact"));
            break;
        }
        out.push('\n');
        out.push_str(&line.text);
        if line.is_edge {
            included_edges += 1;
        }
    }

    if !tree_truncated {
        if params.include_summary && !summary_blocks.is_empty() {
            let sum_trunc_reserve = 36usize;
            let cfg_est = if config_lines.is_empty() { 0 } else { 42 };
            for (idx, block) in summary_blocks.iter().enumerate() {
                let block_text = block.lines.join("\n");
                let lead = if idx == 0 { "\n\n" } else { "\n" };
                let needed = lead.len() + block_text.len();
                let has_more_after = idx + 1 < summary_blocks.len();
                let reserve = tail_block.len()
                    + 1
                    + cfg_est
                    + if has_more_after { sum_trunc_reserve } else { 0 };
                if out.len() + needed + reserve > params.budget {
                    truncated = true;
                    let remaining = summary_blocks.len() - idx;
                    out.push_str(&format!("\n... +{remaining} more in artifact"));
                    break;
                }
                out.push_str(lead);
                out.push_str(&block_text);
            }
        }

        if !truncated && !config_lines.is_empty() {
            for (idx, line) in config_lines.iter().enumerate() {
                let needed = 1 + line.len();
                let has_more = idx + 1 < config_lines.len();
                let reserve = tail_block.len() + 1 + if has_more { 36 } else { 0 };
                if out.len() + needed + reserve > params.budget && idx > 0 {
                    truncated = true;
                    let rem = config_lines.len() - idx;
                    out.push_str(&format!("\n... +{rem} more in artifact"));
                    break;
                }
                out.push('\n');
                out.push_str(line);
            }
        }
    }

    if !truncated && out.len() + 1 + tail_block.len() > params.budget && fixed_len > params.budget {
        truncated = true;
    }

    out.push('\n');
    out.push_str(&tail_block);
    (out, truncated)
}
