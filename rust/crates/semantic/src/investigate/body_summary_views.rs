use std::collections::HashMap;
use std::path::Path;

use serde_json::json;

use crate::types::AgentResult;

use super::artifact::{
    extract_source_window, store_investigation_artifact, EvidenceRecord, ResolvedTargetRecord,
};
use super::connect_summary::BodySummaryBlock;
use super::model::{Def, IndexStats};
use super::resolve::{def_kind_label, format_index_footer};

pub(super) struct CompareSummaryItem {
    pub(super) def: Def,
    pub(super) cand_count: usize,
    pub(super) block: Option<BodySummaryBlock>,
}

fn push_target_summary_evidence(
    root: &Path,
    def: &Def,
    cand_count: usize,
    block: Option<&BodySummaryBlock>,
    evidence: &mut Vec<EvidenceRecord>,
    snippet_cache: &mut HashMap<String, Vec<String>>,
) -> String {
    let ev_id = format!("E{}", evidence.len() + 1);
    let ctx = extract_source_window(root, &def.file, def.line, 3, snippet_cache);
    let conf = if cand_count > 1 {
        format!("AMBIGUOUS({cand_count})")
    } else {
        "SYNTACTIC".to_string()
    };
    evidence.push(EvidenceRecord {
        id: ev_id.clone(),
        kind: def_kind_label(def.kind).to_string(),
        confidence: conf,
        label: def.qualified.clone(),
        file: def.file.clone(),
        line: def.line,
        context: ctx,
        target_file: None,
        target_line: None,
        target_context: None,
    });
    if let Some(b) = block {
        let sum_id = format!("E{}", evidence.len() + 1);
        evidence.push(EvidenceRecord {
            id: sum_id,
            kind: "body-summary".to_string(),
            confidence: "TERMINAL".to_string(),
            label: b.compact_label.clone(),
            file: b.file.clone(),
            line: b.line,
            context: Some(b.lines.join("\n")),
            target_file: None,
            target_line: None,
            target_context: None,
        });
    }
    ev_id
}

fn store_summary_artifact(
    view: &str,
    targets: Vec<String>,
    resolved_records: Vec<ResolvedTargetRecord>,
    evidence: Vec<EvidenceRecord>,
) -> (Option<String>, Option<String>) {
    match store_investigation_artifact(view, targets, resolved_records, evidence) {
        Ok(h) => (Some(h), None),
        Err(e) => {
            eprintln!("[investigate] {e}");
            (None, Some(e))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_single_timeline_summary(
    root: &Path,
    def: &Def,
    cand_count: usize,
    resolved_record: ResolvedTargetRecord,
    block: Option<BodySummaryBlock>,
    budget: usize,
    stats: &IndexStats,
    index_ms: u64,
    elapsed_ms: u64,
) -> AgentResult {
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut evidence = Vec::new();
    let def_ev_id = push_target_summary_evidence(
        root,
        def,
        cand_count,
        block.as_ref(),
        &mut evidence,
        &mut snippet_cache,
    );
    let (artifact_handle, artifact_err) = store_summary_artifact(
        "timeline",
        vec![def.qualified.clone()],
        vec![resolved_record],
        evidence,
    );

    let ambig = if cand_count > 1 {
        format!(" AMBIGUOUS({cand_count})")
    } else {
        String::new()
    };
    let header = format!(
        "timeline: {}  {}:{}-{}{ambig} [{def_ev_id}]",
        def.qualified, def.file, def.line, def.end_line
    );
    let body_lines: Vec<String> = match block {
        Some(b) if b.lines.len() > 1 => b.lines[1..].to_vec(),
        _ => vec!["  (no body summary)".to_string()],
    };
    let tail_block = format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    )
    .join("\n");

    let mut out = header;
    let mut truncated = out.len() + 1 + tail_block.len() > budget;
    for (idx, line) in body_lines.iter().enumerate() {
        let reserve = tail_block.len() + 1 + if idx + 1 < body_lines.len() { 36 } else { 0 };
        if out.len() + 1 + line.len() + reserve > budget && idx > 0 {
            truncated = true;
            let rem = body_lines.len() - idx;
            out.push_str(&format!("\n... (+{rem} more lines in artifact)"));
            break;
        }
        out.push('\n');
        out.push_str(line);
    }
    out.push('\n');
    out.push_str(&tail_block);

    let mut res = AgentResult::ok(
        format!("timeline: {} (summary)", def.qualified),
        json!({
            "investigation": true,
            "view": "timeline",
            "target": def.qualified,
            "resolved": def.qualified,
            "include": "summary",
            "truncated": truncated,
            "artifact": artifact_handle,
            "timings": { "indexMs": index_ms, "totalMs": elapsed_ms },
            "content": out,
        }),
    );
    res.artifact = artifact_handle;
    res
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_compare_summaries(
    root: &Path,
    targets: &[String],
    resolved_records: Vec<ResolvedTargetRecord>,
    items: Vec<CompareSummaryItem>,
    unresolved: &[(String, Vec<String>)],
    parse_warnings: &[String],
    budget: usize,
    stats: &IndexStats,
    index_ms: u64,
    elapsed_ms: u64,
) -> AgentResult {
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut evidence = Vec::new();
    let mut blocks: Vec<String> = Vec::with_capacity(items.len());

    for item in &items {
        let ev_id = push_target_summary_evidence(
            root,
            &item.def,
            item.cand_count,
            item.block.as_ref(),
            &mut evidence,
            &mut snippet_cache,
        );
        let ambig = if item.cand_count > 1 {
            format!(" AMBIGUOUS({})", item.cand_count)
        } else {
            String::new()
        };
        let mut lines = vec![format!(
            "{}  {}:{}-{}{ambig}  [{ev_id}]",
            item.def.qualified, item.def.file, item.def.line, item.def.end_line
        )];
        if let Some(ref b) = item.block {
            if b.lines.len() > 1 {
                lines.extend(b.lines[1..].iter().cloned());
            }
        }
        blocks.push(lines.join("\n"));
    }

    let (artifact_handle, artifact_err) =
        store_summary_artifact("compare", targets.to_vec(), resolved_records, evidence);

    let names: Vec<&str> = items.iter().map(|it| it.def.qualified.as_str()).collect();
    let header = if names.is_empty() {
        format!("compare: {} (summary)", targets.join(" vs "))
    } else {
        format!("compare: {} (summary)", names.join(" vs "))
    };
    let mut tail_lines = Vec::new();
    for (missing, suggestions) in unresolved {
        if suggestions.is_empty() {
            tail_lines.push(format!("not found: {missing} (no matching functions in index)"));
        } else {
            tail_lines.push(format!("not found: {missing} (nearest: {})", suggestions.join(", ")));
        }
    }
    for w in parse_warnings {
        tail_lines.push(format!("note: {w}"));
    }
    tail_lines.extend(format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    ));
    let tail_block = tail_lines.join("\n");

    let mut out = header;
    let mut truncated = out.len() + 1 + tail_block.len() > budget;
    for (idx, block_txt) in blocks.iter().enumerate() {
        let lead = if idx == 0 { "\n" } else { "\n\n" };
        let reserve = tail_block.len() + 1 + if idx + 1 < blocks.len() { 36 } else { 0 };
        if out.len() + lead.len() + block_txt.len() + reserve > budget && idx > 0 {
            truncated = true;
            let rem = blocks.len() - idx;
            out.push_str(&format!("\n... +{rem} more in artifact"));
            break;
        }
        out.push_str(lead);
        out.push_str(block_txt);
    }
    out.push('\n');
    out.push_str(&tail_block);

    let mut res = AgentResult::ok(
        format!("compare ({} function(s))", items.len()),
        json!({
            "investigation": true,
            "view": "compare",
            "targets": targets,
            "include": "summary",
            "comparedCount": items.len(),
            "truncated": truncated,
            "artifact": artifact_handle,
            "timings": { "indexMs": index_ms, "totalMs": elapsed_ms },
            "content": out,
        }),
    );
    res.artifact = artifact_handle;
    res
}
