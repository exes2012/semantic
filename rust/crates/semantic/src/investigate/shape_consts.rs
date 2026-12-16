use std::collections::HashSet;

use crate::routing::split_file_symbol;

use super::artifact::{CandidateRecord, ResolvedTargetRecord};
use super::model::{ConfigTok, Def, DefId, DefKind};
use super::resolve::{
    def_kind_label, is_type_def_kind, resolve_defs_on_index, suggest_nearest_defs,
};
use super::{is_stop_name, normalize_ident, FactIndex};

pub(super) const MAX_CONFIG_HITS_PER_TARGET: usize = 3;

pub(super) struct ConstShapeData {
    pub(super) def: Def,
}

pub(super) struct ConfigHitData {
    pub(super) target: String,
    pub(super) hits: Vec<ConfigTok>,
}

pub(super) struct ResolvedShapeTargets<'a> {
    pub(super) resolved_records: Vec<ResolvedTargetRecord>,
    pub(super) resolved_defs: Vec<&'a Def>,
    pub(super) type_config_hits: Vec<Vec<ConfigTok>>,
    pub(super) standalone_consts: Vec<ConstShapeData>,
    pub(super) config_targets: Vec<ConfigHitData>,
    pub(super) not_found: Vec<(String, Vec<String>)>,
}

pub(super) fn is_shape_def_kind(kind: DefKind) -> bool {
    is_type_def_kind(kind) || matches!(kind, DefKind::Const | DefKind::Static)
}

pub(super) fn resolve_shape_targets<'a>(
    index: &'a FactIndex,
    targets: &[String],
    exclude_tests: bool,
    include_consts: bool,
) -> ResolvedShapeTargets<'a> {
    let mut resolved_records = Vec::with_capacity(targets.len());
    let mut resolved_defs: Vec<&'a Def> = Vec::new();
    let mut type_config_hits: Vec<Vec<ConfigTok>> = Vec::new();
    let mut standalone_consts: Vec<ConstShapeData> = Vec::new();
    let mut config_targets: Vec<ConfigHitData> = Vec::new();
    let mut seen_def_ids: HashSet<DefId> = HashSet::new();
    let mut not_found = Vec::new();

    for raw in targets {
        let mut cands = resolve_defs_on_index(index, raw, is_shape_def_kind, exclude_tests);
        if cands.is_empty() && include_consts {
            cands = resolve_module_consts(index, raw, exclude_tests);
        }

        let cfg_hits = if cands.is_empty() || should_attach_config_to_resolved(raw) {
            collect_config_hits_for_target(index, raw)
        } else {
            Vec::new()
        };

        if cands.is_empty() && cfg_hits.is_empty() {
            let suggestions =
                suggest_nearest_defs(index, raw, is_shape_def_kind, exclude_tests, 5);
            resolved_records.push(ResolvedTargetRecord {
                target: raw.clone(),
                resolved: false,
                candidates: Vec::new(),
            });
            not_found.push((raw.clone(), suggestions));
            continue;
        }

        let mut cand_records: Vec<CandidateRecord> = cands
            .iter()
            .map(|d| CandidateRecord {
                label: d.qualified.clone(),
                kind: def_kind_label(d.kind).to_string(),
                file: d.file.clone(),
                line: d.line,
            })
            .collect();
        if cands.is_empty() {
            for tok in &cfg_hits {
                cand_records.push(CandidateRecord {
                    label: format_config_tok_label(tok),
                    kind: "ConfigKey".to_string(),
                    file: tok.file.clone(),
                    line: tok.line,
                });
            }
        }
        resolved_records.push(ResolvedTargetRecord {
            target: raw.clone(),
            resolved: true,
            candidates: cand_records,
        });

        let mut had_type = false;
        for d in cands {
            if !seen_def_ids.insert(d.id) {
                continue;
            }
            if is_type_def_kind(d.kind) {
                resolved_defs.push(d);
                type_config_hits.push(if !had_type {
                    had_type = true;
                    cfg_hits.clone()
                } else {
                    Vec::new()
                });
            } else {
                standalone_consts.push(ConstShapeData { def: d.clone() });
            }
        }

        if !had_type && !cfg_hits.is_empty() {
            config_targets.push(ConfigHitData {
                target: raw.clone(),
                hits: cfg_hits,
            });
        }
    }

    ResolvedShapeTargets {
        resolved_records,
        resolved_defs,
        type_config_hits,
        standalone_consts,
        config_targets,
        not_found,
    }
}

pub(super) fn collect_config_hits_for_target(
    index: &FactIndex,
    raw_target: &str,
) -> Vec<ConfigTok> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() || split_file_symbol(trimmed).is_some() {
        return Vec::new();
    }
    let tail = trimmed
        .rsplit("::")
        .next()
        .unwrap_or(trimmed)
        .rsplit('.')
        .next()
        .unwrap_or(trimmed)
        .trim();
    let norm = normalize_ident(tail);
    if norm.len() < 2 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut seen: HashSet<(&str, usize, &str, &str)> = HashSet::new();
    for tok in index.config_tokens(&norm) {
        if seen.insert((
            tok.file.as_str(),
            tok.line,
            tok.key_path.as_str(),
            tok.token.as_str(),
        )) {
            out.push(tok.clone());
            if out.len() >= MAX_CONFIG_HITS_PER_TARGET {
                break;
            }
        }
    }
    out
}

pub(super) fn should_attach_config_to_resolved(raw_target: &str) -> bool {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() || split_file_symbol(trimmed).is_some() {
        return false;
    }
    let tail = trimmed
        .rsplit("::")
        .next()
        .unwrap_or(trimmed)
        .rsplit('.')
        .next()
        .unwrap_or(trimmed)
        .trim();
    !is_stop_name(tail)
}

pub(super) fn resolve_module_consts<'a>(
    index: &'a FactIndex,
    raw_target: &str,
    exclude_tests: bool,
) -> Vec<&'a Def> {
    let norm_raw = raw_target.trim().replace('\\', "/");
    let norm_raw = norm_raw.strip_prefix("./").unwrap_or(&norm_raw);
    if norm_raw.is_empty() {
        return Vec::new();
    }
    let lower_raw = norm_raw.to_ascii_lowercase();
    let suffix_pat = format!("/{lower_raw}");
    let mod_prefix = format!("{norm_raw}::");
    let mod_mid = format!("::{norm_raw}::");

    let mut out: Vec<&Def> = Vec::new();
    let mut seen: HashSet<DefId> = HashSet::new();
    for d in index.defs() {
        if exclude_tests && d.test {
            continue;
        }
        let is_const_like = matches!(d.kind, DefKind::Const | DefKind::Static)
            || (d.kind == DefKind::Variant && d.value.is_some());
        if !is_const_like {
            continue;
        }
        let file_lower = d.file.to_ascii_lowercase();
        let file_stem = std::path::Path::new(&d.file)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let file_match = file_lower == lower_raw
            || file_lower.ends_with(&suffix_pat)
            || (!norm_raw.contains('/') && !norm_raw.contains('.') && file_stem == norm_raw);
        let mod_match = d.qualified.starts_with(&mod_prefix)
            || d.qualified.contains(&mod_mid)
            || d.container.as_deref() == Some(norm_raw);
        if (file_match || mod_match) && seen.insert(d.id) {
            out.push(d);
        }
    }
    out
}

pub(super) fn format_config_tok_label(tok: &ConfigTok) -> String {
    if tok.key_path.is_empty() || tok.key_path == tok.token {
        tok.token.clone()
    } else if tok.key_path.ends_with(&format!(".{}", tok.token)) {
        tok.key_path.clone()
    } else {
        format!("{}:{}", tok.key_path, tok.token)
    }
}
