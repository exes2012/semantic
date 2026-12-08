//! TypeScript & Angular symbol search, semantic reads, paired `.component.html` awareness, and task context.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rust_backend::protocol::{byte_col_to_utf16, map_lsp_symbol_kind};
use rust_backend::uri::{
    enumerate_workspace_files, is_inside_workspace, normalize_path, path_key,
    resolve_existing_file, uri_to_path,
};
use rust_backend::AgentResult;
use serde_json::{json, Value};

use crate::backend::{
    build_ts_symbol_id, get_arg_str, get_str, get_usize, parse_ts_symbol_id, TsWorkspaceBackend,
};
use crate::syntax::{
    build_ts_skeleton, count_ts_prod_lines, find_html_member_references, is_html_file,
    is_ts_or_js_file, is_tsx_or_jsx_file, parse_angular_html_outline, parse_ts_declarations,
    resolve_angular_companion, TsDeclaration,
};

const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 500;
const DEFAULT_BODY_MAX_LINES: usize = 220;
const DEFAULT_INCLUDE_MAX_LINES: usize = 35;
const DEFAULT_INCLUDE_BUDGET: usize = 8_000;

#[derive(Debug, Clone)]
pub(crate) struct TsSymbolTarget {
    pub full_path: PathBuf,
    pub rel_path: String,
    pub line: usize, // 1-based
    pub col: u32,    // 0-based UTF-16
    pub name: String,
    pub decl: Option<TsDeclaration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncludeMode {
    None,
    Context,
    Body,
}

#[derive(Debug, Clone, Copy)]
struct IncludeOpts {
    mode: IncludeMode,
    context_lines: usize,
    max_lines: usize,
    budget: usize,
}

impl IncludeOpts {
    fn from_params(params: &Value) -> Self {
        let raw = get_arg_str(params, "include")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let explicit_ctx = get_usize(params, "contextLines");
        let mode = match raw.as_str() {
            "body" | "full" => IncludeMode::Body,
            "context" | "snippet" | "window" => IncludeMode::Context,
            "none" | "false" => IncludeMode::None,
            _ if explicit_ctx.is_some_and(|n| n > 0) => IncludeMode::Context,
            _ => IncludeMode::None,
        };
        Self {
            mode,
            context_lines: explicit_ctx
                .unwrap_or(if mode == IncludeMode::Context { 3 } else { 0 })
                .min(15),
            max_lines: get_usize(params, "maxLines")
                .unwrap_or(DEFAULT_INCLUDE_MAX_LINES)
                .clamp(5, 150),
            budget: get_usize(params, "budget")
                .unwrap_or(DEFAULT_INCLUDE_BUDGET)
                .clamp(500, 40_000),
        }
    }
}

impl TsWorkspaceBackend {
    // -------------------------------------------------------------------------
    // Tool: search (kind="symbol")
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_search(&self, params: &Value) -> AgentResult {
        let query = get_str(params, "query")
            .or_else(|| get_str(params, "target"))
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return AgentResult::error("search requires a non-empty query.");
        }
        let limit = get_usize(params, "limit")
            .unwrap_or(30)
            .clamp(1, MAX_LIST_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);
        let path_filter = get_arg_str(params, "path")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('\\', "/").to_ascii_lowercase());
        let include_members = get_arg_str(params, "include")
            .is_some_and(|s| s.to_ascii_lowercase().contains("member"));

        // Prefer warm LSP workspace/symbol; fall back to instant tree-sitter scan when cold.
        let mut items: Vec<(i32, Value)> = Vec::new();
        let mut used_lsp = false;

        if let Some(client) = self.try_get_warm_lsp_briefly().await {
            if let Ok(resp) = client
                .send_request_timeout(
                    "workspace/symbol",
                    Some(json!({ "query": query })),
                    Duration::from_secs(8),
                )
                .await
            {
                if let Some(arr) = resp.as_array() {
                    used_lsp = true;
                    let mut file_cache: HashMap<PathBuf, (String, Vec<TsDeclaration>)> =
                        HashMap::new();
                    for sym in arr {
                        let Some(name) = sym.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let Some(uri) = sym
                            .get("location")
                            .and_then(|l| l.get("uri"))
                            .and_then(Value::as_str)
                        else {
                            continue;
                        };
                        let Some(full_path) = uri_to_path(uri) else {
                            continue;
                        };
                        if !is_inside_workspace(&self.inner.workspace_root, &full_path) {
                            continue;
                        }
                        let rel = self.relative_path(&full_path);
                        let rel_lower = rel.to_ascii_lowercase();
                        if rel_lower.contains("/node_modules/")
                            || rel_lower.starts_with("node_modules/")
                            || rel_lower.ends_with(".d.ts")
                        {
                            continue;
                        }
                        if let Some(ref pf) = path_filter {
                            if !rel_lower.contains(pf.trim_matches('*')) {
                                continue;
                            }
                        }
                        let pos = sym
                            .get("location")
                            .and_then(|l| l.get("range"))
                            .and_then(|r| r.get("start"));
                        let line_1 =
                            pos.and_then(|p| p.get("line")).and_then(Value::as_u64).unwrap_or(0)
                                as usize
                                + 1;
                        let col_1 = pos
                            .and_then(|p| p.get("character"))
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize
                            + 1;
                        let kind = map_lsp_symbol_kind(
                            sym.get("kind").and_then(Value::as_u64).unwrap_or(0),
                        );
                        let container = sym
                            .get("containerName")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty());

                        // Enrich signature & optional members from cached tree-sitter parse.
                        let (_, decls) = file_cache.entry(full_path.clone()).or_insert_with(|| {
                            let txt = std::fs::read_to_string(&full_path).unwrap_or_default();
                            let ds = parse_ts_declarations(&txt, is_tsx_or_jsx_file(&full_path));
                            (txt, ds)
                        });
                        let matched_decl = decls
                            .iter()
                            .find(|d| d.name == name && d.start_line.abs_diff(line_1) <= 3);
                        let signature = matched_decl
                            .map(|d| d.signature.clone())
                            .unwrap_or_else(|| name.to_string());
                        let mut item = json!({
                            "id": build_ts_symbol_id(&rel, line_1, col_1, name),
                            "name": name,
                            "kind": kind,
                            "file": rel,
                            "line": line_1,
                            "signature": signature,
                        });
                        if let Some(c) = container {
                            item["container"] = json!(c);
                        }
                        if let Some(d) = matched_decl {
                            if let Some(ref ng) = d.angular {
                                item["angular"] = json!(ng);
                            }
                            let is_exact = name.eq_ignore_ascii_case(query);
                            if (include_members || is_exact) && d.members.is_some() {
                                item["members"] = json!(d.members);
                            }
                        }
                        let score = rank_ts_symbol(name, kind, &rel, query);
                        items.push((score, item));
                    }
                }
            }
        }

        // Syntax fallback (when LSP cold, missing node_modules, or workspace/symbol returned 0 because tsconfig not seeded yet).
        if items.is_empty() {
            items = self.syntax_symbol_search(query, path_filter.as_deref(), include_members);
        }

        items.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| {
                let fa = a.1.get("file").and_then(Value::as_str).unwrap_or("");
                let fb = b.1.get("file").and_then(Value::as_str).unwrap_or("");
                fa.cmp(fb)
            })
        });

        let total = items.len();
        let page: Vec<Value> = items
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, v)| v)
            .collect();
        let returned = page.len();
        let truncated = offset + returned < total;

        let mut data = json!({
            "items": page,
            "returned": returned,
            "total": total,
            "truncated": truncated,
        });
        if truncated {
            data["nextOffset"] = json!(offset + returned);
        }

        let mode_note = if used_lsp { "" } else { " (syntax index)" };
        AgentResult::ok(
            format!("{returned} of {total} TypeScript/Angular symbol match(es) for '{query}'{mode_note}."),
            data,
        )
        .with_degraded(!used_lsp)
    }

    fn syntax_symbol_search(
        &self,
        query: &str,
        path_filter: Option<&str>,
        include_members: bool,
    ) -> Vec<(i32, Value)> {
        let q_lower = query.to_ascii_lowercase();
        let files = enumerate_workspace_files(
            &self.inner.workspace_root,
            &self.inner.workspace_root,
            &["ts", "tsx", "mts", "cts"],
        );
        let mut out = Vec::new();
        for full in files {
            let rel = self.relative_path(&full);
            let rel_lower = rel.to_ascii_lowercase();
            if rel_lower.contains("/node_modules/")
                || rel_lower.starts_with("node_modules/")
                || rel_lower.ends_with(".d.ts")
            {
                continue;
            }
            if let Some(pf) = path_filter {
                if !rel_lower.contains(pf.trim_matches('*')) {
                    continue;
                }
            }
            let Ok(text) = std::fs::read_to_string(&full) else {
                continue;
            };
            if !text.to_ascii_lowercase().contains(&q_lower) {
                continue;
            }
            let decls = parse_ts_declarations(&text, is_tsx_or_jsx_file(&full));
            for d in decls {
                let full_name = match &d.container {
                    Some(c) => format!("{c}.{}", d.name),
                    None => d.name.clone(),
                };
                if !d.name.to_ascii_lowercase().contains(&q_lower)
                    && !full_name.to_ascii_lowercase().contains(&q_lower)
                    && !d
                        .angular
                        .as_ref()
                        .and_then(|ng| ng.selector.as_deref())
                        .is_some_and(|s| s.to_ascii_lowercase().contains(&q_lower))
                {
                    continue;
                }
                let mut item = json!({
                    "id": build_ts_symbol_id(&rel, d.start_line, d.name_column, &d.name),
                    "name": full_name,
                    "kind": d.kind,
                    "file": rel,
                    "line": d.start_line,
                    "signature": d.signature,
                });
                if let Some(ref ng) = d.angular {
                    item["angular"] = json!(ng);
                }
                if (include_members || d.name.eq_ignore_ascii_case(query)) && d.members.is_some() {
                    item["members"] = json!(d.members);
                }
                let score = rank_ts_symbol(&d.name, &d.kind, &rel, query);
                out.push((score, item));
                if out.len() >= 400 {
                    return out;
                }
            }
        }
        out
    }

    // -------------------------------------------------------------------------
    // Tool: read
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_read(&self, params: &Value) -> AgentResult {
        let target = get_str(params, "target").unwrap_or("").trim();
        if target.is_empty() {
            return AgentResult::error(
                "read requires a file path, path:start-end, path::symbol, Class.method, ts: handle, or symbol name.",
            );
        }
        let raw_view = get_str(params, "view").unwrap_or("auto").trim();
        let view = raw_view.to_ascii_lowercase();
        let limit = get_usize(params, "limit")
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let offset = get_usize(params, "offset").unwrap_or(0);

        // 1. Line range `file:start-end`
        if let Some((file_part, s, e)) = parse_line_range(target) {
            if let Some(full) = resolve_existing_file(&self.inner.workspace_root, file_part) {
                return self.read_line_range(&full, s, e);
            }
        }

        // 2. Plain existing file
        if let Some(full) = resolve_existing_file(&self.inner.workspace_root, target) {
            return self
                .read_file_view(&full, &view, raw_view, params, offset, limit)
                .await;
        }

        // 3. Symbol target (`ts:...`, `file::symbol`, `Class.method`, bare symbol)
        let Some(resolved) = self.resolve_symbol_target(target).await else {
            return AgentResult::error(format!("TypeScript/Angular file or symbol not found: '{target}'."))
                .with_next(vec![format!(
                    "search(query=\"{target}\", kind=\"symbol\") to locate matching symbols"
                )]);
        };

        let effective_view = if view == "auto" {
            if target.contains("::") {
                "body"
            } else {
                "signature"
            }
        } else {
            view.as_str()
        };

        let inc = IncludeOpts::from_params(params);
        match effective_view {
            "body" => self.read_symbol_body(&resolved),
            "signature" | "outline" => self.read_symbol_signature(&resolved),
            "members" => self.read_symbol_members(&resolved, offset, limit),
            "references" => self.read_lsp_references(&resolved, offset, limit, inc).await,
            "implementations" => {
                self.read_lsp_implementations(&resolved, offset, limit, inc)
                    .await
            }
            "callers" => self.read_lsp_callers(&resolved, offset, limit, inc).await,
            "diagnostics" => self.read_file_diagnostics(&resolved.full_path).await,
            other => AgentResult::error(format!(
                "Unsupported read view '{other}' for TypeScript symbol '{}'. Use signature, body, members, references, implementations, callers, or diagnostics.",
                resolved.name
            )),
        }
    }

    async fn read_file_view(
        &self,
        full: &Path,
        view: &str,
        raw_view: &str,
        params: &Value,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        if let Some((s, e)) = parse_view_range(raw_view) {
            return self.read_line_range(full, s, e);
        }
        match view {
            "range" => {
                let s = get_usize(params, "startLine").unwrap_or(1);
                let e = get_usize(params, "endLine").unwrap_or(s + 180);
                self.read_line_range(full, s, e)
            }
            "content" => {
                let s = offset.saturating_add(1);
                let e = s + limit.max(200);
                self.read_line_range(full, s, e)
            }
            "skeleton" => self.read_file_skeleton(full),
            "diagnostics" => self.read_file_diagnostics(full).await,
            "auto" => {
                let Ok(text) = std::fs::read_to_string(full) else {
                    return AgentResult::error(format!("Failed to read '{}'.", full.display()));
                };
                if text.lines().count() <= 90 {
                    return self.read_line_range(full, 1, 90);
                }
                self.read_file_outline(full, offset, limit)
            }
            _ => self.read_file_outline(full, offset, limit),
        }
    }

    fn read_file_outline(&self, full: &Path, offset: usize, limit: usize) -> AgentResult {
        let Ok(content) = std::fs::read_to_string(full) else {
            return AgentResult::error(format!("Failed to read '{}'.", full.display()));
        };
        let rel = self.relative_path(full);
        let total_lines = content.lines().count();
        let prod_lines = count_ts_prod_lines(&rel, &content);
        let companion = resolve_angular_companion(full, Some(&content));

        let decls = if is_html_file(full) {
            parse_angular_html_outline(&content)
        } else {
            parse_ts_declarations(&content, is_tsx_or_jsx_file(full))
        };
        let total = decls.len();
        let page: Vec<Value> = decls
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|d| {
                let display = match &d.container {
                    Some(c) => format!("{c}.{}", d.name),
                    None => d.name.clone(),
                };
                let mut obj = json!({
                    "id": build_ts_symbol_id(&rel, d.start_line, d.name_column, &d.name),
                    "kind": d.kind,
                    "name": display,
                    "lines": format!("{}-{}", d.start_line, d.end_line),
                    "signature": d.signature,
                });
                if let Some(m) = d.members {
                    obj["members"] = json!(m);
                }
                if let Some(ng) = d.angular {
                    obj["angular"] = json!(ng);
                }
                obj
            })
            .collect();
        let returned = page.len();
        let truncated = offset + returned < total;

        let mut data = json!({
            "path": rel,
            "mode": "typescript",
            "totalLines": total_lines,
            "prodLines": prod_lines,
            "total": total,
            "returned": returned,
            "truncated": truncated,
            "declarations": page,
        });
        if truncated {
            data["nextOffset"] = json!(offset + returned);
        }

        let mut companion_note = String::new();
        if let Some(ref comp) = companion {
            let mut ng_obj = serde_json::Map::new();
            if let Some(ref sel) = comp.selector {
                ng_obj.insert("selector".to_string(), json!(sel));
            }
            if let Some(ref tpl) = comp.template_path {
                let tpl_rel = self.relative_path(tpl);
                companion_note = format!(", template='{tpl_rel}'");
                ng_obj.insert("pairedTemplate".to_string(), json!(tpl_rel));
            }
            if let Some(ref cpath) = comp.component_path {
                let comp_rel = self.relative_path(cpath);
                companion_note = format!(", component='{comp_rel}'");
                ng_obj.insert("pairedComponent".to_string(), json!(comp_rel));
            }
            if let Some(ref spath) = comp.style_path {
                ng_obj.insert("pairedStyle".to_string(), json!(self.relative_path(spath)));
            }
            data["angularCompanion"] = Value::Object(ng_obj);
        }

        AgentResult::ok(
            format!(
                "Outline of '{rel}' ({total_lines} lines, {prod_lines} prod, {total} declaration(s){companion_note})."
            ),
            data,
        )
    }

    fn read_file_skeleton(&self, full: &Path) -> AgentResult {
        let Ok(content) = std::fs::read_to_string(full) else {
            return AgentResult::error(format!("Failed to read '{}'.", full.display()));
        };
        let rel = self.relative_path(full);
        let skel = if is_ts_or_js_file(full) {
            build_ts_skeleton(&rel, &content, is_tsx_or_jsx_file(full))
        } else {
            content.lines().take(120).collect::<Vec<_>>().join("\n")
        };
        AgentResult::ok(
            format!("Skeleton of '{rel}' ({} lines).", content.lines().count()),
            json!({ "path": rel, "skeleton": skel }),
        )
    }

    fn read_line_range(&self, full: &Path, start: usize, end: usize) -> AgentResult {
        let Ok(content) = std::fs::read_to_string(full) else {
            return AgentResult::error(format!("Failed to read '{}'.", full.display()));
        };
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        if total == 0 {
            return AgentResult::ok(
                format!("{}: empty file.", self.relative_path(full)),
                json!({ "path": self.relative_path(full), "startLine": 1, "endLine": 0, "totalLines": 0, "content": "" }),
            );
        }
        let s = start.clamp(1, total);
        let e = end.clamp(s, total);
        let mut out = String::new();
        let mut actual_end = s;
        let mut truncated = false;
        for idx in s..=e {
            let line_str = format!("{idx:>4} | {}\n", lines[idx - 1]);
            if !out.is_empty() && out.len() + line_str.len() > 8_500 {
                truncated = true;
                break;
            }
            out.push_str(&line_str);
            actual_end = idx;
        }
        let rel = self.relative_path(full);
        let mut data = json!({
            "path": rel,
            "startLine": s,
            "endLine": actual_end,
            "totalLines": total,
            "truncated": truncated,
            "content": out,
        });
        if truncated {
            data["nextStartLine"] = json!(actual_end + 1);
        }
        AgentResult::ok(
            format!("{rel}:{s}-{actual_end} (of {total} lines)."),
            data,
        )
    }

    fn read_symbol_signature(&self, sym: &TsSymbolTarget) -> AgentResult {
        let content = std::fs::read_to_string(&sym.full_path).unwrap_or_default();
        let companion = resolve_angular_companion(&sym.full_path, Some(&content));
        let sig = sym
            .decl
            .as_ref()
            .map(|d| d.signature.clone())
            .unwrap_or_else(|| {
                content
                    .lines()
                    .nth(sym.line.saturating_sub(1))
                    .unwrap_or("")
                    .trim()
                    .to_string()
            });
        let mut data = json!({
            "id": build_ts_symbol_id(&sym.rel_path, sym.line, sym.col as usize + 1, &sym.name),
            "name": sym.name,
            "kind": sym.decl.as_ref().map(|d| d.kind.as_str()).unwrap_or("symbol"),
            "file": sym.rel_path,
            "line": sym.line,
            "signature": sig,
        });
        if let Some(ref d) = sym.decl {
            data["endLine"] = json!(d.end_line);
            if let Some(ref members) = d.members {
                data["members"] = json!(members);
            }
            if let Some(ref ng) = d.angular {
                data["angular"] = json!(ng);
            }
        }
        if let Some(comp) = companion {
            if let Some(tpl) = comp.template_path {
                data["pairedTemplate"] = json!(self.relative_path(&tpl));
            }
        }
        AgentResult::ok(
            format!("{} ({}:{}).", sym.name, sym.rel_path, sym.line),
            data,
        )
    }

    fn read_symbol_body(&self, sym: &TsSymbolTarget) -> AgentResult {
        let Ok(content) = std::fs::read_to_string(&sym.full_path) else {
            return AgentResult::error(format!("Failed to read '{}'.", sym.rel_path));
        };
        let lines: Vec<&str> = content.lines().collect();
        let start = sym.decl.as_ref().map(|d| d.start_line).unwrap_or(sym.line).max(1);
        let end = sym
            .decl
            .as_ref()
            .map(|d| d.end_line)
            .unwrap_or((start + 35).min(lines.len()))
            .min(lines.len());
        let shown_end = end.min(start + DEFAULT_BODY_MAX_LINES - 1);
        let body = format_numbered_lines(&lines, start, shown_end);
        let mut data = json!({
            "id": build_ts_symbol_id(&sym.rel_path, sym.line, sym.col as usize + 1, &sym.name),
            "name": sym.name,
            "file": sym.rel_path,
            "startLine": start,
            "endLine": shown_end,
            "truncated": shown_end < end,
            "body": body,
        });
        if let Some(comp) = resolve_angular_companion(&sym.full_path, Some(&content)) {
            if let Some(tpl) = comp.template_path {
                data["pairedTemplate"] = json!(self.relative_path(&tpl));
            }
        }
        AgentResult::ok(
            format!("{} ({}:{start}-{shown_end}).", sym.name, sym.rel_path),
            data,
        )
    }

    fn read_symbol_members(&self, sym: &TsSymbolTarget, offset: usize, limit: usize) -> AgentResult {
        let members = sym
            .decl
            .as_ref()
            .and_then(|d| d.members.clone())
            .unwrap_or_default();
        let total = members.len();
        let page: Vec<String> = members.into_iter().skip(offset).take(limit).collect();
        let returned = page.len();
        let truncated = offset + returned < total;
        AgentResult::ok(
            format!("{returned} of {total} member(s) of '{}'.", sym.name),
            json!({
                "name": sym.name,
                "file": sym.rel_path,
                "items": page,
                "returned": returned,
                "total": total,
                "truncated": truncated,
            }),
        )
    }

    async fn read_lsp_references(
        &self,
        sym: &TsSymbolTarget,
        offset: usize,
        limit: usize,
        inc: IncludeOpts,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}'.", sym.rel_path));
        };
        // Pre-open workspace `.ts` files mentioning `sym.name` so solution-style `tsconfig.json`
        // (`"files": []`, Angular 22 / Nx) reports 100% of cross-file references!
        self.preopen_symbol_mentioning_files(&client, &sym.name, &sym.full_path)
            .await;
        let resp = match client
            .send_request(
                "textDocument/references",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.col },
                    "context": { "includeDeclaration": true },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("references failed: {e}")),
        };

        let mut items = self.convert_locations(&resp);

        // Append Angular paired `.component.html` template references for component members!
        if let Some(comp) = resolve_angular_companion(&sym.full_path, None) {
            if let Some(tpl) = comp.template_path {
                if let Ok(html) = std::fs::read_to_string(&tpl) {
                    let tpl_rel = self.relative_path(&tpl);
                    for (line_1, text) in find_html_member_references(&html, &sym.name) {
                        items.push(json!({
                            "file": tpl_rel,
                            "line": line_1,
                            "col": 1,
                            "text": text,
                            "containingSymbol": "[template]",
                        }));
                    }
                }
            }
        }

        self.paginate_and_enrich_sites(
            items,
            offset,
            limit,
            inc,
            format!("reference(s) to '{}' ({}:{})", sym.name, sym.rel_path, sym.line),
        )
    }

    async fn read_lsp_implementations(
        &self,
        sym: &TsSymbolTarget,
        offset: usize,
        limit: usize,
        inc: IncludeOpts,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}'.", sym.rel_path));
        };
        self.preopen_symbol_mentioning_files(&client, &sym.name, &sym.full_path)
            .await;
        let resp = match client
            .send_request(
                "textDocument/implementation",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.col },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("implementations failed: {e}")),
        };
        let items = self.convert_locations(&resp);
        self.paginate_and_enrich_sites(
            items,
            offset,
            limit,
            inc,
            format!(
                "implementation(s) of '{}' ({}:{})",
                sym.name, sym.rel_path, sym.line
            ),
        )
    }

    async fn read_lsp_callers(
        &self,
        sym: &TsSymbolTarget,
        offset: usize,
        limit: usize,
        inc: IncludeOpts,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}'.", sym.rel_path));
        };
        self.preopen_symbol_mentioning_files(&client, &sym.name, &sym.full_path)
            .await;
        let resp = match client
            .send_request(
                "textDocument/references",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.col },
                    "context": { "includeDeclaration": false },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("callers failed: {e}")),
        };

        let mut items = self.convert_locations(&resp);
        // Attach paired Angular template call sites (e.g. `(click)="submitOrder()"`)!
        if let Some(comp) = resolve_angular_companion(&sym.full_path, None) {
            if let Some(tpl) = comp.template_path {
                if let Ok(html) = std::fs::read_to_string(&tpl) {
                    let tpl_rel = self.relative_path(&tpl);
                    for (line_1, text) in find_html_member_references(&html, &sym.name) {
                        items.push(json!({
                            "file": tpl_rel,
                            "line": line_1,
                            "col": 1,
                            "text": text,
                            "containingSymbol": "[template]",
                        }));
                    }
                }
            }
        }

        // Group references by enclosing symbol (`Class.method` / function / `[template]`).
        let mut grouped: Vec<Value> = Vec::new();
        let mut index_by_caller: HashMap<(String, String), usize> = HashMap::new();
        for item in items {
            let file = item.get("file").and_then(Value::as_str).unwrap_or("").to_string();
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(1);
            let text = item.get("text").and_then(Value::as_str).unwrap_or("").to_string();
            let caller_name = item
                .get("containingSymbol")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("{file}:{line}"));
            let key = (file.clone(), caller_name.clone());
            if let Some(&idx) = index_by_caller.get(&key) {
                if let Some(sites) = grouped[idx].get_mut("callSites").and_then(Value::as_array_mut) {
                    sites.push(json!({ "line": line, "text": text }));
                }
            } else {
                index_by_caller.insert(key, grouped.len());
                grouped.push(json!({
                    "name": caller_name,
                    "file": file,
                    "line": line,
                    "text": text,
                    "callSites": [{ "line": line, "text": text }],
                }));
            }
        }

        self.paginate_and_enrich_sites(
            grouped,
            offset,
            limit,
            inc,
            format!("caller(s) of '{}' ({}:{})", sym.name, sym.rel_path, sym.line),
        )
    }

    async fn read_file_diagnostics(&self, full: &Path) -> AgentResult {
        let client = match self.ensure_lsp_ready(Duration::from_secs(20)).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let diags = match client.get_diagnostics(full).await {
            Ok(d) => d,
            Err(e) => return AgentResult::error(format!("diagnostics failed: {e}")),
        };
        let errors = diags.iter().filter(|d| d.severity == "Error").count();
        let warnings = diags.iter().filter(|d| d.severity == "Warning").count();
        let rel = self.relative_path(full);
        let items: Vec<Value> = diags
            .into_iter()
            .map(|d| {
                json!({
                    "file": self.relative_path(Path::new(&d.file)),
                    "line": d.line,
                    "col": d.column,
                    "severity": d.severity,
                    "code": d.code,
                    "message": d.message,
                })
            })
            .collect();
        AgentResult::ok(
            format!("Diagnostics for '{rel}': {errors} error(s), {warnings} warning(s)."),
            json!({ "file": rel, "errors": errors, "warnings": warnings, "items": items }),
        )
    }

    // -------------------------------------------------------------------------
    // Tool: context (task mode)
    // -------------------------------------------------------------------------
    pub(crate) async fn handle_context(&self, params: &Value) -> AgentResult {
        let task = get_str(params, "task")
            .or_else(|| get_str(params, "target"))
            .unwrap_or("")
            .trim();
        if task.is_empty() {
            return AgentResult::error("context requires task or target/targets.");
        }
        let tokens: Vec<String> = task
            .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
            .filter(|w| w.len() >= 3)
            .map(|w| w.to_ascii_lowercase())
            .take(6)
            .collect();

        let mut hits = Vec::new();
        let mut seen = HashSet::new();
        for tok in tokens {
            for (score, item) in self.syntax_symbol_search(&tok, None, false).into_iter().take(8) {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if seen.insert(id) {
                    hits.push((score, item));
                }
            }
        }
        hits.sort_by_key(|b| std::cmp::Reverse(b.0));
        let top: Vec<Value> = hits.into_iter().take(12).map(|(_, v)| v).collect();
        AgentResult::ok(
            format!("TypeScript/Angular context: {} matching symbol(s).", top.len()),
            json!({ "task": task, "items": top }),
        )
    }

    // -------------------------------------------------------------------------
    // Solution-style tsconfig cross-file pre-opener (~3ms scan)
    // -------------------------------------------------------------------------
    pub(crate) async fn preopen_symbol_mentioning_files(
        &self,
        client: &crate::lsp::TsLspClient,
        symbol_name: &str,
        already_open: &Path,
    ) {
        let needle = symbol_name.trim();
        if needle.len() < 2 {
            return;
        }
        let root = self.inner.workspace_root.clone();
        let skip_key = path_key(already_open);
        let needle_owned = needle.to_string();
        let candidates: Vec<PathBuf> = tokio::task::spawn_blocking(move || {
            let files = enumerate_workspace_files(&root, &root, &["ts", "tsx", "mts", "cts"]);
            let mut hits = Vec::new();
            for f in files {
                if path_key(&f) == skip_key {
                    continue;
                }
                let norm = f.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
                if norm.contains("/node_modules/") || norm.ends_with(".d.ts") {
                    continue;
                }
                if let Ok(txt) = std::fs::read_to_string(&f) {
                    if txt.contains(&needle_owned) {
                        hits.push(f);
                        if hits.len() >= 40 {
                            break;
                        }
                    }
                }
            }
            hits
        })
        .await
        .unwrap_or_default();

        for path in candidates {
            let _ = client.sync_document(&path).await;
        }
    }

    // -------------------------------------------------------------------------
    // Symbol resolution & location conversion helpers
    // -------------------------------------------------------------------------
    pub(crate) async fn resolve_symbol_target(&self, raw: &str) -> Option<TsSymbolTarget> {
        let trimmed = raw.trim();

        // 1. Explicit handle `ts:<rel>:<line>:<col>:<name>`
        if let Some((rel, line, col, name)) = parse_ts_symbol_id(trimmed) {
            let full = resolve_existing_file(&self.inner.workspace_root, &rel)?;
            let text = std::fs::read_to_string(&full).ok()?;
            let decls = parse_ts_declarations(&text, is_tsx_or_jsx_file(&full));
            let decl = decls
                .into_iter()
                .find(|d| d.name == name && d.start_line.abs_diff(line) <= 2);
            let utf16_col = text
                .lines()
                .nth(line.saturating_sub(1))
                .map(|l| byte_col_to_utf16(l, col.saturating_sub(1)))
                .unwrap_or(col.saturating_sub(1) as u32);
            return Some(TsSymbolTarget {
                rel_path: self.relative_path(&full),
                full_path: full,
                line,
                col: utf16_col,
                name,
                decl,
            });
        }

        // 2. File-qualified `path::symbol`
        if let Some((file_part, sym_part)) = trimmed.split_once("::") {
            if let Some(full) = resolve_existing_file(&self.inner.workspace_root, file_part.trim()) {
                let text = std::fs::read_to_string(&full).ok()?;
                let decls = parse_ts_declarations(&text, is_tsx_or_jsx_file(&full));
                let target_sym = sym_part.trim();
                let found = decls.into_iter().find(|d| {
                    d.name == target_sym
                        || d.container
                            .as_deref()
                            .is_some_and(|c| format!("{c}.{}", d.name) == target_sym)
                })?;
                let utf16_col = text
                    .lines()
                    .nth(found.start_line.saturating_sub(1))
                    .map(|l| byte_col_to_utf16(l, found.name_column.saturating_sub(1)))
                    .unwrap_or(0);
                return Some(TsSymbolTarget {
                    rel_path: self.relative_path(&full),
                    full_path: full,
                    line: found.start_line,
                    col: utf16_col,
                    name: found.name.clone(),
                    decl: Some(found),
                });
            }
        }

        // 3. `Class.method` or bare symbol name -> search via LSP/syntax
        let (owner_filter, sym_name) = match trimmed.rsplit_once('.') {
            Some((o, m)) if !o.is_empty() && !m.is_empty() && !o.contains('/') && !o.contains('\\') => {
                (Some(o), m)
            }
            _ => (None, trimmed),
        };
        let search_res = self
            .handle_search(&json!({ "query": sym_name, "limit": 20 }))
            .await;
        let items = search_res
            .data
            .as_ref()
            .and_then(|d| d.get("items"))
            .and_then(Value::as_array)?;
        let best = items.iter().find(|it| {
            let n = it.get("name").and_then(Value::as_str).unwrap_or("");
            let cont = it.get("container").and_then(Value::as_str).unwrap_or("");
            match owner_filter {
                Some(owner) => {
                    (n.eq_ignore_ascii_case(sym_name) && cont.eq_ignore_ascii_case(owner))
                        || n.eq_ignore_ascii_case(&format!("{owner}.{sym_name}"))
                }
                None => n.eq_ignore_ascii_case(sym_name),
            }
        }).or_else(|| items.first())?;
        let id = best.get("id").and_then(Value::as_str)?;
        if let Some((rel, line, col, name)) = parse_ts_symbol_id(id) {
            let full = resolve_existing_file(&self.inner.workspace_root, &rel)?;
            let text = std::fs::read_to_string(&full).ok()?;
            let decls = parse_ts_declarations(&text, is_tsx_or_jsx_file(&full));
            let decl = decls
                .into_iter()
                .find(|d| d.name == name && d.start_line.abs_diff(line) <= 3);
            let utf16_col = text
                .lines()
                .nth(line.saturating_sub(1))
                .map(|l| byte_col_to_utf16(l, col.saturating_sub(1)))
                .unwrap_or(col.saturating_sub(1) as u32);
            return Some(TsSymbolTarget {
                rel_path: self.relative_path(&full),
                full_path: full,
                line,
                col: utf16_col,
                name,
                decl,
            });
        }
        None
    }

    pub(crate) fn convert_locations(&self, resp: &Value) -> Vec<Value> {
        let raw_list: Vec<&Value> = match resp {
            Value::Array(arr) => arr.iter().collect(),
            Value::Object(_) => vec![resp],
            _ => Vec::new(),
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cache: HashMap<PathBuf, (Vec<String>, Vec<TsDeclaration>)> = HashMap::new();

        for loc in raw_list {
            let uri = loc
                .get("uri")
                .or_else(|| loc.get("targetUri"))
                .and_then(Value::as_str);
            let range = loc
                .get("range")
                .or_else(|| loc.get("targetSelectionRange"))
                .or_else(|| loc.get("targetRange"));
            let (Some(uri), Some(range)) = (uri, range) else {
                continue;
            };
            let Some(full) = uri_to_path(uri) else {
                continue;
            };
            if !is_inside_workspace(&self.inner.workspace_root, &full) {
                continue;
            }
            let norm = normalize_path(&full);
            let line_1 = range
                .get("start")
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;
            let col_1 = range
                .get("start")
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;
            if !seen.insert((path_key(&norm), line_1)) {
                continue;
            }
            let rel = self.relative_path(&norm);
            let (lines, decls) = cache.entry(norm.clone()).or_insert_with(|| {
                let txt = std::fs::read_to_string(&norm).unwrap_or_default();
                let ls = txt.lines().map(ToString::to_string).collect();
                let ds = if is_ts_or_js_file(&norm) {
                    parse_ts_declarations(&txt, is_tsx_or_jsx_file(&norm))
                } else {
                    Vec::new()
                };
                (ls, ds)
            });
            let text = lines
                .get(line_1.saturating_sub(1))
                .map(|s| s.trim().chars().take(160).collect::<String>())
                .unwrap_or_default();
            let enclosing = decls
                .iter()
                .filter(|d| line_1 >= d.start_line && line_1 <= d.end_line)
                .min_by_key(|d| d.end_line.saturating_sub(d.start_line))
                .map(|d| match &d.container {
                    Some(c) => format!("{c}.{}", d.name),
                    None => d.name.clone(),
                });
            let mut item = json!({
                "file": rel,
                "line": line_1,
                "col": col_1,
                "text": text,
            });
            if let Some(enc) = enclosing {
                item["containingSymbol"] = json!(enc);
            }
            out.push(item);
        }
        out
    }

    fn paginate_and_enrich_sites(
        &self,
        items: Vec<Value>,
        offset: usize,
        limit: usize,
        inc: IncludeOpts,
        label: String,
    ) -> AgentResult {
        let total = items.len();
        let mut page: Vec<Value> = items.into_iter().skip(offset).take(limit).collect();
        let returned = page.len();
        let truncated = offset + returned < total;

        let mut body_truncated = false;
        if inc.mode != IncludeMode::None {
            let mut used = 0usize;
            let mut file_cache: HashMap<String, (Vec<String>, Vec<TsDeclaration>)> = HashMap::new();
            for item in &mut page {
                let Some(file) = item.get("file").and_then(Value::as_str).map(ToString::to_string)
                else {
                    continue;
                };
                let line = item.get("line").and_then(Value::as_u64).unwrap_or(1) as usize;
                let (lines, decls) = file_cache.entry(file.clone()).or_insert_with(|| {
                    let full = self.inner.workspace_root.join(&file);
                    let txt = std::fs::read_to_string(&full).unwrap_or_default();
                    let ls = txt.lines().map(ToString::to_string).collect();
                    let ds = if is_ts_or_js_file(&full) {
                        parse_ts_declarations(&txt, is_tsx_or_jsx_file(&full))
                    } else {
                        Vec::new()
                    };
                    (ls, ds)
                });
                if lines.is_empty() {
                    continue;
                }
                let line_refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                match inc.mode {
                    IncludeMode::Body => {
                        let (s, e) = decls
                            .iter()
                            .filter(|d| line >= d.start_line && line <= d.end_line)
                            .min_by_key(|d| d.end_line.saturating_sub(d.start_line))
                            .map(|d| (d.start_line, d.end_line))
                            .unwrap_or((line.saturating_sub(3).max(1), (line + 12).min(lines.len())));
                        let shown_end = e.min(s + inc.max_lines - 1);
                        let body = format_numbered_lines(&line_refs, s, shown_end);
                        if used > 0 && used + body.len() > inc.budget {
                            body_truncated = true;
                            break;
                        }
                        used += body.len();
                        item["body"] = json!(body);
                    }
                    IncludeMode::Context => {
                        let ctx = inc.context_lines.max(1);
                        let s = line.saturating_sub(ctx).max(1);
                        let e = (line + ctx).min(lines.len());
                        let snippet = format_numbered_lines(&line_refs, s, e);
                        if used > 0 && used + snippet.len() > inc.budget {
                            body_truncated = true;
                            break;
                        }
                        used += snippet.len();
                        item["context"] = json!(snippet);
                    }
                    IncludeMode::None => {}
                }
            }
        }

        let mut data = json!({
            "items": page,
            "returned": returned,
            "total": total,
            "truncated": truncated,
        });
        if truncated {
            data["nextOffset"] = json!(offset + returned);
        }
        if body_truncated {
            data["bodyTruncated"] = json!(true);
        }
        AgentResult::ok(format!("{returned} of {total} {label}."), data)
    }
}

fn rank_ts_symbol(name: &str, kind: &str, rel: &str, query: &str) -> i32 {
    let n = name.to_ascii_lowercase();
    let q = query.to_ascii_lowercase();
    let mut score = if n == q {
        120
    } else if n.starts_with(&q) {
        80
    } else if n.contains(&q) {
        40
    } else {
        15
    };
    if matches!(kind, "class" | "interface" | "type" | "enum") {
        score += 20;
    }
    if rel.to_ascii_lowercase().ends_with(".spec.ts")
        || rel.to_ascii_lowercase().ends_with(".test.ts")
    {
        score -= 25;
    }
    score
}

fn format_numbered_lines(lines: &[&str], start_1: usize, end_1: usize) -> String {
    let mut out = String::new();
    let s = start_1.max(1);
    let e = end_1.min(lines.len());
    for i in s..=e {
        out.push_str(&format!("{i}: {}\n", lines[i - 1]));
    }
    out
}

fn parse_line_range(target: &str) -> Option<(&str, usize, usize)> {
    let idx = target.rfind(':')?;
    let (file, tail) = target.split_at(idx);
    let range = &tail[1..];
    let (a, b) = range.split_once('-')?;
    let s: usize = a.parse().ok()?;
    let e: usize = b.parse().ok()?;
    if file.is_empty() || s == 0 || e < s {
        return None;
    }
    Some((file, s, e))
}

fn parse_view_range(raw: &str) -> Option<(usize, usize)> {
    let (a, b) = raw.split_once('-')?;
    let s: usize = a.trim().parse().ok()?;
    let e: usize = b.trim().parse().ok()?;
    (s > 0 && e >= s).then_some((s, e))
}
