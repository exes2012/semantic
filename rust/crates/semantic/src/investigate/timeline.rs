use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use crate::hub::WorkspaceContext;
use crate::types::AgentResult;

use super::artifact::{
    extract_source_window, store_investigation_artifact, CandidateRecord, EvidenceRecord,
    ResolvedTargetRecord,
};
use super::body_summary::BodySummaryFacts;
use super::body_summary_views::render_single_timeline_summary;
use super::connect_summary::build_body_summary_block;
use super::model::{Def, FileLang, IndexStats, Occ};
use super::normalize::compact_ws;
use super::resolve::{
    clip_chars, def_kind_label, format_index_footer, is_callable_def_kind, param_bool, param_str,
    param_string_list, param_usize, resolve_defs_on_index, suggest_nearest_defs,
    with_parsed_def_node, DEFAULT_BUDGET, MAX_BUDGET, MIN_BUDGET,
};
use super::timeline_csharp::visit_csharp;
use super::timeline_rust::visit_rust;
use super::timeline_ts::visit_ts;
use super::FactIndex;

pub(super) const MAX_TIMELINE_TEXT_CHARS: usize = 80;
const MAX_TIMELINE_EVIDENCE: usize = 120;
const ASYNC_FOOTNOTE: &str =
    "Line order shown; code inside spawned tasks/closures may run later or concurrently.";

#[derive(Debug)]
struct TimelineParams {
    target: String,
    events: Vec<String>,
    include_summary: bool,
    exclude_tests: bool,
    budget: usize,
}

#[derive(Clone)]
pub(super) struct TimelineEvent {
    pub(super) line: usize,
    pub(super) stmt_id: usize,
    pub(super) depth: usize,
    pub(super) kind: &'static str,
    pub(super) text: String,
    pub(super) is_async_boundary: bool,
    pub(super) is_trivial: bool,
    pub(super) match_names: Vec<String>,
    pub(super) parent: Option<usize>,
}

struct TimelineLookup {
    resolved_record: ResolvedTargetRecord,
    picked: Option<(Def, usize, Vec<Occ>)>,
    suggestions: Vec<String>,
    only_in_test: bool,
}

enum TimelineRow {
    Event {
        line: usize,
        depth: usize,
        kind: &'static str,
        text: String,
        ev_id: Option<String>,
    },
    Ellipsis {
        line: usize,
        depth: usize,
    },
}

#[derive(Default)]
pub(super) struct EventCollector {
    pub(super) events: Vec<TimelineEvent>,
    pub(super) summary: BodySummaryFacts,
    next_stmt_id: usize,
}

impl EventCollector {
    pub(super) fn alloc_stmt(&mut self) -> usize {
        self.next_stmt_id += 1;
        self.next_stmt_id
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_event(
        &mut self,
        line: usize,
        stmt_id: usize,
        depth: usize,
        kind: &'static str,
        raw_text: String,
        is_async_boundary: bool,
        is_trivial: bool,
        match_names: Vec<String>,
        parent: Option<usize>,
    ) -> usize {
        let idx = self.events.len();
        let text = clip_chars(&compact_ws(&raw_text), MAX_TIMELINE_TEXT_CHARS);
        self.events.push(TimelineEvent {
            line,
            stmt_id,
            depth,
            kind,
            text,
            is_async_boundary,
            is_trivial,
            match_names,
            parent,
        });
        idx
    }
    pub(super) fn mark_trivial_only_closures_after(&mut self, start_idx: usize) {
        let len = self.events.len();
        for i in start_idx..len {
            if self.events[i].kind != "CLOSURE" {
                continue;
            }
            let has_meaningful_child = ((i + 1)..len).any(|j| {
                !self.events[j].is_trivial && self.is_descendant(j, i)
            });
            if !has_meaningful_child {
                self.events[i].is_trivial = true;
            }
        }
    }

    fn is_descendant(&self, mut idx: usize, ancestor: usize) -> bool {
        while let Some(p) = self.events[idx].parent {
            if p == ancestor {
                return true;
            }
            if p < ancestor {
                return false;
            }
            idx = p;
        }
        false
    }
}

pub(super) fn is_trivial_timeline_call(callee_display: &str, tail_name: &str) -> bool {
    super::normalize::is_trivial_call(callee_display, tail_name)
}

pub(super) fn collect_body_events(
    root: &Path,
    def: &Def,
    file_cache: &mut HashMap<String, String>,
) -> Result<EventCollector, String> {
    with_parsed_def_node(root, def, file_cache, |src, fn_node, lang| {
        let bytes = src.as_bytes();
        let mut collector = EventCollector::default();
        if let Some(body) = fn_node.child_by_field_name("body") {
            let root_stmt = collector.alloc_stmt();
            match lang {
                FileLang::CSharp => visit_csharp(&mut collector, body, bytes, 0, root_stmt, None),
                FileLang::Rust => visit_rust(&mut collector, body, bytes, 0, root_stmt, None),
                FileLang::Ts | FileLang::Tsx => {
                    visit_ts(&mut collector, body, bytes, 0, root_stmt, None);
                }
                FileLang::Json | FileLang::Yaml | FileLang::Toml => {}
            }
        }
        collector
    })
}

/// Executes `read(view="timeline", ...)` via an on-demand tree-sitter parse of one function body.
pub(super) async fn run_timeline(params: &Value, ctx: &WorkspaceContext) -> AgentResult {
    let parsed = match parse_timeline_params(params) {
        Ok(p) => p,
        Err(msg) => return AgentResult::error(msg),
    };

    let started = Instant::now();
    let target_clone = parsed.target.clone();
    let exclude_tests = parsed.exclude_tests;

    let (lookup, stats, index_ms) = match super::views::with_workspace_index(
        &ctx.anchor().root,
        move |index| resolve_timeline_target(index, &target_clone, exclude_tests),
    )
    .await
    {
        Ok(res) => res,
        Err(msg) => return AgentResult::error(msg),
    };

    let Some((def, cand_count, occs)) = lookup.picked else {
        return build_not_found_result(
            &parsed,
            lookup.resolved_record,
            &lookup.suggestions,
            lookup.only_in_test,
            &stats,
            index_ms,
            started.elapsed().as_millis() as u64,
        );
    };

    let root = ctx.anchor().root.clone();
    let def_clone = def.clone();
    let collector = match tokio::task::spawn_blocking(move || {
        let mut file_cache = HashMap::new();
        collect_body_events(&root, &def_clone, &mut file_cache)
    })
    .await
    {
        Ok(Ok(col)) => col,
        Ok(Err(msg)) => return AgentResult::error(msg),
        Err(err) => return AgentResult::error(format!("Timeline AST worker failed: {err}")),
    };

    if parsed.include_summary {
        let block = build_body_summary_block(
            &def,
            &occs,
            Some(&collector.summary),
            true,
            parsed.exclude_tests,
        );
        return render_single_timeline_summary(
            &ctx.anchor().root,
            &def,
            cand_count,
            lookup.resolved_record,
            block,
            parsed.budget,
            &stats,
            index_ms,
            started.elapsed().as_millis() as u64,
        );
    }

    let events_all = collector.events;

    let filtered = apply_event_filter(&events_all, &parsed.events);
    let has_async_boundary = filtered
        .iter()
        .any(|item| matches!(item, FilteredItem::Event(e) if e.is_async_boundary));
    let (rows, evidence, def_ev_id) = build_timeline_rows_and_evidence(
        &ctx.anchor().root,
        &def,
        cand_count,
        &filtered,
    );

    let artifact_res = store_investigation_artifact(
        "timeline",
        vec![parsed.target.clone()],
        vec![lookup.resolved_record],
        evidence,
    );
    let (artifact_handle, artifact_err) = match artifact_res {
        Ok(h) => (Some(h), None),
        Err(e) => {
            eprintln!("[investigate] {e}");
            (None, Some(e))
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (rendered, truncated) = render_timeline_text(
        &parsed,
        &def,
        cand_count,
        &def_ev_id,
        &rows,
        has_async_boundary,
        &stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    );

    let mut res = AgentResult::ok(
        format!("timeline: {} ({} event(s))", def.qualified, rows.len()),
        json!({
            "investigation": true,
            "view": "timeline",
            "target": parsed.target,
            "resolved": def.qualified,
            "eventsFilter": parsed.events,
            "eventCount": events_all.len(),
            "shownCount": rows.len(),
            "hasAsyncBoundary": has_async_boundary,
            "truncated": truncated,
            "artifact": artifact_handle,
            "timings": {
                "indexMs": index_ms,
                "totalMs": elapsed_ms,
            },
            "content": rendered,
        }),
    );
    res.artifact = artifact_handle;
    res
}

fn build_not_found_result(
    parsed: &TimelineParams,
    resolved_record: ResolvedTargetRecord,
    suggestions: &[String],
    only_in_test: bool,
    stats: &IndexStats,
    index_ms: u64,
    elapsed_ms: u64,
) -> AgentResult {
    let mut msg_lines = Vec::new();
    if only_in_test {
        msg_lines.push(format!(
            "not found: '{}' in non-test code (exists in tests; pass excludeTests=false)",
            parsed.target
        ));
    } else if suggestions.is_empty() {
        msg_lines.push(format!(
            "not found: '{}' (no matching functions in index)",
            parsed.target
        ));
    } else {
        msg_lines.push(format!(
            "not found: '{}' (nearest: {})",
            parsed.target,
            suggestions.join(", ")
        ));
    }

    let artifact_res = store_investigation_artifact(
        "timeline",
        vec![parsed.target.clone()],
        vec![resolved_record],
        Vec::new(),
    );
    let (artifact_handle, artifact_err) = match artifact_res {
        Ok(h) => (Some(h), None),
        Err(e) => {
            eprintln!("[investigate] {e}");
            (None, Some(e))
        }
    };
    msg_lines.extend(format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    ));
    let rendered = msg_lines.join("\n");
    let mut res = AgentResult::ok(
        format!("timeline ({} not found)", parsed.target),
        json!({
            "investigation": true,
            "view": "timeline",
            "target": parsed.target,
            "found": false,
            "truncated": false,
            "artifact": artifact_handle,
            "timings": { "indexMs": index_ms, "totalMs": elapsed_ms },
            "content": rendered,
        }),
    );
    res.artifact = artifact_handle;
    res
}

fn parse_timeline_params(params: &Value) -> Result<TimelineParams, String> {
    let target = if let Some(t) = param_str(params, "target") {
        t.to_string()
    } else if let Some(arr) = params
        .get("targets")
        .or_else(|| params.get("arguments").and_then(|a| a.get("targets")))
        .and_then(Value::as_array)
    {
        if arr.len() != 1 {
            return Err(format!(
                "view='timeline' requires exactly 1 `target` function (got {} targets).",
                arr.len()
            ));
        }
        let Some(s) = arr[0].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Err("view='timeline' `target` must be a non-empty string.".to_string());
        };
        s.to_string()
    } else {
        return Err("view='timeline' requires `target` function name.".to_string());
    };

    let events = param_string_list(params, "events").unwrap_or_default();
    let include_summary = match param_str(params, "include")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("events") | Some("timeline") => false,
        Some("summary") => true,
        Some(other) => {
            return Err(format!(
                "view='timeline' invalid include='{other}' (expected 'events' or 'summary')."
            ));
        }
    };
    let exclude_tests = param_bool(params, "excludeTests").unwrap_or(true);
    let budget = param_usize(params, "budget")
        .unwrap_or(DEFAULT_BUDGET)
        .clamp(MIN_BUDGET, MAX_BUDGET);

    Ok(TimelineParams {
        target,
        events,
        include_summary,
        exclude_tests,
        budget,
    })
}

fn resolve_timeline_target(
    index: &FactIndex,
    target: &str,
    exclude_tests: bool,
) -> TimelineLookup {
    let cands = resolve_defs_on_index(index, target, is_callable_def_kind, exclude_tests);
    if cands.is_empty() {
        let only_in_test = exclude_tests
            && !resolve_defs_on_index(index, target, is_callable_def_kind, false).is_empty();
        let suggestions =
            suggest_nearest_defs(index, target, is_callable_def_kind, exclude_tests, 5);
        return TimelineLookup {
            resolved_record: ResolvedTargetRecord {
                target: target.to_string(),
                resolved: false,
                candidates: Vec::new(),
            },
            picked: None,
            suggestions,
            only_in_test,
        };
    }

    let cand_records: Vec<CandidateRecord> = cands
        .iter()
        .map(|d| CandidateRecord {
            label: d.qualified.clone(),
            kind: def_kind_label(d.kind).to_string(),
            file: d.file.clone(),
            line: d.line,
        })
        .collect();
    let picked = cands[0].clone();
    let occs = index.occurrences_in(picked.id).to_vec();
    let count = cands.len();
    TimelineLookup {
        resolved_record: ResolvedTargetRecord {
            target: target.to_string(),
            resolved: true,
            candidates: cand_records,
        },
        picked: Some((picked, count, occs)),
        suggestions: Vec::new(),
        only_in_test: false,
    }
}

pub(super) fn shorten_receiver_text(raw: &str) -> String {
    super::normalize::shorten_receiver_text(raw)
}

pub(super) fn format_call_text(callee: &str, args: &str) -> String {
    let full = format!("{callee}{args}");
    if full.chars().count() <= MAX_TIMELINE_TEXT_CHARS {
        return full;
    }
    let callee_len = callee.chars().count();
    if callee_len + 4 >= MAX_TIMELINE_TEXT_CHARS {
        return clip_chars(callee, MAX_TIMELINE_TEXT_CHARS);
    }
    let rem = MAX_TIMELINE_TEXT_CHARS.saturating_sub(callee_len + 3);
    let inner = args
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(args);
    let short_args: String = inner.chars().take(rem).collect();
    format!("{callee}({short_args}…)")
}

enum FilteredItem<'a> {
    Event(&'a TimelineEvent),
    Ellipsis { line: usize, depth: usize },
}

fn apply_event_filter<'a>(
    events: &'a [TimelineEvent],
    filters: &[String],
) -> Vec<FilteredItem<'a>> {
    if filters.is_empty() {
        return events
            .iter()
            .filter(|ev| !ev.is_trivial)
            .map(FilteredItem::Event)
            .collect();
    }
    let lower_filters: Vec<String> = filters.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut keep = vec![false; events.len()];
    let mut matched_roots = HashSet::new();

    for (idx, ev) in events.iter().enumerate() {
        let kind_l = ev.kind.to_ascii_lowercase();
        let text_l = ev.text.to_ascii_lowercase();
        let matched = lower_filters.iter().any(|f| {
            kind_l.contains(f)
                || text_l.contains(f)
                || ev
                    .match_names
                    .iter()
                    .any(|m| m.to_ascii_lowercase().contains(f))
        });
        if matched {
            matched_roots.insert(idx);
            let mut cur = Some(idx);
            while let Some(i) = cur {
                if keep[i] {
                    break;
                }
                keep[i] = true;
                cur = events[i].parent;
            }
        }
    }

    if matched_roots.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut pending_ellipsis: Option<(usize, usize)> = None;

    for (idx, ev) in events.iter().enumerate() {
        if keep[idx] {
            if let Some((eline, edepth)) = pending_ellipsis.take() {
                out.push(FilteredItem::Ellipsis {
                    line: eline,
                    depth: edepth,
                });
            }
            out.push(FilteredItem::Event(ev));
        } else {
            pending_ellipsis = Some(match pending_ellipsis {
                Some((eline, min_d)) => (eline, min_d.min(ev.depth)),
                None => (ev.line, ev.depth),
            });
        }
    }
    if let Some((eline, edepth)) = pending_ellipsis {
        out.push(FilteredItem::Ellipsis {
            line: eline,
            depth: edepth,
        });
    }
    out
}

fn build_timeline_rows_and_evidence(
    root: &Path,
    def: &Def,
    cand_count: usize,
    items: &[FilteredItem<'_>],
) -> (Vec<TimelineRow>, Vec<EvidenceRecord>, String) {
    let mut evidence = Vec::new();
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();

    let def_ev_id = "E1".to_string();
    let def_ctx = extract_source_window(root, &def.file, def.line, 3, &mut snippet_cache);
    let conf = if cand_count > 1 {
        format!("AMBIGUOUS({cand_count})")
    } else {
        "SYNTACTIC".to_string()
    };
    evidence.push(EvidenceRecord {
        id: def_ev_id.clone(),
        kind: def_kind_label(def.kind).to_string(),
        confidence: conf,
        label: def.qualified.clone(),
        file: def.file.clone(),
        line: def.line,
        context: def_ctx,
        target_file: None,
        target_line: None,
        target_context: None,
    });

    let mut line_to_ev: HashMap<usize, String> = HashMap::new();
    let mut stmt_to_ev: HashMap<usize, String> = HashMap::new();
    let mut last_printed_ev: Option<String> = None;
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        match item {
            FilteredItem::Ellipsis { line, depth } => {
                last_printed_ev = None;
                rows.push(TimelineRow::Ellipsis {
                    line: *line,
                    depth: *depth,
                });
            }
            FilteredItem::Event(ev) => {
                let existing = stmt_to_ev
                    .get(&ev.stmt_id)
                    .or_else(|| line_to_ev.get(&ev.line))
                    .cloned();
                let resolved_ev = if let Some(id) = existing {
                    line_to_ev.entry(ev.line).or_insert_with(|| id.clone());
                    stmt_to_ev.entry(ev.stmt_id).or_insert_with(|| id.clone());
                    Some(id)
                } else if evidence.len() < MAX_TIMELINE_EVIDENCE {
                    let id = format!("E{}", evidence.len() + 1);
                    let ctx = extract_source_window(
                        root,
                        &def.file,
                        ev.line,
                        3,
                        &mut snippet_cache,
                    );
                    evidence.push(EvidenceRecord {
                        id: id.clone(),
                        kind: ev.kind.to_string(),
                        confidence: "SYNTACTIC".to_string(),
                        label: format!("{}  {}", ev.kind, ev.text),
                        file: def.file.clone(),
                        line: ev.line,
                        context: ctx,
                        target_file: None,
                        target_line: None,
                        target_context: None,
                    });
                    line_to_ev.insert(ev.line, id.clone());
                    stmt_to_ev.insert(ev.stmt_id, id.clone());
                    Some(id)
                } else {
                    None
                };

                // Rule 8: emit `[E<n>]` only when adding distinct evidence vs preceding consecutive row.
                let display_ev = match resolved_ev {
                    Some(ref id) if last_printed_ev.as_deref() == Some(id.as_str()) => None,
                    other => {
                        if other.is_some() {
                            last_printed_ev = other.clone();
                        }
                        other
                    }
                };
                rows.push(TimelineRow::Event {
                    line: ev.line,
                    depth: ev.depth,
                    kind: ev.kind,
                    text: ev.text.clone(),
                    ev_id: display_ev,
                });
            }
        }
    }

    (rows, evidence, def_ev_id)
}

#[allow(clippy::too_many_arguments)]
fn render_timeline_text(
    params: &TimelineParams,
    def: &Def,
    cand_count: usize,
    def_ev_id: &str,
    rows: &[TimelineRow],
    has_async_boundary: bool,
    stats: &IndexStats,
    elapsed_ms: u64,
    artifact_handle: Option<&str>,
    artifact_err: Option<&str>,
) -> (String, bool) {
    let ambig = if cand_count > 1 {
        format!(" AMBIGUOUS({cand_count})")
    } else {
        String::new()
    };
    let filter_note = if params.events.is_empty() {
        String::new()
    } else {
        format!("; events: [{}]", params.events.join(", "))
    };
    let header = format!(
        "timeline: {}  {}:{}-{}{ambig}{filter_note} [{def_ev_id}]",
        def.qualified, def.file, def.line, def.end_line
    );

    let mut tail_lines: Vec<String> = Vec::new();
    if has_async_boundary {
        tail_lines.push(ASYNC_FOOTNOTE.to_string());
    }
    tail_lines.extend(format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle,
        artifact_err,
    ));
    let tail_block = tail_lines.join("\n");

    let mut rendered_rows: Vec<String> = Vec::with_capacity(rows.len());
    if rows.is_empty() {
        if params.events.is_empty() {
            rendered_rows.push("  (no control/call events in function body)".to_string());
        } else {
            rendered_rows.push(format!(
                "  (no events matched filter: [{}])",
                params.events.join(", ")
            ));
        }
    } else {
        for r in rows {
            match r {
                TimelineRow::Ellipsis { line, depth } => {
                    let indent = "  ".repeat(*depth);
                    rendered_rows.push(format!(":{line}  {indent}…"));
                }
                TimelineRow::Event {
                    line,
                    depth,
                    kind,
                    text,
                    ev_id,
                } => {
                    let indent = "  ".repeat(*depth);
                    let ref_part = ev_id
                        .as_deref()
                        .map(|id| format!("  [{id}]"))
                        .unwrap_or_default();
                    rendered_rows.push(format!(":{line}  {indent}{kind}  {text}{ref_part}"));
                }
            }
        }
    }

    let trunc_reserve = 40usize;
    let mut out = header;
    let mut truncated = out.len() + 1 + tail_block.len() > params.budget;

    for (idx, line) in rendered_rows.iter().enumerate() {
        let needed = 1 + line.len();
        let reserve = if idx + 1 < rendered_rows.len() {
            tail_block.len() + 1 + trunc_reserve
        } else {
            tail_block.len() + 1
        };
        if out.len() + needed + reserve > params.budget && idx > 0 {
            truncated = true;
            let rem = rendered_rows.len() - idx;
            out.push_str(&format!("\n... (+{rem} more events in artifact)"));
            break;
        }
        out.push('\n');
        out.push_str(line);
    }

    out.push('\n');
    out.push_str(&tail_block);
    (out, truncated)
}
