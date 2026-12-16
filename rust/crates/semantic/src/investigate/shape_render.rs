use std::collections::HashMap;
use std::path::Path;

use super::artifact::{extract_source_window, EvidenceRecord};
use super::model::IndexStats;
use super::resolve::{def_kind_label, format_index_footer};
use super::shape::{ShapeLine, ShapeLookupOutput, ShapeParams, SiteInfo};

fn push_site_evidence(
    root: &Path,
    evidence: &mut Vec<EvidenceRecord>,
    snippet_cache: &mut HashMap<String, Vec<String>>,
    site: &SiteInfo,
    owner: &str,
    member: &str,
) -> String {
    let ev_id = format!("E{}", evidence.len() + 1);
    let ctx = extract_source_window(root, &site.file, site.line, 3, snippet_cache);
    let conf = match site.ambiguous_k {
        Some(k) => format!("AMBIGUOUS({k})"),
        None => "SYNTACTIC".to_string(),
    };
    evidence.push(EvidenceRecord {
        id: ev_id.clone(),
        kind: site.kind_label.trim_end_matches('?').to_string(),
        confidence: conf,
        label: format!("{owner}::{member} {} in {}", site.kind_label, site.enclosing_fn),
        file: site.file.clone(),
        line: site.line,
        context: ctx,
        target_file: None,
        target_line: None,
        target_context: None,
    });
    ev_id
}

pub(super) fn build_evidence_and_lines(
    root: &Path,
    lookup: &ShapeLookupOutput,
    fields_only: bool,
) -> (Vec<Vec<ShapeLine>>, Vec<String>, Vec<EvidenceRecord>) {
    let mut evidence: Vec<EvidenceRecord> = Vec::new();
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut blocks: Vec<Vec<ShapeLine>> = Vec::with_capacity(lookup.resolved_types.len());

    for t in &lookup.resolved_types {
        let mut lines: Vec<ShapeLine> = Vec::new();
        let td = &t.type_def;
        let kind_str = def_kind_label(td.kind).to_ascii_lowercase();
        let def_ev_id = format!("E{}", evidence.len() + 1);
        let def_ctx = extract_source_window(root, &td.file, td.line, 3, &mut snippet_cache);
        evidence.push(EvidenceRecord {
            id: def_ev_id.clone(),
            kind: def_kind_label(td.kind).to_string(),
            confidence: "SYNTACTIC".to_string(),
            label: td.qualified.clone(),
            file: td.file.clone(),
            line: td.line,
            context: def_ctx,
            target_file: None,
            target_line: None,
            target_context: None,
        });

        lines.push(ShapeLine {
            text: format!(
                "{kind_str} {}  {}:{}-{}  [{def_ev_id}]",
                td.qualified, td.file, td.line, td.end_line
            ),
            essential: true,
        });
        if !td.attrs.is_empty() {
            lines.push(ShapeLine {
                text: format!("  {}", td.attrs.join(" ")),
                essential: false,
            });
        }

        if !t.fields.is_empty() {
            lines.push(ShapeLine {
                text: format!("  fields ({}):", t.fields.len()),
                essential: true,
            });
            for f in &t.fields {
                let ty_part = f
                    .decl_type
                    .as_deref()
                    .map(|ty| format!(": {ty}"))
                    .unwrap_or_default();
                let attr_part = if f.attrs.is_empty() {
                    String::new()
                } else {
                    format!("  {}", f.attrs.join(" "))
                };
                lines.push(ShapeLine {
                    text: format!("    {}{ty_part}{attr_part}", f.name),
                    essential: true,
                });

                let reads_part = if f.ambig_reads_count > 0 {
                    format!(
                        "reads {} (+{} AMBIGUOUS({}))",
                        f.reads_count, f.ambig_reads_count, f.ambig_type_count
                    )
                } else {
                    format!("reads {}", f.reads_count)
                };
                let writes_part = if f.ambig_writes_count > 0 {
                    format!(
                        "writes {} (+{} AMBIGUOUS({}))",
                        f.writes_count, f.ambig_writes_count, f.ambig_type_count
                    )
                } else {
                    format!("writes {}", f.writes_count)
                };
                lines.push(ShapeLine {
                    text: format!(
                        "      constructs {} · {reads_part} · {writes_part} · patterns {}",
                        f.constructs_count, f.patterns_count
                    ),
                    essential: true,
                });

                if !fields_only {
                    for site in f
                        .construct_sites
                        .iter()
                        .chain(f.read_sites.iter())
                        .chain(f.write_sites.iter())
                        .chain(f.pattern_sites.iter())
                        .chain(f.ambig_sites.iter())
                    {
                        let ev_id = push_site_evidence(
                            root,
                            &mut evidence,
                            &mut snippet_cache,
                            site,
                            &td.name,
                            &f.name,
                        );
                        let ambig_tag = site
                            .ambiguous_k
                            .map(|k| format!("  AMBIGUOUS({k})"))
                            .unwrap_or_default();
                        lines.push(ShapeLine {
                            text: format!(
                                "      {:<9} {}:{} in {}{ambig_tag} [{ev_id}]",
                                site.kind_label, site.file, site.line, site.enclosing_fn
                            ),
                            essential: false,
                        });
                    }
                }
            }
        }

        if !t.variants.is_empty() {
            lines.push(ShapeLine {
                text: format!("  variants ({}):", t.variants.len()),
                essential: true,
            });
            for v in &t.variants {
                let attr_part = if v.attrs.is_empty() {
                    String::new()
                } else {
                    format!("  {}", v.attrs.join(" "))
                };
                lines.push(ShapeLine {
                    text: format!("    {}{attr_part}", v.name),
                    essential: true,
                });
                let pat_part = if v.ambig_patterns_count > 0 {
                    format!(
                        "patterns {} (+{} AMBIGUOUS({}))",
                        v.patterns_count, v.ambig_patterns_count, v.ambig_variant_count
                    )
                } else {
                    format!("patterns {}", v.patterns_count)
                };
                lines.push(ShapeLine {
                    text: format!("      constructs {} · {pat_part}", v.constructs_count),
                    essential: true,
                });

                if !fields_only {
                    for site in v
                        .construct_sites
                        .iter()
                        .chain(v.pattern_sites.iter())
                        .chain(v.ambig_sites.iter())
                    {
                        let ev_id = push_site_evidence(
                            root,
                            &mut evidence,
                            &mut snippet_cache,
                            site,
                            &td.name,
                            &v.name,
                        );
                        let ambig_tag = site
                            .ambiguous_k
                            .map(|k| format!("  AMBIGUOUS({k})"))
                            .unwrap_or_default();
                        lines.push(ShapeLine {
                            text: format!(
                                "      {:<9} {}:{} in {}{ambig_tag} [{ev_id}]",
                                site.kind_label, site.file, site.line, site.enclosing_fn
                            ),
                            essential: false,
                        });
                    }
                }
            }
        }

        if !t.methods.is_empty() {
            lines.push(ShapeLine {
                text: format!("  methods ({}): {}", t.methods.len(), t.methods.join(", ")),
                essential: true,
            });
        }
        if !t.traits.is_empty() {
            lines.push(ShapeLine {
                text: format!("  impls: {}", t.traits.join(", ")),
                essential: true,
            });
        }

        blocks.push(lines);
    }

    let mut not_found_lines = Vec::new();
    for (missing, suggestions) in &lookup.not_found {
        if suggestions.is_empty() {
            not_found_lines.push(format!("not found: {missing} (no matching types in index)"));
        } else {
            not_found_lines.push(format!(
                "not found: {missing} (nearest: {})",
                suggestions.join(", ")
            ));
        }
    }

    (blocks, not_found_lines, evidence)
}

pub(super) fn render_shape_text(
    params: &ShapeParams,
    blocks: &mut [Vec<ShapeLine>],
    not_found_lines: &[String],
    stats: &IndexStats,
    elapsed_ms: u64,
    artifact_handle: Option<&str>,
    artifact_err: Option<&str>,
) -> (String, bool) {
    let header = format!("shape: {}", params.targets.join(", "));
    let mut tail_lines: Vec<String> = Vec::new();
    tail_lines.extend(not_found_lines.iter().cloned());
    tail_lines.extend(format_index_footer(
        stats,
        elapsed_ms,
        artifact_handle,
        artifact_err,
    ));
    let tail_block = tail_lines.join("\n");

    let fixed_len = header.len() + 1 + tail_block.len() + 1;
    let body_budget = params.budget.saturating_sub(fixed_len);
    let mut truncated = fixed_len > params.budget;

    let mut body_sections: Vec<String> = Vec::with_capacity(blocks.len());
    let num_blocks = blocks.len();
    let mut remaining_budget = body_budget;

    for (b_idx, block) in blocks.iter_mut().enumerate() {
        let rem_blocks = (num_blocks - b_idx).max(1);
        let block_budget = remaining_budget / rem_blocks;
        let full_len: usize = block.iter().map(|l| l.text.len() + 1).sum();
        if full_len <= block_budget {
            let text = block
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            remaining_budget = remaining_budget.saturating_sub(text.len() + 1);
            body_sections.push(text);
            continue;
        }

        truncated = true;
        let essential_len: usize = block
            .iter()
            .filter(|l| l.essential)
            .map(|l| l.text.len() + 1)
            .sum();
        let mut kept: Vec<String> = Vec::new();
        let mut used = 0usize;
        let trunc_reserve = 36usize;

        if essential_len + trunc_reserve <= block_budget {
            let mut omitted = 0usize;
            for l in block.iter() {
                let need = l.text.len() + 1;
                if l.essential || used + need + essential_len + trunc_reserve <= block_budget {
                    kept.push(l.text.clone());
                    if !l.essential {
                        used += need;
                    }
                } else {
                    omitted += 1;
                }
            }
            if omitted > 0 {
                kept.push(format!("  ... (+{omitted} more site lines in artifact)"));
            }
        } else {
            let mut omitted = 0usize;
            for (idx, l) in block.iter().enumerate() {
                let need = l.text.len() + 1;
                if idx == 0 || used + need + trunc_reserve <= block_budget {
                    kept.push(l.text.clone());
                    used += need;
                } else {
                    omitted = block.len().saturating_sub(idx);
                    break;
                }
            }
            if omitted > 0 {
                kept.push(format!("  ... (+{omitted} more lines in artifact)"));
            }
        }
        let section_text = kept.join("\n");
        remaining_budget = remaining_budget.saturating_sub(section_text.len() + 1);
        body_sections.push(section_text);
    }

    let mut out = String::new();
    out.push_str(&header);
    if !body_sections.is_empty() {
        out.push('\n');
        out.push_str(&body_sections.join("\n"));
    }
    if !tail_block.is_empty() {
        out.push('\n');
        out.push_str(&tail_block);
    }
    (out, truncated)
}
