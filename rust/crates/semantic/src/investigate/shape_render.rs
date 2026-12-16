use std::collections::{HashMap, HashSet};
use std::path::Path;

use super::artifact::{extract_source_window, EvidenceRecord};
use super::model::{ConfigTok, Def, DefKind, IndexStats};
use super::resolve::{clip_chars, def_kind_label, format_index_footer};
use super::shape::{
    FieldShapeData, ShapeLine, ShapeLineRole, ShapeLookupOutput, ShapeParams, SiteInfo,
    VariantShapeData, AMBIG_TYPE_CUTOFF, MAX_INLINE_SITES_PER_MEMBER,
    SMALL_TYPE_INLINE_SITE_LIMIT,
};
use super::shape_consts::format_config_tok_label;

const MAX_DEFERRED_EXACT_SITES_PER_KIND: usize = 2;

fn plural(n: usize, singular: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {singular}s")
    }
}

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

#[derive(Clone)]
struct DeferredEvidence {
    kind: String,
    confidence: String,
    label: String,
    file: String,
    line: usize,
    with_snippet: bool,
}

fn select_field_inline_sites(f: &FieldShapeData, limit: usize) -> Vec<&SiteInfo> {
    let buckets: [&[SiteInfo]; 4] = [
        &f.write_sites,
        &f.read_sites,
        &f.construct_sites,
        &f.pattern_sites,
    ];
    select_round_robin_sites(&buckets, limit)
}

fn select_variant_inline_sites(v: &VariantShapeData, limit: usize) -> Vec<&SiteInfo> {
    let buckets: [&[SiteInfo]; 2] = [&v.construct_sites, &v.pattern_sites];
    select_round_robin_sites(&buckets, limit)
}

fn select_round_robin_sites<'a>(buckets: &[&'a [SiteInfo]], limit: usize) -> Vec<&'a SiteInfo> {
    let mut picked: Vec<&'a SiteInfo> = Vec::with_capacity(limit);
    let mut seen: HashSet<(&str, usize, &str)> = HashSet::new();
    let max_depth = buckets.iter().map(|b| b.len()).max().unwrap_or(0);
    for depth in 0..max_depth {
        for bucket in buckets {
            if let Some(site) = bucket.get(depth) {
                let key = (site.file.as_str(), site.line, site.kind_label);
                if seen.insert(key) {
                    picked.push(site);
                    if picked.len() >= limit {
                        return picked;
                    }
                }
            }
        }
    }
    picked
}

pub(super) fn build_evidence_and_lines(
    root: &Path,
    lookup: &ShapeLookupOutput,
    fields_only: bool,
    include_sites: bool,
    include_consts: bool,
) -> (Vec<Vec<ShapeLine>>, Vec<String>, Vec<EvidenceRecord>) {
    let mut evidence: Vec<EvidenceRecord> = Vec::new();
    let mut deferred: Vec<DeferredEvidence> = Vec::new();
    let mut snippet_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut blocks: Vec<Vec<ShapeLine>> = Vec::with_capacity(
        lookup.resolved_types.len() + lookup.config_targets.len() + 1,
    );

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

        let member_summary = if include_consts {
            if td.kind == DefKind::Enum && !t.variants.is_empty() && t.consts.is_empty() {
                plural(t.variants.len(), "variant")
            } else if !t.variants.is_empty() && !t.consts.is_empty() {
                format!(
                    "{} · {}",
                    plural(t.consts.len(), "const"),
                    plural(t.variants.len(), "variant")
                )
            } else {
                plural(t.consts.len(), "const")
            }
        } else if td.kind == DefKind::Enum && t.fields.is_empty() {
            plural(t.variants.len(), "variant")
        } else if t.fields.is_empty() && t.variants.is_empty() && !t.consts.is_empty() {
            plural(t.consts.len(), "const")
        } else if !t.consts.is_empty() {
            format!(
                "{} · {}",
                plural(t.fields.len(), "field"),
                plural(t.consts.len(), "const")
            )
        } else {
            plural(t.fields.len(), "field")
        };
        let member_count = if !t.fields.is_empty() {
            t.fields.len()
        } else {
            t.variants.len()
        };
        let show_sites = !fields_only
            && !include_consts
            && (include_sites || member_count <= SMALL_TYPE_INLINE_SITE_LIMIT);

        lines.push(ShapeLine {
            text: format!(
                "{kind_str} {}  {}:{}-{}  {member_summary} · constructed in {} · {}  [{def_ev_id}]",
                td.qualified,
                td.file,
                td.line,
                td.end_line,
                plural(t.construct_places_count, "place"),
                plural(t.methods.len(), "impl method"),
            ),
            role: ShapeLineRole::Header,
        });
        if !include_consts && td.attrs.iter().any(|a| a.starts_with('@')) {
            lines.push(ShapeLine {
                text: format!("  attrs: {}", clip_chars(&td.attrs.join(" "), 160)),
                role: ShapeLineRole::Meta,
            });
        }

        for c in &t.consts {
            lines.push(render_const_line(
                root,
                &c.def,
                false,
                &mut evidence,
                &mut snippet_cache,
            ));
        }

        let per_kind_artifact_cap = if t.fields.len() > 20 {
            MAX_DEFERRED_EXACT_SITES_PER_KIND
        } else {
            usize::MAX
        };

        for f in if include_consts { &[][..] } else { &t.fields[..] } {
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
            let unattributed = f.ambig_reads_count + f.ambig_writes_count;
            let tail = if f.ambig_type_count > AMBIG_TYPE_CUTOFF {
                "  ~common name".to_string()
            } else if unattributed > 0 {
                format!(" (+{unattributed} unattributed)")
            } else {
                String::new()
            };
            lines.push(ShapeLine {
                text: format!(
                    "  {}{ty_part}{attr_part}  c{} r{} w{} p{}{tail}",
                    f.name, f.constructs_count, f.reads_count, f.writes_count, f.patterns_count
                ),
                role: ShapeLineRole::Field,
            });

            let inline_sites = if show_sites {
                select_field_inline_sites(f, MAX_INLINE_SITES_PER_MEMBER)
            } else {
                Vec::new()
            };
            let mut inline_keys: HashSet<(String, usize, &'static str)> = HashSet::new();
            for site in inline_sites {
                inline_keys.insert((site.file.clone(), site.line, site.kind_label));
                let ev_id = push_site_evidence(
                    root,
                    &mut evidence,
                    &mut snippet_cache,
                    site,
                    &td.name,
                    &f.name,
                );
                lines.push(ShapeLine {
                    text: format!(
                        "    {:<9} {}:{} in {} [{ev_id}]",
                        site.kind_label, site.file, site.line, site.enclosing_fn
                    ),
                    role: ShapeLineRole::Site,
                });
            }

            // Record non-inline exact sites and all ambiguous sites/summaries to artifact.
            for bucket in [
                &f.write_sites,
                &f.read_sites,
                &f.construct_sites,
                &f.pattern_sites,
            ] {
                for site in bucket.iter().take(per_kind_artifact_cap) {
                    if inline_keys.contains(&(site.file.clone(), site.line, site.kind_label)) {
                        continue;
                    }
                    deferred.push(DeferredEvidence {
                        kind: site.kind_label.to_string(),
                        confidence: "SYNTACTIC".to_string(),
                        label: format!(
                            "{}::{} {} in {}",
                            td.name, f.name, site.kind_label, site.enclosing_fn
                        ),
                        file: site.file.clone(),
                        line: site.line,
                        with_snippet: true,
                    });
                }
            }
            if unattributed > 0 {
                let cutoff_tag = if f.ambig_type_count > AMBIG_TYPE_CUTOFF {
                    " [cutoff >8]"
                } else {
                    ""
                };
                deferred.push(DeferredEvidence {
                    kind: "ambiguous-summary".to_string(),
                    confidence: format!("AMBIGUOUS({})", f.ambig_type_count),
                    label: format!(
                        "{}::{}: {} unattributed read(s), {} unattributed write(s) across {} types{cutoff_tag}",
                        td.name,
                        f.name,
                        f.ambig_reads_count,
                        f.ambig_writes_count,
                        f.ambig_type_count
                    ),
                    file: td.file.clone(),
                    line: td.line,
                    with_snippet: false,
                });
                for site in &f.ambig_sites {
                    deferred.push(DeferredEvidence {
                        kind: site.kind_label.trim_end_matches('?').to_string(),
                        confidence: format!("AMBIGUOUS({})", f.ambig_type_count),
                        label: format!(
                            "{}::{} {} in {}",
                            td.name, f.name, site.kind_label, site.enclosing_fn
                        ),
                        file: site.file.clone(),
                        line: site.line,
                        with_snippet: true,
                    });
                }
            }
        }

        for v in &t.variants {
            let val_part = v
                .value
                .as_deref()
                .map(|val| format!(" = {}", clip_chars(val, 60)))
                .unwrap_or_default();
            let attr_part = if v.attrs.is_empty() {
                String::new()
            } else {
                format!("  {}", v.attrs.join(" "))
            };
            let tail = if v.ambig_variant_count > AMBIG_TYPE_CUTOFF {
                "  ~common name".to_string()
            } else if v.ambig_patterns_count > 0 {
                format!(" (+{} unattributed)", v.ambig_patterns_count)
            } else {
                String::new()
            };
            lines.push(ShapeLine {
                text: format!(
                    "  {}{val_part}{attr_part}  c{} p{}{tail}",
                    v.name, v.constructs_count, v.patterns_count
                ),
                role: ShapeLineRole::Variant,
            });

            let inline_sites = if show_sites {
                select_variant_inline_sites(v, MAX_INLINE_SITES_PER_MEMBER)
            } else {
                Vec::new()
            };
            let mut inline_keys: HashSet<(String, usize, &'static str)> = HashSet::new();
            for site in inline_sites {
                inline_keys.insert((site.file.clone(), site.line, site.kind_label));
                let ev_id = push_site_evidence(
                    root,
                    &mut evidence,
                    &mut snippet_cache,
                    site,
                    &td.name,
                    &v.name,
                );
                lines.push(ShapeLine {
                    text: format!(
                        "    {:<9} {}:{} in {} [{ev_id}]",
                        site.kind_label, site.file, site.line, site.enclosing_fn
                    ),
                    role: ShapeLineRole::Site,
                });
            }

            for site in v.construct_sites.iter().chain(v.pattern_sites.iter()) {
                if inline_keys.contains(&(site.file.clone(), site.line, site.kind_label)) {
                    continue;
                }
                deferred.push(DeferredEvidence {
                    kind: site.kind_label.to_string(),
                    confidence: "SYNTACTIC".to_string(),
                    label: format!(
                        "{}::{} {} in {}",
                        td.name, v.name, site.kind_label, site.enclosing_fn
                    ),
                    file: site.file.clone(),
                    line: site.line,
                    with_snippet: true,
                });
            }
            for site in &v.ambig_sites {
                deferred.push(DeferredEvidence {
                    kind: site.kind_label.trim_end_matches('?').to_string(),
                    confidence: format!("AMBIGUOUS({})", v.ambig_variant_count),
                    label: format!(
                        "{}::{} {} in {}",
                        td.name, v.name, site.kind_label, site.enclosing_fn
                    ),
                    file: site.file.clone(),
                    line: site.line,
                    with_snippet: true,
                });
            }
        }

        if !include_consts && !t.methods.is_empty() {
            lines.push(ShapeLine {
                text: format!("  methods ({}): {}", t.methods.len(), t.methods.join(", ")),
                role: ShapeLineRole::Meta,
            });
        }
        if !include_consts && !t.traits.is_empty() {
            lines.push(ShapeLine {
                text: format!("  impls: {}", t.traits.join(", ")),
                role: ShapeLineRole::Meta,
            });
        }
        for tok in &t.config_hits {
            lines.push(render_config_hit_line(
                root,
                tok,
                true,
                &mut evidence,
                &mut snippet_cache,
            ));
        }

        blocks.push(lines);
    }

    if !lookup.standalone_consts.is_empty() {
        let mut const_lines = Vec::with_capacity(lookup.standalone_consts.len());
        for c in &lookup.standalone_consts {
            const_lines.push(render_const_line(
                root,
                &c.def,
                true,
                &mut evidence,
                &mut snippet_cache,
            ));
        }
        blocks.push(const_lines);
    }

    for cfg in &lookup.config_targets {
        let mut cfg_lines = Vec::with_capacity(cfg.hits.len() + 1);
        cfg_lines.push(ShapeLine {
            text: format!("config: {}  (HEURISTIC)", cfg.target),
            role: ShapeLineRole::Header,
        });
        for tok in &cfg.hits {
            cfg_lines.push(render_config_hit_line(
                root,
                tok,
                false,
                &mut evidence,
                &mut snippet_cache,
            ));
        }
        blocks.push(cfg_lines);
    }

    // Append hidden & ambiguous artifact-only evidence after inline [E<n>] IDs.
    for item in deferred {
        let ev_id = format!("E{}", evidence.len() + 1);
        let ctx = if item.with_snippet {
            extract_source_window(root, &item.file, item.line, 3, &mut snippet_cache)
        } else {
            None
        };
        evidence.push(EvidenceRecord {
            id: ev_id,
            kind: item.kind,
            confidence: item.confidence,
            label: item.label,
            file: item.file,
            line: item.line,
            context: ctx,
            target_file: None,
            target_line: None,
            target_context: None,
        });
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

fn render_const_line(
    root: &Path,
    def: &Def,
    use_qualified: bool,
    evidence: &mut Vec<EvidenceRecord>,
    snippet_cache: &mut HashMap<String, Vec<String>>,
) -> ShapeLine {
    let ev_id = format!("E{}", evidence.len() + 1);
    let ctx = extract_source_window(root, &def.file, def.line, 3, snippet_cache);
    evidence.push(EvidenceRecord {
        id: ev_id.clone(),
        kind: def_kind_label(def.kind).to_string(),
        confidence: "SYNTACTIC".to_string(),
        label: def.qualified.clone(),
        file: def.file.clone(),
        line: def.line,
        context: ctx,
        target_file: None,
        target_line: None,
        target_context: None,
    });
    let indent = if use_qualified { "" } else { "  " };
    let label = if use_qualified {
        &def.qualified
    } else {
        &def.name
    };
    let ty_part = def
        .decl_type
        .as_deref()
        .map(|ty| format!(": {ty}"))
        .unwrap_or_default();
    let val_part = def
        .value
        .as_deref()
        .map(|v| format!(" = {}", clip_chars(v, 60)))
        .unwrap_or_default();
    let static_tag = if def.kind == DefKind::Static {
        "  (static)"
    } else {
        ""
    };
    ShapeLine {
        text: format!(
            "{indent}{label}{ty_part}{val_part}  {}:{}-{}{static_tag}  [{ev_id}]",
            def.file, def.line, def.end_line
        ),
        role: ShapeLineRole::Field,
    }
}

fn render_config_hit_line(
    root: &Path,
    tok: &ConfigTok,
    with_prefix: bool,
    evidence: &mut Vec<EvidenceRecord>,
    snippet_cache: &mut HashMap<String, Vec<String>>,
) -> ShapeLine {
    let ev_id = format!("E{}", evidence.len() + 1);
    let label = format_config_tok_label(tok);
    let ctx = extract_source_window(root, &tok.file, tok.line, 3, snippet_cache);
    evidence.push(EvidenceRecord {
        id: ev_id.clone(),
        kind: "ConfigKey".to_string(),
        confidence: "HEURISTIC".to_string(),
        label: label.clone(),
        file: tok.file.clone(),
        line: tok.line,
        context: ctx,
        target_file: None,
        target_line: None,
        target_context: None,
    });
    let text = if with_prefix {
        format!(
            "  config (HEURISTIC)  {}:{}  {label}  [{ev_id}]",
            tok.file, tok.line
        )
    } else {
        format!("  {}:{}  {label}  [{ev_id}]", tok.file, tok.line)
    };
    ShapeLine {
        text,
        role: ShapeLineRole::Meta,
    }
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
        let non_site_len: usize = block
            .iter()
            .filter(|l| l.role != ShapeLineRole::Site)
            .map(|l| l.text.len() + 1)
            .sum();
        let mut kept: Vec<String> = Vec::new();
        let trunc_reserve = 42usize;

        if non_site_len + trunc_reserve <= block_budget {
            let mut site_budget = block_budget.saturating_sub(non_site_len + trunc_reserve);
            let mut omitted_sites = 0usize;
            for l in block.iter() {
                if l.role != ShapeLineRole::Site {
                    kept.push(l.text.clone());
                } else if l.text.len() < site_budget {
                    kept.push(l.text.clone());
                    site_budget -= l.text.len() + 1;
                } else {
                    omitted_sites += 1;
                }
            }
            if omitted_sites > 0 {
                kept.push(format!("  ... (+{omitted_sites} more site lines in artifact)"));
            }
        } else {
            let mut used = 0usize;
            let mut omitted_start = block.len();
            for (idx, l) in block.iter().enumerate() {
                let need = l.text.len() + 1;
                if idx == 0 || used + need + trunc_reserve <= block_budget {
                    kept.push(l.text.clone());
                    used += need;
                } else {
                    omitted_start = idx;
                    break;
                }
            }
            if omitted_start < block.len() {
                let omitted_fields = block[omitted_start..]
                    .iter()
                    .filter(|l| matches!(l.role, ShapeLineRole::Field | ShapeLineRole::Variant))
                    .count();
                if omitted_fields > 0 {
                    kept.push(format!("  ... (+{omitted_fields} more fields in artifact)"));
                } else {
                    let omitted_total = block.len().saturating_sub(omitted_start);
                    kept.push(format!("  ... (+{omitted_total} more lines in artifact)"));
                }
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
