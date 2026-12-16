use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};

use crate::hub::WorkspaceContext;
use crate::types::AgentResult;

use super::artifact::{store_investigation_artifact, CandidateRecord, ResolvedTargetRecord};
use super::body_summary_views::{render_compare_summaries, CompareSummaryItem};
use super::compare_csharp::extract_csharp_fn_profile;
use super::compare_render::{build_compare_evidence, render_compare_text};
use super::compare_rust::extract_rust_fn_profile;
use super::compare_ts::extract_ts_fn_profile;
use super::connect_summary::build_body_summary_block;
use super::model::{Def, DefId, FileLang, Occ, OccKind};
use super::normalize::is_trivial_call;
use super::resolve::{
    def_kind_label, extract_targets_param, is_callable_def_kind, param_bool, param_str,
    param_usize, resolve_defs_on_index, suggest_nearest_defs, with_parsed_def_node,
    DEFAULT_BUDGET, MAX_BUDGET, MIN_BUDGET,
};
use super::timeline::collect_body_events;
use super::FactIndex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompareInclude {
    Diff,
    All,
    Summary,
}

#[derive(Debug)]
pub(super) struct CompareParams {
    pub(super) targets: Vec<String>,
    pub(super) include: CompareInclude,
    pub(super) exclude_tests: bool,
    pub(super) budget: usize,
}

#[derive(Default)]
pub(super) struct KeyUsage {
    pub(super) top_level: bool,
    pub(super) nested_chains: BTreeSet<String>,
    pub(super) first_line: Option<usize>,
}

impl KeyUsage {
    fn format_cell(&self) -> String {
        if !self.top_level && self.nested_chains.is_empty() {
            return "—".to_string();
        }
        let nested: Vec<&str> = self.nested_chains.iter().map(String::as_str).collect();
        match (self.top_level, nested.is_empty()) {
            (true, true) => "top-level only".to_string(),
            (true, false) => format!("top-level + {}", nested.join(" + ")),
            (false, false) => format!("{} only", nested.join(" + ")),
            (false, true) => "—".to_string(),
        }
    }
}

#[derive(Default, Clone, Copy)]
struct FieldUsage {
    read: bool,
    write: bool,
    first_line: Option<usize>,
}

impl FieldUsage {
    fn format_cell(self) -> &'static str {
        match (self.read, self.write) {
            (true, true) => "read + write",
            (true, false) => "read",
            (false, true) => "write",
            (false, false) => "—",
        }
    }
}

pub(super) struct FunctionProfile {
    pub(super) def: Def,
    pub(super) col_name: String,
    pub(super) ambig_k: Option<usize>,
    params: BTreeMap<String, String>,
    keys: BTreeMap<String, KeyUsage>,
    fields: BTreeMap<String, FieldUsage>,
    calls: BTreeMap<String, (usize, bool)>,
    pub(super) early_exits: usize,
}

struct CompareIndexSnapshot {
    resolved_records: Vec<ResolvedTargetRecord>,
    resolved_defs: Vec<(String, Def, usize)>,
    indexed_occs: Vec<Vec<super::model::Occ>>,
    unresolved: Vec<(String, Vec<String>)>,
}

pub(super) struct TableRow {
    pub(super) section: SectionKind,
    pub(super) item: String,
    pub(super) cells: Vec<String>,
    pub(super) sample_site: Option<(String, usize, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SectionKind {
    Keys,
    Fields,
    Calls,
    Params,
    Exits,
}

impl SectionKind {
    pub(super) fn header(self) -> &'static str {
        match self {
            Self::Keys => "[keys]",
            Self::Fields => "[fields]",
            Self::Calls => "[calls]",
            Self::Params => "[params]",
            Self::Exits => "[exits]",
        }
    }
}

/// Executes `read(view="compare", ...)` against the cached workspace `FactIndex`.
pub(super) async fn run_compare(params: &Value, ctx: &WorkspaceContext) -> AgentResult {
    let parsed = match parse_compare_params(params) {
        Ok(p) => p,
        Err(msg) => return AgentResult::error(msg),
    };

    let started = Instant::now();
    let targets_clone = parsed.targets.clone();
    let exclude_tests = parsed.exclude_tests;

    let (snapshot, stats, index_ms) = match super::views::with_workspace_index(
        &ctx.anchor().root,
        move |index| collect_compare_snapshot(index, &targets_clone, exclude_tests),
    )
    .await
    {
        Ok(res) => res,
        Err(msg) => return AgentResult::error(msg),
    };

    let root = ctx.anchor().root.clone();
    let resolved_records = snapshot.resolved_records;
    let resolved_defs = snapshot.resolved_defs;
    let indexed_occs = snapshot.indexed_occs;
    let unresolved = snapshot.unresolved;

    if parsed.include == CompareInclude::Summary {
        let (items, parse_warnings) = match tokio::task::spawn_blocking(move || {
            build_compare_summary_items(&root, &resolved_defs, &indexed_occs, exclude_tests)
        })
        .await
        {
            Ok(v) => v,
            Err(err) => return AgentResult::error(format!("Compare AST worker failed: {err}")),
        };
        return render_compare_summaries(
            &ctx.anchor().root,
            &parsed.targets,
            resolved_records,
            items,
            &unresolved,
            &parse_warnings,
            parsed.budget,
            &stats,
            index_ms,
            started.elapsed().as_millis() as u64,
        );
    }

    let (profiles, parse_warnings) = match tokio::task::spawn_blocking(move || {
        build_profiles(&root, &resolved_defs, &indexed_occs)
    })
    .await
    {
        Ok(v) => v,
        Err(err) => return AgentResult::error(format!("Compare AST worker failed: {err}")),
    };

    let include_all = parsed.include == CompareInclude::All;
    let rows = build_comparison_rows(&profiles, include_all);
    let (evidence, fn_ev_ids, site_refs) =
        build_compare_evidence(&ctx.anchor().root, &profiles, &rows);

    let artifact_res = store_investigation_artifact(
        "compare",
        parsed.targets.clone(),
        resolved_records,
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
    let (rendered, truncated) = render_compare_text(
        &parsed,
        &profiles,
        &fn_ev_ids,
        &rows,
        &site_refs,
        &unresolved,
        &parse_warnings,
        &stats,
        elapsed_ms,
        artifact_handle.as_deref(),
        artifact_err.as_deref(),
    );

    let summary = format!("compare ({} function(s))", profiles.len());
    let mut res = AgentResult::ok(
        summary,
        json!({
            "investigation": true,
            "view": "compare",
            "targets": parsed.targets,
            "include": match parsed.include {
                CompareInclude::All => "all",
                CompareInclude::Diff => "diff",
                CompareInclude::Summary => "summary",
            },
            "comparedCount": profiles.len(),
            "rowCount": rows.len(),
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

fn parse_compare_params(params: &Value) -> Result<CompareParams, String> {
    let targets = extract_targets_param(params, "compare", 2, 4, false)?;
    let include = match param_str(params, "include")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("diff") => CompareInclude::Diff,
        Some("all") => CompareInclude::All,
        Some("summary") => CompareInclude::Summary,
        Some(other) => {
            return Err(format!(
                "view='compare' invalid include='{other}' (expected 'diff', 'all', or 'summary')."
            ));
        }
    };
    let exclude_tests = param_bool(params, "excludeTests").unwrap_or(true);
    let budget = param_usize(params, "budget")
        .unwrap_or(DEFAULT_BUDGET)
        .clamp(MIN_BUDGET, MAX_BUDGET);
    Ok(CompareParams {
        targets,
        include,
        exclude_tests,
        budget,
    })
}

fn collect_compare_snapshot(
    index: &FactIndex,
    targets: &[String],
    exclude_tests: bool,
) -> CompareIndexSnapshot {
    let mut resolved_records = Vec::with_capacity(targets.len());
    let mut resolved_defs = Vec::new();
    let mut indexed_occs = Vec::new();
    let mut unresolved = Vec::new();
    let mut used_ids: HashSet<DefId> = HashSet::new();

    for raw in targets {
        let cands = resolve_defs_on_index(index, raw, is_callable_def_kind, exclude_tests);
        if cands.is_empty() {
            let suggestions =
                suggest_nearest_defs(index, raw, is_callable_def_kind, exclude_tests, 5);
            resolved_records.push(ResolvedTargetRecord {
                target: raw.clone(),
                resolved: false,
                candidates: Vec::new(),
            });
            unresolved.push((raw.clone(), suggestions));
            continue;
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
        resolved_records.push(ResolvedTargetRecord {
            target: raw.clone(),
            resolved: true,
            candidates: cand_records,
        });

        let picked = cands
            .iter()
            .copied()
            .find(|d| used_ids.insert(d.id))
            .unwrap_or(cands[0]);
        resolved_defs.push((raw.clone(), picked.clone(), cands.len()));
        indexed_occs.push(index.occurrences_in(picked.id).to_vec());
    }

    CompareIndexSnapshot {
        resolved_records,
        resolved_defs,
        indexed_occs,
        unresolved,
    }
}

fn build_compare_summary_items(
    root: &Path,
    resolved_defs: &[(String, Def, usize)],
    indexed_occs: &[Vec<Occ>],
    exclude_tests: bool,
) -> (Vec<CompareSummaryItem>, Vec<String>) {
    let mut file_cache: HashMap<String, String> = HashMap::new();
    let mut items = Vec::with_capacity(resolved_defs.len());
    let mut warnings = Vec::new();
    for (idx, (_, def, cand_count)) in resolved_defs.iter().enumerate() {
        let facts = match collect_body_events(root, def, &mut file_cache) {
            Ok(col) => Some(col.summary),
            Err(err) => {
                eprintln!("[investigate/compare] {err}");
                warnings.push(err);
                None
            }
        };
        let block = build_body_summary_block(
            def,
            &indexed_occs[idx],
            facts.as_ref(),
            true,
            exclude_tests,
        );
        items.push(CompareSummaryItem {
            def: def.clone(),
            cand_count: *cand_count,
            block,
        });
    }
    (items, warnings)
}

fn build_profiles(
    root: &Path,
    resolved_defs: &[(String, Def, usize)],
    indexed_occs: &[Vec<super::model::Occ>],
) -> (Vec<FunctionProfile>, Vec<String>) {
    let mut name_counts: HashMap<&str, usize> = HashMap::new();
    for (_, def, _) in resolved_defs {
        *name_counts.entry(def.name.as_str()).or_insert(0) += 1;
    }

    let mut file_cache: HashMap<String, String> = HashMap::new();
    let mut profiles = Vec::with_capacity(resolved_defs.len());
    let mut warnings = Vec::new();

    for (idx, (raw_target, def, cand_count)) in resolved_defs.iter().enumerate() {
        let col_name = if name_counts.get(def.name.as_str()).copied().unwrap_or(0) > 1 {
            if def.qualified != def.name {
                def.qualified.clone()
            } else {
                format!("{}::{}", def.file, def.name)
            }
        } else if raw_target.contains("::") && def.qualified.contains("::") {
            def.qualified.clone()
        } else {
            def.name.clone()
        };

        let mut fields: BTreeMap<String, FieldUsage> = BTreeMap::new();
        let mut calls: BTreeMap<String, (usize, bool)> = BTreeMap::new();
        for occ in &indexed_occs[idx] {
            match occ.kind {
                OccKind::FieldRead => {
                    let entry = fields.entry(occ.name.clone()).or_default();
                    entry.read = true;
                    entry.first_line.get_or_insert(occ.line);
                }
                OccKind::FieldWrite => {
                    let entry = fields.entry(occ.name.clone()).or_default();
                    entry.write = true;
                    entry.first_line.get_or_insert(occ.line);
                }
                OccKind::Call => {
                    let callee_display = match occ.qualifier.as_deref() {
                        Some(q) if occ.is_method_call => format!("{q}.{}", occ.name),
                        Some(q) => format!("{q}::{}", occ.name),
                        None => occ.name.clone(),
                    };
                    let trivial = is_trivial_call(&callee_display, &occ.name);
                    calls
                        .entry(occ.name.clone())
                        .and_modify(|(ln, all_trivial)| {
                            *ln = (*ln).min(occ.line);
                            *all_trivial = *all_trivial && trivial;
                        })
                        .or_insert((occ.line, trivial));
                }
                _ => {}
            }
        }

        let mut params = BTreeMap::new();
        let mut keys = BTreeMap::new();
        let mut early_exits = 0usize;

        match with_parsed_def_node(root, def, &mut file_cache, |src, fn_node, lang| {
            let bytes = src.as_bytes();
            match lang {
                FileLang::CSharp => {
                    extract_csharp_fn_profile(fn_node, bytes, &mut params, &mut keys, &mut early_exits);
                }
                FileLang::Rust => {
                    extract_rust_fn_profile(fn_node, bytes, &mut params, &mut keys, &mut early_exits);
                }
                FileLang::Ts | FileLang::Tsx => {
                    extract_ts_fn_profile(fn_node, bytes, &mut params, &mut keys, &mut early_exits);
                }
                FileLang::Json | FileLang::Yaml | FileLang::Toml => {}
            }
        }) {
            Ok(()) => {}
            Err(err) => {
                eprintln!("[investigate/compare] {err}");
                warnings.push(err);
                for occ in &indexed_occs[idx] {
                    if occ.kind == OccKind::Literal && occ.key_arg {
                        let entry = keys.entry(occ.name.clone()).or_default();
                        entry.top_level = true;
                        entry.first_line.get_or_insert(occ.line);
                    }
                }
            }
        }

        profiles.push(FunctionProfile {
            def: def.clone(),
            col_name,
            ambig_k: (*cand_count > 1).then_some(*cand_count),
            params,
            keys,
            fields,
            calls,
            early_exits,
        });
    }

    (profiles, warnings)
}

pub(super) fn record_key_usage(
    keys: &mut BTreeMap<String, KeyUsage>,
    key: String,
    chain: &[String],
    line: usize,
) {
    let entry = keys.entry(key).or_default();
    entry.first_line.get_or_insert(line);
    if chain.is_empty() {
        entry.top_level = true;
    } else {
        entry.nested_chains.insert(chain.join("."));
    }
}

fn build_comparison_rows(profiles: &[FunctionProfile], include_all: bool) -> Vec<TableRow> {
    if profiles.len() < 2 {
        return Vec::new();
    }
    let mut rows = Vec::new();

    // 1. Keys first
    let mut all_keys: BTreeSet<String> = BTreeSet::new();
    for p in profiles {
        all_keys.extend(p.keys.keys().cloned());
    }
    for key in all_keys {
        let cells: Vec<String> = profiles
            .iter()
            .map(|p| {
                p.keys
                    .get(&key)
                    .map(KeyUsage::format_cell)
                    .unwrap_or_else(|| "—".to_string())
            })
            .collect();
        if include_all || cells_differ(&cells) {
            let site = profiles.iter().find_map(|p| {
                p.keys
                    .get(&key)
                    .and_then(|ku| ku.first_line)
                    .map(|ln| (p.def.file.clone(), ln, format!("key \"{key}\" in {}", p.col_name)))
            });
            rows.push(TableRow {
                section: SectionKind::Keys,
                item: key,
                cells,
                sample_site: site,
            });
        }
    }

    // 2. Fields second
    let mut all_fields: BTreeSet<String> = BTreeSet::new();
    for p in profiles {
        all_fields.extend(p.fields.keys().cloned());
    }
    for field in all_fields {
        let cells: Vec<String> = profiles
            .iter()
            .map(|p| {
                p.fields
                    .get(&field)
                    .copied()
                    .map(|fu| fu.format_cell().to_string())
                    .unwrap_or_else(|| "—".to_string())
            })
            .collect();
        if include_all || cells_differ(&cells) {
            let site = profiles.iter().find_map(|p| {
                p.fields
                    .get(&field)
                    .and_then(|fu| fu.first_line)
                    .map(|ln| (p.def.file.clone(), ln, format!("field {field} in {}", p.col_name)))
            });
            rows.push(TableRow {
                section: SectionKind::Fields,
                item: field,
                cells,
                sample_site: site,
            });
        }
    }

    // 3. Calls third
    let mut all_calls: BTreeSet<String> = BTreeSet::new();
    for p in profiles {
        for (name, &(_, is_trivial)) in &p.calls {
            if include_all || !is_trivial {
                all_calls.insert(name.clone());
            }
        }
    }
    for call in all_calls {
        let cells: Vec<String> = profiles
            .iter()
            .map(|p| {
                if p.calls.contains_key(&call) {
                    "yes".to_string()
                } else {
                    "—".to_string()
                }
            })
            .collect();
        if include_all || cells_differ(&cells) {
            let site = profiles.iter().find_map(|p| {
                p.calls
                    .get(&call)
                    .map(|&(ln, _)| (p.def.file.clone(), ln, format!("call {call} in {}", p.col_name)))
            });
            rows.push(TableRow {
                section: SectionKind::Calls,
                item: call,
                cells,
                sample_site: site,
            });
        }
    }

    // 4. Params fourth
    let mut all_params: BTreeSet<String> = BTreeSet::new();
    for p in profiles {
        all_params.extend(p.params.keys().cloned());
    }
    for pname in all_params {
        let cells: Vec<String> = profiles
            .iter()
            .map(|p| {
                p.params
                    .get(&pname)
                    .cloned()
                    .unwrap_or_else(|| "—".to_string())
            })
            .collect();
        if include_all || cells_differ(&cells) {
            rows.push(TableRow {
                section: SectionKind::Params,
                item: pname,
                cells,
                sample_site: None,
            });
        }
    }

    // 5. Early exits
    let exit_cells: Vec<String> = profiles.iter().map(|p| p.early_exits.to_string()).collect();
    if include_all || cells_differ(&exit_cells) {
        rows.push(TableRow {
            section: SectionKind::Exits,
            item: "early exits".to_string(),
            cells: exit_cells,
            sample_site: None,
        });
    }

    rows
}

fn cells_differ(cells: &[String]) -> bool {
    let Some(first) = cells.first() else {
        return false;
    };
    cells.iter().any(|c| c != first)
}


