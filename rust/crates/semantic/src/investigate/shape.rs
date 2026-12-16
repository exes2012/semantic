use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde_json::{json, Value};

use crate::hub::WorkspaceContext;
use crate::types::AgentResult;

use super::artifact::{
    store_investigation_artifact, CandidateRecord, ResolvedTargetRecord,
};
use super::model::{Def, DefId, DefKind, Occ, OccKind, ReceiverHint};
use super::resolve::{
    def_kind_label, extract_syntactic_type_name, extract_targets_param, is_type_def_kind,
    param_bool, param_str, param_usize, resolve_defs_on_index, suggest_nearest_defs,
    DEFAULT_BUDGET, MAX_BUDGET, MIN_BUDGET,
};
use super::shape_render::{build_evidence_and_lines, render_shape_text};
use super::FactIndex;

pub(super) const AMBIG_TYPE_CUTOFF: usize = 8;
pub(super) const SMALL_TYPE_INLINE_SITE_LIMIT: usize = 8;
pub(super) const MAX_INLINE_SITES_PER_MEMBER: usize = 2;
const MAX_EXACT_SITES_PER_KIND: usize = 3;
const MAX_AMBIG_SITES_PER_FIELD: usize = 2;

#[derive(Debug)]
pub(super) struct ShapeParams {
    pub(super) targets: Vec<String>,
    pub(super) exclude_tests: bool,
    pub(super) budget: usize,
    pub(super) fields_only: bool,
    pub(super) include_sites: bool,
}

#[derive(Clone)]
pub(super) struct SiteInfo {
    pub(super) kind_label: &'static str,
    pub(super) file: String,
    pub(super) line: usize,
    pub(super) enclosing_fn: String,
    pub(super) ambiguous_k: Option<usize>,
}

pub(super) struct FieldShapeData {
    pub(super) name: String,
    pub(super) decl_type: Option<String>,
    pub(super) attrs: Vec<String>,
    pub(super) ambig_type_count: usize,
    pub(super) constructs_count: usize,
    pub(super) reads_count: usize,
    pub(super) ambig_reads_count: usize,
    pub(super) writes_count: usize,
    pub(super) ambig_writes_count: usize,
    pub(super) patterns_count: usize,
    pub(super) construct_sites: Vec<SiteInfo>,
    pub(super) read_sites: Vec<SiteInfo>,
    pub(super) write_sites: Vec<SiteInfo>,
    pub(super) pattern_sites: Vec<SiteInfo>,
    pub(super) ambig_sites: Vec<SiteInfo>,
}

pub(super) struct VariantShapeData {
    pub(super) name: String,
    pub(super) attrs: Vec<String>,
    pub(super) constructs_count: usize,
    pub(super) patterns_count: usize,
    pub(super) ambig_patterns_count: usize,
    pub(super) ambig_variant_count: usize,
    pub(super) construct_sites: Vec<SiteInfo>,
    pub(super) pattern_sites: Vec<SiteInfo>,
    pub(super) ambig_sites: Vec<SiteInfo>,
}

pub(super) struct TypeShapeData {
    pub(super) type_def: Def,
    pub(super) construct_places_count: usize,
    pub(super) fields: Vec<FieldShapeData>,
    pub(super) variants: Vec<VariantShapeData>,
    pub(super) methods: Vec<String>,
    pub(super) traits: Vec<String>,
}

pub(super) struct ShapeLookupOutput {
    pub(super) resolved_records: Vec<ResolvedTargetRecord>,
    pub(super) resolved_types: Vec<TypeShapeData>,
    pub(super) not_found: Vec<(String, Vec<String>)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShapeLineRole {
    Header,
    Field,
    Variant,
    Site,
    Meta,
}

#[derive(Clone)]
pub(super) struct ShapeLine {
    pub(super) text: String,
    pub(super) role: ShapeLineRole,
}

/// Executes `read(view="shape", ...)` against the cached workspace `FactIndex`.
pub(super) async fn run_shape(params: &Value, ctx: &WorkspaceContext) -> AgentResult {
    let parsed = match parse_shape_params(params) {
        Ok(p) => p,
        Err(msg) => return AgentResult::error(msg),
    };

    let started = Instant::now();
    let targets_clone = parsed.targets.clone();
    let exclude_tests = parsed.exclude_tests;

    let (lookup, stats, index_ms) = match super::views::with_workspace_index(
        &ctx.anchor().root,
        move |index| collect_shape_data(index, &targets_clone, exclude_tests),
    )
    .await
    {
        Ok(res) => res,
        Err(msg) => return AgentResult::error(msg),
    };

    let (mut type_blocks, not_found_lines, mut evidence) = build_evidence_and_lines(
        &ctx.anchor().root,
        &lookup,
        parsed.fields_only,
        parsed.include_sites,
    );

    let artifact_res = store_investigation_artifact(
        "shape",
        parsed.targets.clone(),
        lookup.resolved_records,
        std::mem::take(&mut evidence),
    );
    let (artifact_handle, artifact_err) = match artifact_res {
        Ok(h) => (Some(h), None),
        Err(e) => {
            eprintln!("[investigate] {e}");
            (None, Some(e))
        }
    };

    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (rendered, truncated) = render_shape_text(
        &parsed,
        &mut type_blocks,
        &not_found_lines,
        &stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    );

    let summary = if lookup.resolved_types.is_empty() && !lookup.not_found.is_empty() {
        format!(
            "shape ({} target(s), not found)",
            parsed.targets.len()
        )
    } else {
        format!("shape ({} type(s))", lookup.resolved_types.len())
    };

    let mut res = AgentResult::ok(
        summary,
        json!({
            "investigation": true,
            "view": "shape",
            "targets": parsed.targets,
            "resolvedCount": lookup.resolved_types.len(),
            "excludeTests": parsed.exclude_tests,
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

fn parse_shape_params(params: &Value) -> Result<ShapeParams, String> {
    let targets = extract_targets_param(params, "shape", 1, 6, true)?;
    let exclude_tests = param_bool(params, "excludeTests").unwrap_or(true);
    let budget = param_usize(params, "budget")
        .unwrap_or(DEFAULT_BUDGET)
        .clamp(MIN_BUDGET, MAX_BUDGET);
    let include = param_str(params, "include")
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let fields_only = matches!(include.as_str(), "fields" | "summary");
    let include_sites = include == "sites";
    Ok(ShapeParams {
        targets,
        exclude_tests,
        budget,
        fields_only,
        include_sites,
    })
}

fn collect_shape_data(
    index: &FactIndex,
    targets: &[String],
    exclude_tests: bool,
) -> ShapeLookupOutput {
    let mut resolved_records = Vec::with_capacity(targets.len());
    let mut resolved_defs: Vec<&Def> = Vec::new();
    let mut seen_type_ids: HashSet<DefId> = HashSet::new();
    let mut not_found = Vec::new();

    for raw in targets {
        let cands = resolve_defs_on_index(index, raw, is_type_def_kind, exclude_tests);
        if cands.is_empty() {
            let suggestions =
                suggest_nearest_defs(index, raw, is_type_def_kind, exclude_tests, 5);
            resolved_records.push(ResolvedTargetRecord {
                target: raw.clone(),
                resolved: false,
                candidates: Vec::new(),
            });
            not_found.push((raw.clone(), suggestions));
        } else {
            let cand_records = cands
                .iter()
                .map(|d| CandidateRecord {
                    label: d.qualified.clone(),
                    kind: def_kind_label(d.kind).to_string(),
                    file: d.file.clone(),
                    line: d.line,
                })
                .collect();
            resolved_records.push(ResolvedTargetRecord {
                target: raw.clone(),
                resolved: true,
                candidates: cand_records,
            });
            for d in cands {
                if seen_type_ids.insert(d.id) {
                    resolved_defs.push(d);
                }
            }
        }
    }

    if resolved_defs.is_empty() {
        return ShapeLookupOutput {
            resolved_records,
            resolved_types: Vec::new(),
            not_found,
        };
    }

    // Count how many indexed types declare each field/variant name (respecting exclude_tests),
    // and build `(ContainerType, FieldName) -> SyntacticBaseType` for chained field attribution.
    let mut field_type_counts: HashMap<&str, usize> = HashMap::new();
    let mut variant_enum_counts: HashMap<&str, usize> = HashMap::new();
    let mut field_decl_types: HashMap<(&str, &str), String> = HashMap::new();
    for d in index.defs() {
        if exclude_tests && d.test {
            continue;
        }
        if matches!(d.kind, DefKind::Field | DefKind::Property) {
            *field_type_counts.entry(d.name.as_str()).or_insert(0) += 1;
            if let (Some(container), Some(dt)) = (d.container.as_deref(), d.decl_type.as_deref()) {
                if let Some(base) = extract_syntactic_type_name(dt, Some(container)) {
                    field_decl_types
                        .entry((container, d.name.as_str()))
                        .or_insert(base);
                }
            }
        } else if d.kind == DefKind::Variant {
            *variant_enum_counts.entry(d.name.as_str()).or_insert(0) += 1;
        }
    }

    // Collect relevant type/field/variant names to filter a single scan of Construct/Pattern/Variant occs.
    let target_type_names: HashSet<&str> = resolved_defs.iter().map(|d| d.name.as_str()).collect();
    let mut target_field_names: HashSet<&str> = HashSet::new();
    let mut target_variant_names: HashSet<&str> = HashSet::new();

    for d in index.defs() {
        if exclude_tests && d.test {
            continue;
        }
        let Some(container) = d.container.as_deref() else {
            continue;
        };
        if !target_type_names.contains(container) {
            continue;
        }
        if matches!(d.kind, DefKind::Field | DefKind::Property) {
            target_field_names.insert(d.name.as_str());
        } else if d.kind == DefKind::Variant {
            target_variant_names.insert(d.name.as_str());
        }
    }

    let mut type_construct_places: HashMap<&str, HashSet<(&str, usize)>> = HashMap::new();
    let mut construct_by_type_and_field: HashMap<(&str, &str), Vec<&Occ>> = HashMap::new();
    let mut pattern_by_type_and_field: HashMap<(&str, &str), Vec<&Occ>> = HashMap::new();
    let mut variant_constructs: HashMap<&str, Vec<&Occ>> = HashMap::new();
    let mut variant_patterns: HashMap<&str, Vec<&Occ>> = HashMap::new();

    for occ_list in index.occs_by_def() {
        for occ in occ_list {
            if exclude_tests && occ.test {
                continue;
            }
            if let Some(enc) = index.def(occ.enclosing_def) {
                if exclude_tests && enc.test {
                    continue;
                }
            }
            match occ.kind {
                OccKind::Construct => {
                    if target_type_names.contains(occ.name.as_str()) {
                        type_construct_places
                            .entry(occ.name.as_str())
                            .or_default()
                            .insert((occ.file.as_str(), occ.line));
                        if !occ.construct_fields.is_empty() {
                            for cf in &occ.construct_fields {
                                if target_field_names.contains(cf.as_str()) {
                                    construct_by_type_and_field
                                        .entry((occ.name.as_str(), cf.as_str()))
                                        .or_default()
                                        .push(occ);
                                }
                            }
                        }
                    }
                    if target_variant_names.contains(occ.name.as_str()) {
                        variant_constructs
                            .entry(occ.name.as_str())
                            .or_default()
                            .push(occ);
                    }
                }
                OccKind::Pattern => {
                    if !occ.construct_fields.is_empty() && target_type_names.contains(occ.name.as_str())
                    {
                        for cf in &occ.construct_fields {
                            if target_field_names.contains(cf.as_str()) {
                                pattern_by_type_and_field
                                    .entry((occ.name.as_str(), cf.as_str()))
                                    .or_default()
                                    .push(occ);
                            }
                        }
                    }
                    if target_variant_names.contains(occ.name.as_str()) {
                        variant_patterns
                            .entry(occ.name.as_str())
                            .or_default()
                            .push(occ);
                    }
                }
                OccKind::Call | OccKind::TypeUse | OccKind::FieldRead => {
                    if target_variant_names.contains(occ.name.as_str()) && occ.qualifier.is_some() {
                        variant_constructs
                            .entry(occ.name.as_str())
                            .or_default()
                            .push(occ);
                    }
                }
                OccKind::FieldWrite | OccKind::Literal => {}
            }
        }
    }

    let mut resolved_types = Vec::with_capacity(resolved_defs.len());
    for type_def in resolved_defs {
        let mut declared_fields: Vec<&Def> = Vec::new();
        let mut declared_variants: Vec<&Def> = Vec::new();
        let mut method_names: Vec<String> = Vec::new();
        let mut seen_methods: HashSet<String> = HashSet::new();

        for d in index.defs() {
            if exclude_tests && d.test {
                continue;
            }
            if d.container.as_deref() != Some(type_def.name.as_str()) {
                continue;
            }
            match d.kind {
                DefKind::Field | DefKind::Property
                    if d.file == type_def.file
                        && d.line >= type_def.line
                        && d.line <= type_def.end_line =>
                {
                    declared_fields.push(d);
                }
                DefKind::Variant
                    if d.file == type_def.file
                        && d.line >= type_def.line
                        && d.line <= type_def.end_line =>
                {
                    declared_variants.push(d);
                }
                DefKind::Method if seen_methods.insert(d.name.clone()) => {
                    method_names.push(d.name.clone());
                }
                _ => {}
            }
        }

        declared_fields.sort_by_key(|d| d.line);
        declared_variants.sort_by_key(|d| d.line);

        let mut fields_data = Vec::with_capacity(declared_fields.len());
        for fdef in declared_fields {
            fields_data.push(build_field_shape(
                index,
                type_def,
                fdef,
                exclude_tests,
                field_type_counts.get(fdef.name.as_str()).copied().unwrap_or(1).max(1),
                &field_decl_types,
                construct_by_type_and_field
                    .get(&(type_def.name.as_str(), fdef.name.as_str()))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                pattern_by_type_and_field
                    .get(&(type_def.name.as_str(), fdef.name.as_str()))
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            ));
        }

        let mut variants_data = Vec::with_capacity(declared_variants.len());
        for vdef in declared_variants {
            variants_data.push(build_variant_shape(
                index,
                type_def,
                vdef,
                variant_enum_counts.get(vdef.name.as_str()).copied().unwrap_or(1).max(1),
                variant_constructs
                    .get(vdef.name.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                variant_patterns
                    .get(vdef.name.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            ));
        }

        let construct_places_count = if type_def.kind == DefKind::Enum && fields_data.is_empty() {
            variants_data.iter().map(|v| v.constructs_count).sum()
        } else {
            type_construct_places
                .get(type_def.name.as_str())
                .map(HashSet::len)
                .unwrap_or(0)
        };

        let mut traits = Vec::new();
        let mut seen_traits = HashSet::new();
        for tr in index.impl_traits_for(&type_def.name, exclude_tests) {
            if seen_traits.insert(tr.trait_name.clone()) {
                traits.push(tr.trait_name.clone());
            }
        }

        resolved_types.push(TypeShapeData {
            type_def: type_def.clone(),
            construct_places_count,
            fields: fields_data,
            variants: variants_data,
            methods: method_names,
            traits,
        });
    }

    ShapeLookupOutput {
        resolved_records,
        resolved_types,
        not_found,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_field_shape(
    index: &FactIndex,
    type_def: &Def,
    fdef: &Def,
    exclude_tests: bool,
    k: usize,
    field_decl_types: &HashMap<(&str, &str), String>,
    construct_occs: &[&Occ],
    pattern_occs: &[&Occ],
) -> FieldShapeData {
    let constructs_count = construct_occs.len();
    let patterns_count = pattern_occs.len();

    let construct_sites = to_sorted_sites(index, "construct", construct_occs, None, MAX_EXACT_SITES_PER_KIND);
    let pattern_sites = to_sorted_sites(index, "pattern", pattern_occs, None, MAX_EXACT_SITES_PER_KIND);

    let rw_occs = index.occurrences_of_name(&fdef.name, &[OccKind::FieldRead, OccKind::FieldWrite]);
    let mut exact_reads: Vec<&Occ> = Vec::new();
    let mut ambig_reads: Vec<&Occ> = Vec::new();
    let mut exact_writes: Vec<&Occ> = Vec::new();
    let mut ambig_writes: Vec<&Occ> = Vec::new();

    for occ in rw_occs {
        if exclude_tests && occ.test {
            continue;
        }
        let enc = index.def(occ.enclosing_def);
        if exclude_tests && enc.is_some_and(|e| e.test) {
            continue;
        }
        if let Some(recv_ty) = resolve_occ_receiver_type(occ, index, field_decl_types) {
            if recv_ty == type_def.name {
                if occ.kind == OccKind::FieldWrite {
                    exact_writes.push(occ);
                } else {
                    exact_reads.push(occ);
                }
            }
            // Syntactically belongs to `recv_ty`, either this type or a sibling type.
            continue;
        }

        if k <= 1 {
            if occ.kind == OccKind::FieldWrite {
                exact_writes.push(occ);
            } else {
                exact_reads.push(occ);
            }
        } else if occ.kind == OccKind::FieldWrite {
            ambig_writes.push(occ);
        } else {
            ambig_reads.push(occ);
        }
    }

    let reads_count = exact_reads.len();
    let ambig_reads_count = ambig_reads.len();
    let writes_count = exact_writes.len();
    let ambig_writes_count = ambig_writes.len();

    let read_sites = to_sorted_sites(index, "read", &exact_reads, None, MAX_EXACT_SITES_PER_KIND);
    let write_sites = to_sorted_sites(index, "write", &exact_writes, None, MAX_EXACT_SITES_PER_KIND);

    // Cap ambiguous sites per field at MAX_AMBIG_SITES_PER_FIELD (preferring writes + reads).
    let mut ambig_sites = Vec::new();
    if k > 1 {
        let write_cap = if !ambig_reads.is_empty() && !ambig_writes.is_empty() {
            1
        } else {
            MAX_AMBIG_SITES_PER_FIELD
        };
        ambig_sites.extend(to_sorted_sites(
            index,
            "write?",
            &ambig_writes,
            Some(k),
            write_cap,
        ));
        let rem = MAX_AMBIG_SITES_PER_FIELD.saturating_sub(ambig_sites.len());
        if rem > 0 {
            ambig_sites.extend(to_sorted_sites(
                index,
                "read?",
                &ambig_reads,
                Some(k),
                rem,
            ));
        }
    }

    FieldShapeData {
        name: fdef.name.clone(),
        decl_type: fdef.decl_type.clone(),
        attrs: fdef.attrs.clone(),
        ambig_type_count: k,
        constructs_count,
        reads_count,
        ambig_reads_count,
        writes_count,
        ambig_writes_count,
        patterns_count,
        construct_sites,
        read_sites,
        write_sites,
        pattern_sites,
        ambig_sites,
    }
}

fn build_variant_shape(
    index: &FactIndex,
    enum_def: &Def,
    vdef: &Def,
    k: usize,
    raw_constructs: &[&Occ],
    raw_patterns: &[&Occ],
) -> VariantShapeData {
    let mut exact_constructs: Vec<&Occ> = Vec::new();
    for &occ in raw_constructs {
        let qual_matches = qualifier_matches_type(occ.qualifier.as_deref(), &enum_def.name);
        if qual_matches || (occ.qualifier.is_none() && k <= 1 && occ.kind == OccKind::Construct) {
            exact_constructs.push(occ);
        }
    }

    let mut exact_patterns: Vec<&Occ> = Vec::new();
    let mut ambig_patterns: Vec<&Occ> = Vec::new();
    for &occ in raw_patterns {
        if qualifier_matches_type(occ.qualifier.as_deref(), &enum_def.name) {
            exact_patterns.push(occ);
        } else if occ.qualifier.is_none() {
            if k <= 1 {
                exact_patterns.push(occ);
            } else {
                ambig_patterns.push(occ);
            }
        }
    }

    let constructs_count = exact_constructs.len();
    let patterns_count = exact_patterns.len();
    let ambig_patterns_count = ambig_patterns.len();

    let construct_sites = to_sorted_sites(
        index,
        "construct",
        &exact_constructs,
        None,
        MAX_EXACT_SITES_PER_KIND,
    );
    let pattern_sites = to_sorted_sites(
        index,
        "pattern",
        &exact_patterns,
        None,
        MAX_EXACT_SITES_PER_KIND,
    );
    let ambig_sites = if k > 1 {
        to_sorted_sites(
            index,
            "pattern?",
            &ambig_patterns,
            Some(k),
            MAX_AMBIG_SITES_PER_FIELD,
        )
    } else {
        Vec::new()
    };

    VariantShapeData {
        name: vdef.name.clone(),
        attrs: vdef.attrs.clone(),
        constructs_count,
        patterns_count,
        ambig_patterns_count,
        ambig_variant_count: k,
        construct_sites,
        pattern_sites,
        ambig_sites,
    }
}

fn resolve_occ_receiver_type(
    occ: &Occ,
    index: &FactIndex,
    field_decl_types: &HashMap<(&str, &str), String>,
) -> Option<String> {
    match occ.receiver_hint.as_deref() {
        Some(ReceiverHint::Exact(ty)) => Some(ty.clone()),
        Some(ReceiverHint::Chain { base_type, fields }) => {
            let mut cur = base_type.as_str();
            for fname in fields {
                cur = field_decl_types.get(&(cur, fname.as_str()))?.as_str();
            }
            Some(cur.to_string())
        }
        None => {
            if matches!(occ.qualifier.as_deref(), Some("self" | "this")) {
                return index
                    .def(occ.enclosing_def)
                    .and_then(|d| d.container.clone());
            }
            None
        }
    }
}

fn qualifier_matches_type(qual: Option<&str>, type_name: &str) -> bool {
    let Some(q) = qual.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let clean = q.split('<').next().unwrap_or(q).trim();
    clean == type_name
        || clean.ends_with(&format!("::{type_name}"))
        || clean.ends_with(&format!(".{type_name}"))
}

fn to_sorted_sites(
    index: &FactIndex,
    kind_label: &'static str,
    occs: &[&Occ],
    ambiguous_k: Option<usize>,
    limit: usize,
) -> Vec<SiteInfo> {
    if occs.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut items: Vec<SiteInfo> = occs
        .iter()
        .map(|occ| {
            let enc = index
                .def(occ.enclosing_def)
                .map(|d| d.qualified.clone())
                .unwrap_or_else(|| "<unknown>".to_string());
            SiteInfo {
                kind_label,
                file: occ.file.clone(),
                line: occ.line,
                enclosing_fn: enc,
                ambiguous_k,
            }
        })
        .collect();
    items.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.enclosing_fn.cmp(&b.enclosing_fn))
    });
    items.dedup_by(|a, b| a.file == b.file && a.line == b.line && a.enclosing_fn == b.enclosing_fn);
    items.truncate(limit);
    items
}
