use std::collections::HashMap;
use std::path::Path;

use super::artifact::{extract_source_window, EvidenceRecord};
use super::compare::{CompareInclude, CompareParams, FunctionProfile, SectionKind, TableRow};
use super::model::IndexStats;
use super::resolve::{def_kind_label, format_index_footer};

pub(super) fn build_compare_evidence(
    root: &Path,
    profiles: &[FunctionProfile],
    rows: &[TableRow],
) -> (Vec<EvidenceRecord>, Vec<String>, Vec<String>) {
    let mut evidence = Vec::new();
    let mut fn_ev_ids = Vec::with_capacity(profiles.len());
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();

    for p in profiles {
        let ev_id = format!("E{}", evidence.len() + 1);
        let ctx = extract_source_window(root, &p.def.file, p.def.line, 3, &mut snippet_cache);
        let conf = match p.ambig_k {
            Some(k) => format!("AMBIGUOUS({k})"),
            None => "SYNTACTIC".to_string(),
        };
        evidence.push(EvidenceRecord {
            id: ev_id.clone(),
            kind: def_kind_label(p.def.kind).to_string(),
            confidence: conf,
            label: p.def.qualified.clone(),
            file: p.def.file.clone(),
            line: p.def.line,
            context: ctx,
            target_file: None,
            target_line: None,
            target_context: None,
        });
        fn_ev_ids.push(ev_id);
    }

    let mut site_refs = Vec::new();
    for row in rows {
        if evidence.len() >= 48 {
            break;
        }
        if let Some((ref file, line, ref label)) = row.sample_site {
            let ev_id = format!("E{}", evidence.len() + 1);
            let ctx = extract_source_window(root, file, line, 3, &mut snippet_cache);
            evidence.push(EvidenceRecord {
                id: ev_id.clone(),
                kind: match row.section {
                    SectionKind::Keys => "KeyRead",
                    SectionKind::Fields => "FieldAccess",
                    SectionKind::Calls => "Call",
                    SectionKind::Params => "Param",
                    SectionKind::Exits => "EarlyExit",
                }
                .to_string(),
                confidence: "SYNTACTIC".to_string(),
                label: label.clone(),
                file: file.clone(),
                line,
                context: ctx,
                target_file: None,
                target_line: None,
                target_context: None,
            });
            site_refs.push(format!("[{ev_id}] {label} ({file}:{line})"));
        }
    }

    (evidence, fn_ev_ids, site_refs)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_compare_text(
    params: &CompareParams,
    profiles: &[FunctionProfile],
    fn_ev_ids: &[String],
    rows: &[TableRow],
    site_refs: &[String],
    unresolved: &[(String, Vec<String>)],
    parse_warnings: &[String],
    stats: &IndexStats,
    elapsed_ms: u64,
    artifact_handle: Option<&str>,
    artifact_err: Option<&str>,
) -> (String, bool) {
    let mode = if params.include == CompareInclude::All {
        "all"
    } else {
        "diff"
    };
    let fn_names: Vec<&str> = profiles.iter().map(|p| p.col_name.as_str()).collect();
    let header = if fn_names.is_empty() {
        format!("compare: {} ({mode})", params.targets.join(" vs "))
    } else {
        format!(
            "compare: {} ({mode}; {} row(s))",
            fn_names.join(" vs "),
            rows.len()
        )
    };

    let mut fixed_top: Vec<String> = Vec::new();
    for (idx, p) in profiles.iter().enumerate() {
        let ambig_note = p
            .ambig_k
            .map(|k| format!(" AMBIGUOUS({k})"))
            .unwrap_or_default();
        fixed_top.push(format!(
            "  {}: {}:{}-{} (early exits: {}){ambig_note} [{}]",
            p.col_name, p.def.file, p.def.line, p.def.end_line, p.early_exits, fn_ev_ids[idx]
        ));
    }

    let mut body_lines: Vec<String> = Vec::new();
    if profiles.len() >= 2 {
        body_lines.push(format!("item | {}", fn_names.join(" | ")));
        if rows.is_empty() {
            body_lines.push("(no differences found)".to_string());
        } else {
            let mut last_section: Option<SectionKind> = None;
            for r in rows {
                if last_section != Some(r.section) {
                    body_lines.push(r.section.header().to_string());
                    last_section = Some(r.section);
                }
                body_lines.push(format!("{} | {}", r.item, r.cells.join(" | ")));
            }
        }
    }

    let mut tail_lines: Vec<String> = Vec::new();
    if !site_refs.is_empty() {
        let shown_refs: Vec<&str> = site_refs.iter().take(6).map(String::as_str).collect();
        let extra = if site_refs.len() > shown_refs.len() {
            format!(" (+{} more in artifact)", site_refs.len() - shown_refs.len())
        } else {
            String::new()
        };
        tail_lines.push(format!("sites: {}{extra}", shown_refs.join("; ")));
    }
    for (missing, suggestions) in unresolved {
        if suggestions.is_empty() {
            tail_lines.push(format!(
                "not found: {missing} (no matching functions in index)"
            ));
        } else {
            tail_lines.push(format!(
                "not found: {missing} (nearest: {})",
                suggestions.join(", ")
            ));
        }
    }
    for w in parse_warnings {
        tail_lines.push(format!("note: {w}"));
    }
    tail_lines.extend(format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle,
        artifact_err,
    ));

    let top_block = if fixed_top.is_empty() {
        header
    } else {
        format!("{header}\n{}", fixed_top.join("\n"))
    };
    let tail_block = tail_lines.join("\n");
    let trunc_reserve = 40usize;
    let mut out = top_block;
    let mut truncated = out.len() + 1 + tail_block.len() > params.budget;

    for (idx, line) in body_lines.iter().enumerate() {
        let needed = 1 + line.len();
        let reserve = if idx + 1 < body_lines.len() {
            tail_block.len() + 1 + trunc_reserve
        } else {
            tail_block.len() + 1
        };
        if out.len() + needed + reserve > params.budget && idx > 0 {
            truncated = true;
            let rem = body_lines.len() - idx;
            out.push_str(&format!("\n... (+{rem} more rows in artifact)"));
            break;
        }
        out.push('\n');
        out.push_str(line);
    }

    out.push('\n');
    out.push_str(&tail_block);
    (out, truncated)
}
