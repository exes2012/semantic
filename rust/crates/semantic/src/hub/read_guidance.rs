use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use rust_backend::build_log::parse_build_log_target;

use crate::client_budget::ClientBudget;
use crate::compact_read::{line_in_ranges, rust_cfg_test_line_ranges};
use crate::file_cache::read_cached_text_file;
use crate::investigate::artifact::is_investigation_artifact_target;
use crate::investigate::views::is_investigation_view;
use crate::routing::resolve_target_path;
use crate::session_cache::{DedupRequest, SessionWorkingSet};
use crate::syntax::{extract_file_declarations, OutlineEntry};
use crate::types::{
    canonical_windows_key, is_path_within, relative_forward, AgentResult, AgentResultExt,
};

use super::read_fallback::resolve_rust_module_fallback;
use super::read_ops::parse_read_explicit_range;
use super::read_passport::{build_file_passport, build_outline_header_extras};
use super::{str_param, WorkspaceContext};

const MAX_PAGING_BYTES: usize = 1_000;
const MAX_PAGING_RESPONSE_BYTES: usize = 9_000;
const PAGING_RESERVE_MIN_BYTES: usize = 600;
const MIN_PASSPORT_LINES: usize = 201;
const ANTIGRAVITY_SPILL_BYTES: usize = 10_240;

pub(crate) const GUIDANCE_PASSPORT_KEY: &str = "_readGuidancePassport";
pub(crate) const GUIDANCE_PAGING_KEY: &str = "_readGuidancePaging";
pub(crate) const GUIDANCE_SESSION_KEY: &str = "_guidanceSession";
pub(crate) const GUIDANCE_SKIP_KEY: &str = "_readGuidanceSkip";

pub(crate) fn is_read_guidance_enabled() -> bool {
    !std::env::var("SEMANTIC_READ_GUIDANCE")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
        .unwrap_or(false)
}

pub(crate) fn is_guidance_code_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "rs" | "cs" | "ts" | "tsx" | "mts" | "cts" | "js" | "mjs" | "cjs" | "jsx"
            )
        })
}

fn result_data_mentions_code_file(data: Option<&Value>) -> bool {
    let Some(data) = data else {
        return false;
    };
    for key in ["file", "filePath", "path"] {
        if data
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| is_guidance_code_file(Path::new(s)))
        {
            return true;
        }
    }
    data.get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().take(10).any(|it| {
                it.get("file")
                    .or_else(|| it.get("filePath"))
                    .or_else(|| it.get("path"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| is_guidance_code_file(Path::new(s)))
            })
        })
}

fn maybe_warmup_fact_index_for_read(ctx: &WorkspaceContext, params: &Value, res: &AgentResult) {
    if res.is_error() {
        return;
    }
    let raw_view = str_param(params, "view")
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    if is_investigation_view(&raw_view) {
        return;
    }
    let raw_target = str_param(params, "target").unwrap_or("").trim();
    if parse_build_log_target(raw_target).is_some() || is_investigation_artifact_target(raw_target) {
        return;
    }
    let target_is_code = (!raw_target.is_empty()
        && (crate::routing::extract_path_hint(&ctx.units, raw_target)
            .is_some_and(|p| is_guidance_code_file(Path::new(p)))
            || resolve_target_path(&ctx.units, &ctx.anchor.root, raw_target)
                .is_some_and(|p| is_guidance_code_file(&p))))
        || result_data_mentions_code_file(res.data.as_ref());
    if target_is_code {
        crate::investigate::views::schedule_background_fact_index_warmup(&ctx.anchor.root);
    }
}

/// Removes internal text-only guidance fields before JSON serialization (`format=json` / CLI).
pub(crate) fn strip_guidance_fields(res: &mut AgentResult) {
    let Some(Value::Object(ref mut map)) = res.data else {
        return;
    };
    map.remove(GUIDANCE_PASSPORT_KEY);
    map.remove(GUIDANCE_PAGING_KEY);
    if let Some(Value::Array(ref mut items)) = map.get_mut("items") {
        for item in items.iter_mut() {
            if let Some(Value::Object(ref mut inner)) = item.get_mut("data") {
                inner.remove(GUIDANCE_PASSPORT_KEY);
                inner.remove(GUIDANCE_PAGING_KEY);
            }
        }
    }
}

struct GuidedReadMeta {
    session_id: String,
    raw_view: String,
    path: PathBuf,
    rel_file: String,
    is_raw_read: bool,
    is_explicit_large_or_content: bool,
    explicit_budget: Option<usize>,
    explicit_range: Option<(usize, Option<usize>)>,
    exclude_tests: bool,
}

struct PagingTarget<'a> {
    path: &'a Path,
    rel_file: &'a str,
    source: &'a str,
    raw_read_count: u32,
    start_line: usize,
    end_line: usize,
    exclude_tests: bool,
    max_bytes: usize,
}

fn client_spill_threshold(budget: &ClientBudget) -> usize {
    match budget.profile {
        "claude" | "env" => budget.near_spill.max(ANTIGRAVITY_SPILL_BYTES),
        _ => ANTIGRAVITY_SPILL_BYTES,
    }
}

impl WorkspaceContext {
    pub(super) async fn handle_read_single_guided(
        &self,
        params: Value,
        session_cache: Option<&SessionWorkingSet>,
    ) -> AgentResult {
        let skip_guidance = params.get(GUIDANCE_SKIP_KEY).and_then(Value::as_bool) == Some(true);
        let mut fwd_params = params.clone();
        if let Value::Object(ref mut map) = fwd_params {
            map.remove(GUIDANCE_SESSION_KEY);
            map.remove(GUIDANCE_SKIP_KEY);
            map.remove("session");
            map.remove("dedup");
            map.remove("force");
        }

        if skip_guidance || !is_read_guidance_enabled() {
            let res = self.handle_read_single_with_reserve(fwd_params, 0).await;
            maybe_warmup_fact_index_for_read(self, &params, &res);
            return res;
        }
        let Some(meta) = extract_guided_meta(self, &params, None) else {
            let res = self.handle_read_single_with_reserve(fwd_params, 0).await;
            maybe_warmup_fact_index_for_read(self, &params, &res);
            return res;
        };

        let ws_key = canonical_windows_key(&self.anchor.root);
        let (passport_shown, current_raw) = session_cache
            .map(|c| c.peek_file_guidance(&meta.session_id, &ws_key, &meta.rel_file))
            .unwrap_or((false, 0));

        let file_text = read_cached_text_file(&meta.path, &self.anchor.root).ok();
        let total_lines = file_text.as_ref().map(|t| t.lines().count()).unwrap_or(0);
        let client_budget = crate::client_budget::current_budget();
        let spill_threshold = client_spill_threshold(&client_budget);

        let mut tail_reserve = 0usize;
        let passport_opt = if meta.is_explicit_large_or_content
            && !passport_shown
            && total_lines >= MIN_PASSPORT_LINES
            && file_text.as_ref().is_some_and(|t| t.len() > spill_threshold)
        {
            let p = build_file_passport(&self.anchor.root, &meta.rel_file, total_lines, meta.exclude_tests);
            if let Some(ref text) = p {
                tail_reserve += text.len() + 1;
            }
            p
        } else {
            None
        };

        if session_cache.is_some()
            && meta.is_raw_read
            && current_raw >= 2
            && meta.explicit_budget.is_none()
            && !meta.is_explicit_large_or_content
        {
            let (s, e) = match meta.explicit_range {
                Some((s, Some(e))) => (s, e.max(s)),
                Some((s, None)) => (s, s + 59),
                None => (1, 60),
            };
            let est_len = file_text
                .as_deref()
                .and_then(|src| {
                    build_paging_hint(PagingTarget {
                        path: &meta.path,
                        rel_file: &meta.rel_file,
                        source: src,
                        raw_read_count: current_raw + 1,
                        start_line: s,
                        end_line: e,
                        exclude_tests: meta.exclude_tests,
                        max_bytes: MAX_PAGING_BYTES,
                    })
                })
                .map(|p| p.len() + 64)
                .unwrap_or(PAGING_RESERVE_MIN_BYTES)
                .clamp(PAGING_RESERVE_MIN_BYTES, MAX_PAGING_BYTES);
            tail_reserve += est_len + 1;
        }

        let mut res = self.handle_read_single_with_reserve(fwd_params, tail_reserve).await;
        if res.is_error() {
            return res;
        }
        if is_dedup_hit(&res) {
            crate::investigate::views::schedule_background_fact_index_warmup(&self.anchor.root);
            return res;
        }

        let is_outline_res = res.data.as_ref().is_some_and(|d| {
            d.get("declarations").is_some()
                || (d.get("mode").is_some() && d.get("items").is_some())
        });

        let new_raw_count = match session_cache {
            Some(cache) => {
                let (_, cnt) = cache.record_file_guidance(
                    &meta.session_id,
                    &ws_key,
                    &meta.rel_file,
                    meta.is_raw_read,
                    false,
                );
                cnt
            }
            None => 0,
        };

        let response_budget = match meta.explicit_budget {
            Some(b) => b,
            None if meta.is_explicit_large_or_content => {
                crate::unread_map::EXPLICIT_CONTENT_MAX_CHARS
            }
            None if is_outline_res => client_budget.outline,
            None => client_budget.inline_read,
        };

        let mut current_bytes = crate::format::render_compact("read", &res).len();

        // 1(b). Outline header: add entry points and config keys lines within the outline budget.
        if is_outline_res && matches!(meta.raw_view.as_str(), "outline" | "auto") {
            let outline_budget = meta.explicit_budget.unwrap_or(client_budget.outline);
            let header_budget = outline_budget.saturating_sub(res.summary.len() + 200);
            if header_budget >= 40 {
                if let Some(extras) = build_outline_header_extras(
                    &self.anchor.root,
                    &meta.rel_file,
                    meta.exclude_tests,
                    header_budget.min(480),
                ) {
                    let fits = match meta.explicit_budget {
                        Some(b) => current_bytes + 1 + extras.len() <= b,
                        None => true,
                    };
                    if fits {
                        if let Some(Value::Object(ref mut data)) = res.data {
                            data.insert(GUIDANCE_PASSPORT_KEY.to_string(), json!(extras));
                            current_bytes += 1 + extras.len();
                        }
                    }
                }
            }
        } else if !is_outline_res
            && !passport_shown
            && meta.is_raw_read
            && total_lines >= MIN_PASSPORT_LINES
            && current_bytes > spill_threshold
        {
            // 1(a). Spill-only PASSPORT when response already exceeds the client spill threshold.
            let built = passport_opt.or_else(|| {
                build_file_passport(&self.anchor.root, &meta.rel_file, total_lines, meta.exclude_tests)
            });
            if let Some(ref passport) = built {
                if current_bytes + 1 + passport.len() <= response_budget {
                    if let Some(Value::Object(ref mut data)) = res.data {
                        data.insert(GUIDANCE_PASSPORT_KEY.to_string(), json!(passport));
                        current_bytes += 1 + passport.len();
                        if let Some(cache) = session_cache {
                            cache.mark_passport_shown(&meta.session_id, &ws_key, &meta.rel_file);
                        }
                    }
                }
            }
        }

        // 2. PAGING hint: never exceed min(client inline budget, 9000 BYTES UTF-8).
        if session_cache.is_some() && meta.is_raw_read && new_raw_count >= 3 {
            let paging_cap = response_budget
                .min(client_budget.inline_read)
                .min(MAX_PAGING_RESPONSE_BYTES);
            let avail = paging_cap.saturating_sub(current_bytes + 1);
            if avail > 0 {
                if let Some(ref source) = file_text {
                    let (start_line, end_line) = extract_result_line_span(&res, meta.explicit_range);
                    if let Some(paging) = build_paging_hint(PagingTarget {
                        path: &meta.path,
                        rel_file: &meta.rel_file,
                        source,
                        raw_read_count: new_raw_count,
                        start_line,
                        end_line,
                        exclude_tests: meta.exclude_tests,
                        max_bytes: avail.min(MAX_PAGING_BYTES),
                    }) {
                        if current_bytes + 1 + paging.len() <= paging_cap {
                            if let Some(Value::Object(ref mut data)) = res.data {
                                data.insert(GUIDANCE_PAGING_KEY.to_string(), json!(paging));
                            }
                        }
                    }
                }
            }
        }

        crate::investigate::views::schedule_background_fact_index_warmup(&self.anchor.root);
        res
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_batch_item_guidance(
    ctx: &WorkspaceContext,
    item_params: &Value,
    base_params: &Value,
    dedup_req: Option<&DedupRequest>,
    session_cache: Option<&SessionWorkingSet>,
    res: &mut AgentResult,
    used_bytes: usize,
    base_bytes: usize,
    total_budget: usize,
    emitted_paging_files: &mut HashSet<String>,
) -> usize {
    if res.is_error() {
        return base_bytes;
    }
    maybe_warmup_fact_index_for_read(ctx, item_params, res);
    if is_dedup_hit(res) || !is_read_guidance_enabled() {
        return base_bytes;
    }
    if base_params.get(GUIDANCE_SKIP_KEY).and_then(Value::as_bool) == Some(true) {
        return base_bytes;
    }
    let session_override = dedup_req.map(|r| r.session_id.as_str());
    let Some(meta) = extract_guided_meta(ctx, item_params, session_override) else {
        return base_bytes;
    };

    let ws_key = canonical_windows_key(&ctx.anchor.root);
    let (passport_shown, new_raw_count) = match session_cache {
        Some(cache) => cache.record_file_guidance(
            &meta.session_id,
            &ws_key,
            &meta.rel_file,
            meta.is_raw_read,
            false,
        ),
        None => (false, 0),
    };

    let file_text = read_cached_text_file(&meta.path, &ctx.anchor.root).ok();
    let total_lines = file_text.as_ref().map(|t| t.lines().count()).unwrap_or(0);
    let client_budget = crate::client_budget::current_budget();
    let spill_threshold = client_spill_threshold(&client_budget);
    let is_outline_res = res.data.as_ref().is_some_and(|d| {
        d.get("declarations").is_some()
            || (d.get("mode").is_some() && d.get("items").is_some())
    });
    let mut item_bytes = base_bytes;

    if is_outline_res && matches!(meta.raw_view.as_str(), "outline" | "auto") {
        let remaining_budget = total_budget.saturating_sub(used_bytes + item_bytes + 1);
        if remaining_budget >= 40 {
            if let Some(extras) = build_outline_header_extras(
                &ctx.anchor.root,
                &meta.rel_file,
                meta.exclude_tests,
                remaining_budget.min(480),
            ) {
                if used_bytes + item_bytes + 1 + extras.len() <= total_budget {
                    if let Some(Value::Object(ref mut data)) = res.data {
                        data.insert(GUIDANCE_PASSPORT_KEY.to_string(), json!(extras));
                        item_bytes += 1 + extras.len();
                    }
                }
            }
        }
    } else if !is_outline_res
        && !passport_shown
        && meta.is_raw_read
        && total_lines >= MIN_PASSPORT_LINES
        && item_bytes > spill_threshold
    {
        if let Some(passport) =
            build_file_passport(&ctx.anchor.root, &meta.rel_file, total_lines, meta.exclude_tests)
        {
            if used_bytes + item_bytes + 1 + passport.len() <= total_budget {
                if let Some(Value::Object(ref mut data)) = res.data {
                    data.insert(GUIDANCE_PASSPORT_KEY.to_string(), json!(passport));
                    item_bytes += 1 + passport.len();
                    if let Some(cache) = session_cache {
                        cache.mark_passport_shown(&meta.session_id, &ws_key, &meta.rel_file);
                    }
                }
            }
        }
    }

    let norm_rel = meta.rel_file.to_ascii_lowercase();
    let paging_cap = total_budget
        .min(client_budget.batch_read)
        .min(MAX_PAGING_RESPONSE_BYTES);
    // Reserve ~240 bytes for batch outer header & item separator banners.
    let batch_paging_cap = paging_cap.saturating_sub(240);
    if session_cache.is_some()
        && meta.is_raw_read
        && new_raw_count >= 3
        && !emitted_paging_files.contains(&norm_rel)
    {
        let avail = batch_paging_cap.saturating_sub(used_bytes + item_bytes + 1);
        if avail > 0 {
            if let Some(ref source) = file_text {
                let (start_line, end_line) = extract_result_line_span(res, meta.explicit_range);
                if let Some(paging) = build_paging_hint(PagingTarget {
                    path: &meta.path,
                    rel_file: &meta.rel_file,
                    source,
                    raw_read_count: new_raw_count,
                    start_line,
                    end_line,
                    exclude_tests: meta.exclude_tests,
                    max_bytes: avail.min(MAX_PAGING_BYTES),
                }) {
                    if used_bytes + item_bytes + 1 + paging.len() <= batch_paging_cap {
                        if let Some(Value::Object(ref mut data)) = res.data {
                            data.insert(GUIDANCE_PAGING_KEY.to_string(), json!(paging));
                            emitted_paging_files.insert(norm_rel);
                            item_bytes += 1 + paging.len();
                        }
                    }
                }
            }
        }
    }

    item_bytes
}

fn is_dedup_hit(res: &AgentResult) -> bool {
    res.data
        .as_ref()
        .and_then(|d| d.get("dedup"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn extract_result_line_span(
    res: &AgentResult,
    fallback: Option<(usize, Option<usize>)>,
) -> (usize, usize) {
    if let Some(ref data) = res.data {
        if let Some(s) = data.get("startLine").and_then(Value::as_u64) {
            let e = data.get("endLine").and_then(Value::as_u64).unwrap_or(s);
            return (s as usize, e.max(s) as usize);
        }
    }
    match fallback {
        Some((s, Some(e))) => (s, e.max(s)),
        Some((s, None)) => (s, s + 59),
        None => (1, 60),
    }
}

fn extract_guided_meta(
    ctx: &WorkspaceContext,
    params: &Value,
    session_override: Option<&str>,
) -> Option<GuidedReadMeta> {
    let raw_target = str_param(params, "target")?.trim();
    if raw_target.is_empty()
        || parse_build_log_target(raw_target).is_some()
        || is_investigation_artifact_target(raw_target)
    {
        return None;
    }
    let raw_view = str_param(params, "view")
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    if is_investigation_view(&raw_view) {
        return None;
    }
    let explicit_range =
        parse_read_explicit_range(params, &ctx.units, raw_target, &raw_view).ok()?;
    let is_raw_read = explicit_range.is_some() || matches!(raw_view.as_str(), "content" | "raw");
    let is_file_read =
        is_raw_read || matches!(raw_view.as_str(), "auto" | "outline" | "skeleton");
    if !is_file_read {
        return None;
    }

    let resolved = resolve_target_path(&ctx.units, &ctx.anchor.root, raw_target)?;
    if !is_path_within(&ctx.anchor.root, &resolved) {
        return None;
    }
    let path = if resolved.is_file() {
        resolved
    } else {
        resolve_rust_module_fallback(&resolved, &ctx.anchor.root, raw_target)?.path
    };
    if !path.is_file() || !is_guidance_code_file(&path) {
        return None;
    }

    let rel_file = relative_forward(&ctx.anchor.root, &path);
    let session_id = session_override
        .map(ToOwned::to_owned)
        .or_else(|| {
            params
                .get(GUIDANCE_SESSION_KEY)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| SessionWorkingSet::extract_session_id(params));

    let explicit_budget = params
        .get("budget")
        .and_then(Value::as_u64)
        .map(|v| v as usize);
    let is_explicit_large_or_content = matches!(raw_view.as_str(), "content" | "raw")
        || explicit_range
            .is_some_and(|(s, e)| e.is_some_and(|end| end.saturating_sub(s).saturating_add(1) >= 180));
    let exclude_tests = crate::compact_read::parse_exclude_tests_flag(params);

    Some(GuidedReadMeta {
        session_id,
        raw_view,
        path,
        rel_file,
        is_raw_read,
        is_explicit_large_or_content,
        explicit_budget,
        explicit_range,
        exclude_tests,
    })
}

fn build_paging_hint(target: PagingTarget<'_>) -> Option<String> {
    let syms = collect_nearest_top_level_symbols(
        target.path,
        target.source,
        target.start_line,
        target.end_line,
        target.exclude_tests,
    );
    let jump_sym = syms.first().map(|s| s.0.as_str()).unwrap_or("<Sym>");
    let ord = format_ordinal(target.raw_read_count);
    let rel_file = target.rel_file;
    let prefix = format!("PAGING: {ord} raw read of {rel_file}. Symbols here: ");
    let suffix = format!(
        ". Try read(target=\"{rel_file}::{jump_sym}\", view=\"body\") / view=\"outline\", or read(view=\"connect\", targets=[..]) for how A reaches B. To edit a symbol without reading it: refactor(edit, target=\"{rel_file}::{jump_sym}\", position=\"replace\", code=...)."
    );

    if prefix.len() + suffix.len() >= target.max_bytes {
        return None;
    }

    let budget_for_syms = target.max_bytes.saturating_sub(prefix.len() + suffix.len());
    let mut joined = String::new();
    for (idx, (_, label)) in syms.iter().enumerate() {
        let sep = if idx == 0 { "" } else { ", " };
        if joined.len() + sep.len() + label.len() > budget_for_syms {
            break;
        }
        joined.push_str(sep);
        joined.push_str(label);
    }
    if joined.is_empty() {
        let none_lbl = "(none)";
        if syms.is_empty() && none_lbl.len() <= budget_for_syms {
            joined.push_str(none_lbl);
        } else {
            return None;
        }
    }

    let out = format!("{prefix}{joined}{suffix}");
    (out.len() <= target.max_bytes && out.len() <= MAX_PAGING_BYTES).then_some(out)
}

fn collect_nearest_top_level_symbols(
    path: &Path,
    source: &str,
    start_line: usize,
    end_line: usize,
    exclude_tests: bool,
) -> Vec<(String, String)> {
    let Some((lang_name, mut decls)) = extract_file_declarations(path, source) else {
        return Vec::new();
    };
    if exclude_tests && lang_name == "rust" {
        let skip_ranges = rust_cfg_test_line_ranges(source);
        if !skip_ranges.is_empty() {
            decls.retain(|d| line_in_ranges(d.line, &skip_ranges).is_none());
        }
    }

    let namespaces: HashSet<String> = decls
        .iter()
        .filter(|d| d.kind == "namespace")
        .map(|d| d.name.clone())
        .collect();

    let mut top: Vec<&OutlineEntry> = decls
        .iter()
        .filter(|d| {
            !matches!(d.kind.as_str(), "impl" | "namespace" | "macro_call" | "top_level")
                && (d.parent.is_none()
                    || d.parent.as_ref().is_some_and(|p| namespaces.contains(p)))
        })
        .collect();
    if top.is_empty() {
        top = decls
            .iter()
            .filter(|d| !matches!(d.kind.as_str(), "impl" | "namespace" | "macro_call" | "top_level"))
            .collect();
    }

    top.sort_by_key(|d| {
        let dist = if d.end_line < start_line {
            start_line - d.end_line
        } else {
            d.line.saturating_sub(end_line)
        };
        (dist, d.line.abs_diff(start_line), d.line)
    });

    top.into_iter()
        .take(8)
        .map(|d| {
            let sym_name = match d.parent.as_deref() {
                Some(p)
                    if !namespaces.contains(p)
                        && !p.contains(' ')
                        && !matches!(d.kind.as_str(), "struct" | "class" | "enum") =>
                {
                    format!("{p}::{}", d.name)
                }
                _ => d.name.clone(),
            };
            let span = if d.end_line > d.line {
                format!("{sym_name} L{}-{}", d.line, d.end_line)
            } else {
                format!("{sym_name} L{}", d.line)
            };
            (sym_name, span)
        })
        .collect()
}

fn format_ordinal(n: u32) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}
