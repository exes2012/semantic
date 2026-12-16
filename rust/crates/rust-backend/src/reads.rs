use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::backend::{
    build_symbol_id, get_arg_str, get_arg_usize, get_str, get_usize, lsp_ready_timeout, paginate,
    truncate_snippet, RustWorkspaceBackend,
};
use crate::lsp::RustLspClient;
use crate::protocol::{byte_col_to_utf16, map_lsp_symbol_kind};
use crate::syntax::{
    extract_block_range_at_line, extract_header_at_line, extract_members_in_range, find_at_line,
    find_by_name, find_trait_impl_header_line, parse_declarations, RustDeclaration,
};
use crate::uri::{
    find_missing_file_hint, is_inside_workspace, is_rust_file, normalize_path, path_key,
    resolve_existing_file, uri_to_path, MissingFileHint,
};
use crate::AgentResult;

const DEFAULT_LIST_LIMIT: usize = 60;
const MAX_LIST_LIMIT: usize = 500;
const DEFAULT_BODY_MAX_LINES: usize = 220;
const DEFAULT_INCLUDE_MAX_LINES: usize = 35;
const DEFAULT_INCLUDE_BUDGET: usize = 8_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncludeMode {
    None,
    Context,
    Body,
}

#[derive(Debug, Clone, Copy)]
struct ReadIncludeOptions {
    mode: IncludeMode,
    context_lines: usize,
    max_lines: usize,
    budget: usize,
}

impl ReadIncludeOptions {
    fn from_params(params: &Value) -> Self {
        let raw_include = get_arg_str(params, "include")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let explicit_ctx = get_arg_usize(params, "contextLines");
        let mode = match raw_include.as_str() {
            "body" | "full" => IncludeMode::Body,
            "context" | "snippet" | "window" => IncludeMode::Context,
            "none" | "false" => IncludeMode::None,
            _ if explicit_ctx.is_some_and(|n| n > 0) => IncludeMode::Context,
            _ => IncludeMode::None,
        };
        let context_lines = explicit_ctx
            .unwrap_or(if mode == IncludeMode::Context { 3 } else { 0 })
            .min(15);
        let max_lines = get_arg_usize(params, "maxLines")
            .unwrap_or(DEFAULT_INCLUDE_MAX_LINES)
            .clamp(5, 150);
        let budget = get_usize(params, "budget")
            .unwrap_or(DEFAULT_INCLUDE_BUDGET)
            .clamp(500, 40_000);
        Self {
            mode,
            context_lines,
            max_lines,
            budget,
        }
    }
}

/// Resolved symbol position in a Rust workspace.
#[derive(Debug, Clone)]
pub(crate) struct RustSymbolTarget {
    pub full_path: PathBuf,
    pub rel_path: String,
    /// 1-based line number of the symbol identifier.
    pub line: usize,
    /// 0-based UTF-16 character column of the symbol identifier.
    pub column: u32,
    pub name: String,
    pub syntax_decl: Option<RustDeclaration>,
}

enum FileSymbolLookup {
    NotFileSymbol,
    Found(RustSymbolTarget),
    NotDeclaredInFile { req_rel: String, sym_part: String },
}

impl RustWorkspaceBackend {
    pub(crate) async fn handle_read(&self, params: &Value) -> AgentResult {
        let target = get_str(params, "target").unwrap_or("").trim();
        if target.is_empty() {
            return AgentResult::error(
                "read requires a file path, path:line, path:start-end, path::symbol, Type::method, or symbol name.",
            );
        }

        let raw_view = get_str(params, "view").unwrap_or("auto").trim();
        let view = raw_view.to_ascii_lowercase();
        let explicit_limit = get_usize(params, "limit");
        let explicit_offset = get_usize(params, "offset");
        let limit = explicit_limit
            .unwrap_or(DEFAULT_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT);
        let offset = explicit_offset.unwrap_or(0);

        // 1. Line range target `file:start-end`
        if let Some((range_file, start, end)) = parse_line_range(target) {
            if let Some(full) = resolve_existing_file(&self.inner.workspace_root, range_file) {
                return self.read_line_range(&full, start, end);
            }
            if let Some(hint) = find_missing_file_hint(&self.inner.workspace_root, range_file) {
                return missing_file_hint_result(hint);
            }
        }

        // 2. Plain existing file target
        if let Some(plain_file) = resolve_existing_file(&self.inner.workspace_root, target) {
            return self
                .read_file_view(&plain_file, &view, raw_view, params, offset, limit)
                .await;
        }

        // 3. If target looks like a missing `.rs` file or directory with submodules -> actionable hint!
        if looks_like_file_path(target) {
            if let Some(hint) = find_missing_file_hint(&self.inner.workspace_root, target) {
                return missing_file_hint_result(hint);
            }
        }

        // 4. Resolve symbol target (`rs:...`, `file:line`, `file::symbol`, `Type::method`, bare symbol)
        let (resolved, miss_note) = match self.resolve_symbol_target_for_read(target).await {
            Ok(v) => v,
            Err(err_res) => {
                if let Some(hint) = find_missing_file_hint(&self.inner.workspace_root, target) {
                    return missing_file_hint_result(hint);
                }
                return err_res;
            }
        };

        // Determine effective view for a resolved symbol.
        let effective_view = if view == "auto" {
            let is_file_symbol = target
                .split_once("::")
                .is_some_and(|(lhs, _)| resolve_existing_file(&self.inner.workspace_root, lhs).is_some());
            if is_file_symbol { "body" } else { "signature" }
        } else {
            view.as_str()
        };

        let include_opts = ReadIncludeOptions::from_params(params);
        let mut res = match effective_view {
            "body" => self.read_symbol_body(&resolved, get_usize(params, "budget")).await,
            "signature" => {
                self.read_symbol_signature(&resolved, explicit_offset, explicit_limit)
                    .await
            }
            "members" => self.read_symbol_members(&resolved, offset, limit).await,
            "references" => {
                self.read_lsp_references(&resolved, offset, limit, include_opts)
                    .await
            }
            "callers" => {
                self.read_lsp_callers(&resolved, offset, limit, include_opts)
                    .await
            }
            "callees" => {
                self.read_lsp_callees(&resolved, offset, limit, include_opts)
                    .await
            }
            "implementations" => {
                self.read_lsp_implementations(&resolved, offset, limit, include_opts)
                    .await
            }
            "diagnostics" => {
                self.read_file_diagnostics(&resolved.full_path, params, offset, limit)
                    .await
            }
            "outline" | "skeleton" => {
                self.read_rust_outline(&resolved.full_path, explicit_offset, explicit_limit)
                    .await
            }
            "range" => {
                let start = get_arg_usize(params, "startLine").unwrap_or(resolved.line);
                let end = get_arg_usize(params, "endLine").unwrap_or(
                    resolved
                        .syntax_decl
                        .as_ref()
                        .map(|d| d.end_line)
                        .unwrap_or(start + 60),
                );
                self.read_line_range(&resolved.full_path, start, end)
            }
            other => AgentResult::error(format!(
                "Unsupported Rust read view '{other}'. Supported: outline, skeleton, signature, members, body, range, callers, callees, references, implementations, diagnostics."
            )),
        };
        if let Some(note) = miss_note {
            if !res.status.eq_ignore_ascii_case("error") {
                res.summary = format!("{note}; {}", res.summary);
                if let Some(Value::Object(ref mut map)) = res.data {
                    map.insert("resolvedNote".to_string(), json!(note));
                }
            }
        }
        res
    }

    async fn read_file_view(
        &self,
        full_path: &Path,
        view: &str,
        raw_view: &str,
        params: &Value,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        if view == "diagnostics" {
            return self
                .read_file_diagnostics(full_path, params, offset, limit)
                .await;
        }

        // Support `view="40-80"` shorthand
        if let Some((s, e)) = parse_bare_line_range(raw_view) {
            return self.read_line_range(full_path, s, e);
        }

        if let Some(start) = get_arg_usize(params, "startLine") {
            let end = get_arg_usize(params, "endLine").unwrap_or(start + 79);
            return self.read_line_range(full_path, start, end);
        }

        if matches!(view, "body" | "range" | "content") || !is_rust_file(full_path) {
            return self.read_line_range(full_path, 1, 200);
        }

        self.read_rust_outline(full_path, get_usize(params, "offset"), get_usize(params, "limit"))
            .await
    }

    async fn read_rust_outline(
        &self,
        full_path: &Path,
        explicit_offset: Option<usize>,
        explicit_limit: Option<usize>,
    ) -> AgentResult {
        let Ok(content) = tokio::fs::read_to_string(full_path).await else {
            return AgentResult::error(format!("Failed to read '{}'.", full_path.display()));
        };
        let total_lines = content.lines().count();
        let rel = self.relative_path(full_path);

        // Prefer semantic `textDocument/documentSymbol` when warm; auto-respawn if crashed.
        if let Some(client) = self.current_lsp_or_respawn() {
            if client.is_warm() {
                if let Ok((uri, _)) = client.sync_document(full_path).await {
                    if let Ok(resp) = client
                        .send_request(
                            "textDocument/documentSymbol",
                            Some(json!({ "textDocument": { "uri": uri } })),
                        )
                        .await
                    {
                        if let Some(arr) = resp.as_array() {
                            if !arr.is_empty() {
                                let decls = convert_document_symbols(arr, &content, &rel);
                                return build_outline_result(
                                    &rel,
                                    "semantic",
                                    (total_lines, count_rust_prod_lines(&content)),
                                    decls,
                                    explicit_offset,
                                    explicit_limit,
                                    false,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Fast syntax outliner fallback when cold.
        let parsed = parse_declarations(&content);
        let items: Vec<Value> = parsed
            .into_iter()
            .map(|d| {
                let display_name = match &d.container {
                    Some(c) => format!("{c}::{}", d.name),
                    None => d.name.clone(),
                };
                let mut obj = json!({
                    "id": build_symbol_id(&rel, d.start_line, d.name_column, &d.name),
                    "kind": d.kind,
                    "name": display_name,
                    "lines": format!("{}-{}", d.start_line, d.end_line),
                    "signature": d.signature,
                });
                if let Some(members) = d.members {
                    obj["memberCount"] = json!(members.len());
                    obj["members"] = json!(members);
                }
                obj
            })
            .collect();

        build_outline_result(
            &rel,
            "syntax",
            (total_lines, count_rust_prod_lines(&content)),
            items,
            explicit_offset,
            explicit_limit,
            !self.is_warm(),
        )
    }

    fn read_line_range(&self, full_path: &Path, start_line: usize, end_line: usize) -> AgentResult {
        let Ok(content) = std::fs::read_to_string(full_path) else {
            return AgentResult::error(format!("Failed to read '{}'.", full_path.display()));
        };
        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();
        let start = start_line.clamp(1, total_lines.max(1));
        let end = end_line.clamp(start, total_lines.min(start.saturating_add(399)));
        let truncated = end < end_line.min(total_lines);

        let mut out = String::new();
        for idx in start..=end {
            if let Some(line) = lines.get(idx - 1) {
                out.push_str(&format!("{idx}: {line}\n"));
            }
        }

        let rel = self.relative_path(full_path);
        AgentResult::ok(
            format!("{rel}:{start}-{end} of {total_lines} lines."),
            json!({
                "path": rel,
                "startLine": start,
                "endLine": end,
                "totalLines": total_lines,
                "truncated": truncated,
                "content": out,
            }),
        )
    }

    async fn read_symbol_body(&self, sym: &RustSymbolTarget, budget: Option<usize>) -> AgentResult {
        // Sync disk edits if warm so LSP state stays consistent; auto-respawn if crashed.
        if let Some(client) = self.current_lsp_or_respawn() {
            if client.is_warm() {
                let _ = client.sync_all_opened_docs().await;
                let _ = client.sync_document(&sym.full_path).await;
            }
        }

        let Ok(content) = tokio::fs::read_to_string(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to read '{}'.", sym.rel_path));
        };
        let lines: Vec<&str> = content.lines().collect();
        let start = sym
            .syntax_decl
            .as_ref()
            .map(|d| d.start_line)
            .unwrap_or(sym.line)
            .max(1);
        let end = sym
            .syntax_decl
            .as_ref()
            .map(|d| d.end_line)
            .unwrap_or_else(|| lines.len().min(start + 60))
            .min(lines.len().max(1));

        let max_lines = match budget {
            Some(b) if b > 0 => (b / 12).clamp(30, 600),
            _ => DEFAULT_BODY_MAX_LINES,
        };
        let total_span = end.saturating_sub(start) + 1;
        let truncated = total_span > max_lines;
        let actual_end = if truncated {
            start + max_lines - 1
        } else {
            end
        };

        let mut out = String::new();
        for idx in start..=actual_end {
            if let Some(line) = lines.get(idx - 1) {
                out.push_str(&format!("{idx}: {line}\n"));
            }
        }

        let suffix = if truncated {
            format!(", shown through {actual_end} of {end}")
        } else {
            String::new()
        };
        AgentResult::ok(
            format!("{} ({}:{}-{}{suffix}).", sym.name, sym.rel_path, start, end),
            json!({
                "id": build_symbol_id(&sym.rel_path, sym.line, sym.column, &sym.name),
                "name": sym.name,
                "file": sym.rel_path,
                "startLine": start,
                "endLine": end,
                "shownEndLine": actual_end,
                "totalLines": total_span,
                "truncated": truncated,
                "content": out,
            }),
        )
    }

    async fn read_symbol_signature(
        &self,
        sym: &RustSymbolTarget,
        explicit_offset: Option<usize>,
        explicit_limit: Option<usize>,
    ) -> AgentResult {
        let hover_text = self.try_hover(sym).await;
        let content = tokio::fs::read_to_string(&sym.full_path)
            .await
            .unwrap_or_default();

        // Extract ALL struct fields / enum variants cleanly around the symbol range (NO 40-cap!).
        let decl = sym.syntax_decl.clone().or_else(|| {
            let parsed = parse_declarations(&content);
            find_at_line(&parsed, sym.line)
                .filter(|d| d.start_line == sym.line || hover_text.is_none())
                .cloned()
        });

        let kind = decl.as_ref().map(|d| d.kind.clone());
        let start_line = decl.as_ref().map(|d| d.start_line).unwrap_or(sym.line);
        let end_line = decl.as_ref().map(|d| d.end_line);
        let signature = decl
            .as_ref()
            .map(|d| d.signature.clone())
            .or_else(|| extract_header_at_line(&content, sym.line));

        let all_members: Option<Vec<String>> = decl.as_ref().and_then(|d| {
            d.members.clone().or_else(|| {
                extract_members_in_range(&content, &d.kind, d.start_line, d.end_line)
            })
        });

        let mut data = json!({
            "id": build_symbol_id(&sym.rel_path, sym.line, sym.column, &sym.name),
            "name": sym.name,
            "kind": kind,
            "file": sym.rel_path,
            "line": start_line,
            "endLine": end_line,
            "signature": signature,
            "hover": hover_text,
        });

        if let Some(members) = all_members {
            let total = members.len();
            if explicit_offset.is_some() || explicit_limit.is_some() {
                let offset = explicit_offset.unwrap_or(0);
                let limit = explicit_limit.unwrap_or(total.max(1)).clamp(1, MAX_LIST_LIMIT);
                let items: Vec<Value> = members.into_iter().map(Value::String).collect();
                let page = paginate(items, offset, limit);
                data["totalMembers"] = json!(total);
                data["members"] = page["items"].clone();
                data["membersPage"] = page;
            } else {
                // Return ALL fields/variants without any silent 40-field cap!
                data["totalMembers"] = json!(total);
                data["truncated"] = json!(false);
                data["members"] = json!(members);
            }
        }

        AgentResult::ok(
            format!("{} at {}:{}.", sym.name, sym.rel_path, start_line),
            data,
        )
        .with_degraded(!self.is_warm() && hover_text.is_none())
    }

    async fn read_symbol_members(
        &self,
        sym: &RustSymbolTarget,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        let content = tokio::fs::read_to_string(&sym.full_path)
            .await
            .unwrap_or_default();
        let decls = parse_declarations(&content);

        let fields_or_variants: Vec<Value> = sym
            .syntax_decl
            .as_ref()
            .and_then(|d| d.members.as_ref())
            .map(|m| {
                m.iter()
                    .map(|entry| json!({ "kind": "field_or_variant", "signature": entry }))
                    .collect()
            })
            .unwrap_or_default();

        let methods: Vec<Value> = decls
            .iter()
            .filter(|d| {
                d.kind == "fn"
                    && d.container
                        .as_deref()
                        .is_some_and(|c| c == sym.name || c.ends_with(&format!("::{}", sym.name)))
            })
            .map(|d| {
                json!({
                    "id": build_symbol_id(&sym.rel_path, d.start_line, d.name_column, &d.name),
                    "kind": "method",
                    "name": d.name,
                    "lines": format!("{}-{}", d.start_line, d.end_line),
                    "signature": d.signature,
                })
            })
            .collect();

        let field_count = fields_or_variants.len();
        let method_count = methods.len();
        let mut combined = Vec::with_capacity(field_count + method_count);
        combined.extend(fields_or_variants);
        combined.extend(methods);

        let mut page = paginate(combined, offset, limit);
        page["id"] = json!(build_symbol_id(&sym.rel_path, sym.line, sym.column, &sym.name));
        page["name"] = json!(sym.name);
        page["file"] = json!(sym.rel_path);
        page["line"] = json!(sym.line);
        page["fieldOrVariantCount"] = json!(field_count);
        page["methodCount"] = json!(method_count);

        AgentResult::ok(
            format!(
                "Members of '{}' in {}: {field_count} field(s)/variant(s), {method_count} method(s).",
                sym.name, sym.rel_path
            ),
            page,
        )
    }

    async fn read_lsp_references(
        &self,
        sym: &RustSymbolTarget,
        offset: usize,
        limit: usize,
        include: ReadIncludeOptions,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}' to LSP.", sym.rel_path));
        };

        let resp = match client
            .send_request(
                "textDocument/references",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                    "context": { "includeDeclaration": true },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("LSP references failed: {e}")),
        };

        let hits = self.convert_location_list(resp.as_array());
        let mut page = paginate(hits, offset, limit);
        self.enrich_graph_page(&mut page, include, true);
        AgentResult::ok(
            format!(
                "{} reference(s) to '{}' ({}:{}).",
                page["total"], sym.name, sym.rel_path, sym.line
            ),
            page,
        )
    }

    async fn read_lsp_implementations(
        &self,
        sym: &RustSymbolTarget,
        offset: usize,
        limit: usize,
        include: ReadIncludeOptions,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;
        let Ok((uri, _)) = client.sync_document(&sym.full_path).await else {
            return AgentResult::error(format!("Failed to sync '{}' to LSP.", sym.rel_path));
        };

        let resp = match client
            .send_request(
                "textDocument/implementation",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                })),
            )
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("LSP implementation lookup failed: {e}")),
        };

        let vec_single;
        let list_opt = if let Some(arr) = resp.as_array() {
            Some(arr)
        } else if resp.is_object() {
            vec_single = vec![resp];
            Some(&vec_single)
        } else {
            None
        };

        // Collect LSP implementations and augment trait targets with compiler-verified `textDocument/references`
        // matching `impl ... <Trait> ... for` so function-local and test-local impls (missed by rust-analyzer
        // `textDocument/implementation`) are NEVER silently dropped.
        let mut file_cache: HashMap<PathBuf, String> = HashMap::new();
        let mut seen: HashSet<(String, usize)> = HashSet::new();
        let mut hits: Vec<Value> = Vec::new();
        let is_trait_candidate = sym
            .syntax_decl
            .as_ref()
            .is_none_or(|d| d.kind == "trait");

        if let Some(locs) = list_opt {
            self.collect_impl_locations(
                locs,
                is_trait_candidate.then_some(sym.name.as_str()),
                false,
                &mut file_cache,
                &mut seen,
                &mut hits,
            );
        }

        if is_trait_candidate {
            if let Ok(refs_resp) = client
                .send_request(
                    "textDocument/references",
                    Some(json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                        "context": { "includeDeclaration": false },
                    })),
                )
                .await
            {
                if let Some(ref_locs) = refs_resp.as_array() {
                    self.collect_impl_locations(
                        ref_locs,
                        Some(sym.name.as_str()),
                        true,
                        &mut file_cache,
                        &mut seen,
                        &mut hits,
                    );
                }
            }
        }

        hits.sort_by(|a, b| {
            a.get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase()
                .cmp(
                    &b.get("file")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase(),
                )
                .then_with(|| {
                    a.get("line")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                        .cmp(&b.get("line").and_then(Value::as_u64).unwrap_or(0))
                })
        });

        let mut page = paginate(hits, offset, limit);
        self.enrich_graph_page(&mut page, include, false);
        AgentResult::ok(
            format!("{} implementation(s) of '{}'.", page["total"], sym.name),
            page,
        )
    }

    async fn read_lsp_callers(
        &self,
        sym: &RustSymbolTarget,
        offset: usize,
        limit: usize,
        include: ReadIncludeOptions,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;

        let Some(item) = self.prepare_call_hierarchy_item(&client, sym).await else {
            return self
                .read_lsp_references(sym, offset, limit, include)
                .await;
        };

        let resp = match client
            .send_request("callHierarchy/incomingCalls", Some(json!({ "item": item })))
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("LSP incomingCalls failed: {e}")),
        };

        let callers = self.parse_call_hierarchy_results(resp.as_array(), "from", None);
        if callers.is_empty()
            && sym
                .syntax_decl
                .as_ref()
                .is_some_and(|d| d.kind != "fn")
        {
            return self
                .read_lsp_references(sym, offset, limit, include)
                .await;
        }

        let mut page = paginate(callers, offset, limit);
        self.enrich_graph_page(&mut page, include, false);
        AgentResult::ok(
            format!("{} caller(s) of '{}'.", page["total"], sym.name),
            page,
        )
    }

    async fn read_lsp_callees(
        &self,
        sym: &RustSymbolTarget,
        offset: usize,
        limit: usize,
        include: ReadIncludeOptions,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };
        let _ = client.sync_all_opened_docs().await;

        let Some(item) = self.prepare_call_hierarchy_item(&client, sym).await else {
            return AgentResult::ok(
                format!("No call hierarchy available for '{}'.", sym.name),
                paginate(Vec::new(), offset, limit),
            );
        };

        let resp = match client
            .send_request("callHierarchy/outgoingCalls", Some(json!({ "item": item })))
            .await
        {
            Ok(v) => v,
            Err(e) => return AgentResult::error(format!("LSP outgoingCalls failed: {e}")),
        };

        // For outgoingCalls, `fromRanges` live in the caller's file (`sym.full_path`)!
        let callees =
            self.parse_call_hierarchy_results(resp.as_array(), "to", Some(&sym.full_path));
        let mut page = paginate(callees, offset, limit);
        self.enrich_graph_page(&mut page, include, false);
        AgentResult::ok(
            format!("{} callee(s) of '{}'.", page["total"], sym.name),
            page,
        )
    }

    async fn read_file_diagnostics(
        &self,
        full_path: &Path,
        params: &Value,
        offset: usize,
        limit: usize,
    ) -> AgentResult {
        let client = match self.ensure_lsp_ready(lsp_ready_timeout()).await {
            Ok(c) => c,
            Err(msg) => return AgentResult::error(msg),
        };

        let diags = match client.get_diagnostics(full_path).await {
            Ok(d) => d,
            Err(e) => return AgentResult::error(format!("Diagnostics failed: {e}")),
        };

        let severity_filter = get_arg_str(params, "severity");
        let code_filter = get_arg_str(params, "code");

        let mut filtered: Vec<_> = diags
            .into_iter()
            .filter(|d| {
                severity_filter.is_none_or(|s| d.severity.eq_ignore_ascii_case(s))
                    && code_filter.is_none_or(|c| {
                        d.code
                            .as_deref()
                            .is_some_and(|dc| dc.to_ascii_lowercase().contains(&c.to_ascii_lowercase()))
                    })
            })
            .collect();
        filtered.sort_by(|a, b| {
            let rank = |s: &str| if s.eq_ignore_ascii_case("error") { 0 } else { 1 };
            rank(&a.severity)
                .cmp(&rank(&b.severity))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
        });

        let errors = filtered.iter().filter(|d| d.severity == "Error").count();
        let warnings = filtered.iter().filter(|d| d.severity == "Warning").count();
        let items: Vec<Value> = filtered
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

        let rel = self.relative_path(full_path);
        let mut page = paginate(items, offset, limit);
        page["file"] = json!(rel);
        page["errors"] = json!(errors);
        page["warnings"] = json!(warnings);

        AgentResult::ok(
            format!(
                "{} diagnostic(s) in '{rel}' ({errors} error(s), {warnings} warning(s)).",
                page["total"]
            ),
            page,
        )
    }

    // -------------------------------------------------------------------------
    // Symbol target resolution (`rs:...`, `file:line`, `file::sym`, `Type::method`, bare)
    // -------------------------------------------------------------------------
    pub(crate) async fn resolve_symbol_target(&self, target: &str) -> Option<RustSymbolTarget> {
        if let Some(by_id) = self.try_resolve_by_id(target) {
            return Some(by_id);
        }
        if let Some((file_part, line_num, col_1based)) = parse_line_col(target) {
            if let Some(by_pos) =
                self.try_resolve_symbol_at_line_col(file_part, line_num, col_1based)
            {
                return Some(by_pos);
            }
            if let Some(by_line) = self.resolve_by_file_line(file_part, line_num) {
                return Some(by_line);
            }
        }
        if let Some(by_line) = self.try_resolve_by_line(target) {
            return Some(by_line);
        }
        match self.try_resolve_by_file_symbol(target).await {
            FileSymbolLookup::Found(sym) => return Some(sym),
            FileSymbolLookup::NotDeclaredInFile { .. } => return None,
            FileSymbolLookup::NotFileSymbol => {}
        }
        self.try_resolve_by_search(target).await
    }

    async fn resolve_symbol_target_for_read(
        &self,
        target: &str,
    ) -> Result<(RustSymbolTarget, Option<String>), AgentResult> {
        if let Some(by_id) = self.try_resolve_by_id(target) {
            return Ok((by_id, None));
        }
        if let Some((file_part, line_num, col_1based)) = parse_line_col(target) {
            if let Some(by_pos) =
                self.try_resolve_symbol_at_line_col(file_part, line_num, col_1based)
            {
                return Ok((by_pos, None));
            }
            if let Some(by_line) = self.resolve_by_file_line(file_part, line_num) {
                return Ok((by_line, None));
            }
        }
        if let Some(by_line) = self.try_resolve_by_line(target) {
            return Ok((by_line, None));
        }
        match self.try_resolve_by_file_symbol(target).await {
            FileSymbolLookup::Found(sym) => return Ok((sym, None)),
            FileSymbolLookup::NotDeclaredInFile { req_rel, sym_part } => {
                return self.resolve_file_symbol_miss(&req_rel, &sym_part).await;
            }
            FileSymbolLookup::NotFileSymbol => {}
        }
        if let Some(sym) = self.try_resolve_by_search(target).await {
            return Ok((sym, None));
        }
        Err(
            AgentResult::error(format!("Rust file or symbol not found: '{target}'.")).with_next(
                vec![format!(
                    "search(query=\"{target}\", kind=\"symbol\") to find matching Rust symbols or files"
                )],
            ),
        )
    }

    fn try_resolve_symbol_at_line_col(
        &self,
        file_part: &str,
        line_num: usize,
        col_1based: u32,
    ) -> Option<RustSymbolTarget> {
        let full = resolve_existing_file(&self.inner.workspace_root, file_part)?;
        let content = std::fs::read_to_string(&full).ok()?;
        let line_text = content.lines().nth(line_num.checked_sub(1)?)?;
        let (ident, utf16_col) = identifier_at_1based_col(line_text, col_1based)?;
        let decl = if is_rust_file(&full) {
            let decls = parse_declarations(&content);
            find_at_line(&decls, line_num)
                .filter(|d| d.start_line == line_num && d.name == ident)
                .cloned()
        } else {
            None
        };
        Some(RustSymbolTarget {
            rel_path: self.relative_path(&full),
            full_path: full,
            line: line_num,
            column: utf16_col,
            name: ident.to_string(),
            syntax_decl: decl,
        })
    }

    pub(crate) fn try_resolve_exact_line_col_target(&self, target: &str) -> Option<RustSymbolTarget> {
        let (file_part, line_num, col_1based) = parse_line_col(target)?;
        let full = resolve_existing_file(&self.inner.workspace_root, file_part)?;
        let rel = self.relative_path(&full);
        let name = format!(
            "{}:{}:{}",
            full.file_name().unwrap_or_default().to_string_lossy(),
            line_num,
            col_1based
        );
        Some(RustSymbolTarget {
            full_path: full,
            rel_path: rel,
            line: line_num,
            column: col_1based.saturating_sub(1),
            name,
            syntax_decl: None,
        })
    }

    pub(crate) fn try_resolve_exact_line_target(&self, target: &str) -> Option<RustSymbolTarget> {
        let (file_part, line_num) = parse_single_line(target)?;
        let full = resolve_existing_file(&self.inner.workspace_root, file_part)?;
        let col = first_identifier_column(&full, line_num);
        let rel = self.relative_path(&full);
        let name = format!(
            "{}:{}",
            full.file_name().unwrap_or_default().to_string_lossy(),
            line_num
        );
        Some(RustSymbolTarget {
            full_path: full,
            rel_path: rel,
            line: line_num,
            column: col,
            name,
            syntax_decl: None,
        })
    }

    fn try_resolve_by_id(&self, target: &str) -> Option<RustSymbolTarget> {
        let (rel_path, line, col, name) = parse_symbol_id(target)?;
        let full = resolve_existing_file(&self.inner.workspace_root, rel_path)?;
        let decl = find_syntax_decl_at(&full, line, Some(name));
        let effective_col = decl
            .as_ref()
            .filter(|d| d.start_line == line)
            .map(|d| d.name_column)
            .unwrap_or(col);
        Some(RustSymbolTarget {
            rel_path: self.relative_path(&full),
            full_path: full,
            line,
            column: effective_col,
            name: name.to_string(),
            syntax_decl: decl,
        })
    }

    fn try_resolve_by_line(&self, target: &str) -> Option<RustSymbolTarget> {
        let (file_part, line_num) = parse_single_line(target)?;
        self.resolve_by_file_line(file_part, line_num)
    }

    fn resolve_by_file_line(&self, file_part: &str, line_num: usize) -> Option<RustSymbolTarget> {
        let full = resolve_existing_file(&self.inner.workspace_root, file_part)?;
        let decl = find_syntax_decl_at(&full, line_num, None);
        let col = match &decl {
            Some(d) if d.start_line == line_num => d.name_column,
            _ => first_identifier_column(&full, line_num),
        };
        let eff_line = decl.as_ref().map(|d| d.start_line).unwrap_or(line_num);
        let eff_name = decl.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| {
            format!(
                "{}:{}",
                full.file_name().unwrap_or_default().to_string_lossy(),
                line_num
            )
        });
        Some(RustSymbolTarget {
            rel_path: self.relative_path(&full),
            full_path: full,
            line: eff_line,
            column: col,
            name: eff_name,
            syntax_decl: decl,
        })
    }

    async fn try_resolve_by_file_symbol(&self, target: &str) -> FileSymbolLookup {
        let Some((lhs, rhs)) = target.split_once("::") else {
            return FileSymbolLookup::NotFileSymbol;
        };
        let sym_part = rhs.trim();
        if sym_part.is_empty() {
            return FileSymbolLookup::NotFileSymbol;
        }
        let Some(full) = resolve_existing_file(&self.inner.workspace_root, lhs) else {
            return FileSymbolLookup::NotFileSymbol;
        };
        let req_rel = self.relative_path(&full);
        let Ok(content) = tokio::fs::read_to_string(&full).await else {
            return FileSymbolLookup::NotDeclaredInFile {
                req_rel,
                sym_part: sym_part.to_string(),
            };
        };
        let decls = parse_declarations(&content);
        if let Some(found) = find_by_name(&decls, sym_part).cloned() {
            return FileSymbolLookup::Found(RustSymbolTarget {
                rel_path: req_rel,
                full_path: full,
                line: found.start_line,
                column: found.name_column,
                name: found.name.clone(),
                syntax_decl: Some(found),
            });
        }
        FileSymbolLookup::NotDeclaredInFile {
            req_rel,
            sym_part: sym_part.to_string(),
        }
    }

    async fn resolve_file_symbol_miss(
        &self,
        req_rel: &str,
        sym_part: &str,
    ) -> Result<(RustSymbolTarget, Option<String>), AgentResult> {
        let res = self.search_symbols(sym_part, &json!({}), 0, 20).await;
        let items: Vec<Value> = res
            .data
            .as_ref()
            .and_then(|d| d.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let sym_lower = sym_part.to_ascii_lowercase();
        let exact: Vec<Value> = items
            .iter()
            .filter(|it| {
                let name = it.get("name").and_then(Value::as_str).unwrap_or("");
                let short = it.get("shortName").and_then(Value::as_str).unwrap_or("");
                if sym_part.contains("::") {
                    name.eq_ignore_ascii_case(sym_part)
                        || name
                            .to_ascii_lowercase()
                            .ends_with(&format!("::{sym_lower}"))
                } else {
                    short.eq_ignore_ascii_case(sym_part) || name.eq_ignore_ascii_case(sym_part)
                }
            })
            .cloned()
            .collect();
        let candidates = if !exact.is_empty() { exact } else { items };

        if candidates.is_empty() {
            let sym_only = sym_part.rsplit("::").next().unwrap_or(sym_part);
            return Err(AgentResult::error(format!(
                "{sym_part} is not declared in {req_rel} and was not found in the workspace."
            ))
            .with_next(vec![
                format!("search(query=\"{sym_only}\", kind=\"symbol\")"),
                format!("search(query=\"{sym_only}\", kind=\"text\")"),
            ]));
        }

        if candidates.len() == 1 {
            let hit = &candidates[0];
            let cand_file = hit.get("file").and_then(Value::as_str).unwrap_or("");
            let cand_line = hit.get("line").and_then(Value::as_u64).unwrap_or(1) as usize;
            let resolved = hit
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| self.try_resolve_by_id(id))
                .or_else(|| self.resolve_by_file_line(cand_file, cand_line));
            if let Some(sym) = resolved {
                let note = if cand_file.eq_ignore_ascii_case(req_rel) {
                    None
                } else {
                    Some(format!(
                        "{sym_part} is not declared in {req_rel}; using {cand_file}:{cand_line}"
                    ))
                };
                return Ok((sym, note));
            }
        }

        let top5: Vec<Value> = candidates.iter().take(5).cloned().collect();
        let listed: Vec<String> = top5
            .iter()
            .map(|c| {
                let f = c.get("file").and_then(Value::as_str).unwrap_or("?");
                let l = c.get("line").and_then(Value::as_u64).unwrap_or(0);
                let n = c.get("name").and_then(Value::as_str).unwrap_or(sym_part);
                format!("{f}:{l} ({n})")
            })
            .collect();
        let next: Vec<String> = top5
            .iter()
            .filter_map(|c| {
                let f = c.get("file").and_then(Value::as_str)?;
                let n = c
                    .get("shortName")
                    .or_else(|| c.get("name"))
                    .and_then(Value::as_str)?;
                Some(format!("read(\"{f}::{n}\")"))
            })
            .collect();
        let mut err = AgentResult::error(format!(
            "{sym_part} is not declared in {req_rel}; {} candidate(s) found: {}",
            candidates.len(),
            listed.join(", ")
        ))
        .with_next(next);
        err.data = Some(json!({
            "requestedFile": req_rel,
            "symbol": sym_part,
            "totalCandidates": candidates.len(),
            "candidates": top5,
        }));
        Err(err)
    }

    async fn try_resolve_by_search(&self, target: &str) -> Option<RustSymbolTarget> {
        let res = self.search_symbols(target, &json!({}), 0, 10).await;
        let items = res.data?.get("items")?.as_array()?.clone();
        let hit = items.first()?;
        let hit_id = hit.get("id")?.as_str()?;
        self.try_resolve_by_id(hit_id)
    }

    async fn prepare_call_hierarchy_item(
        &self,
        client: &RustLspClient,
        sym: &RustSymbolTarget,
    ) -> Option<Value> {
        let (uri, _) = client.sync_document(&sym.full_path).await.ok()?;
        let resp = client
            .send_request(
                "textDocument/prepareCallHierarchy",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                })),
            )
            .await
            .ok()?;
        resp.as_array()?.first().cloned()
    }

    async fn try_hover(&self, sym: &RustSymbolTarget) -> Option<String> {
        let client = self.current_lsp_or_respawn()?;
        if !client.is_warm() {
            return None;
        }
        let (uri, _) = client.sync_document(&sym.full_path).await.ok()?;
        let resp = client
            .send_request(
                "textDocument/hover",
                Some(json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": sym.line.saturating_sub(1), "character": sym.column },
                })),
            )
            .await
            .ok()?;
        let contents = resp.get("contents")?;
        let text = if let Some(val) = contents.get("value").and_then(Value::as_str) {
            val.to_string()
        } else if let Some(s) = contents.as_str() {
            s.to_string()
        } else if let Some(arr) = contents.as_array() {
            arr.iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("value").and_then(Value::as_str))
                })
                .collect::<Vec<_>>()
                .join("\n")
        } else {
            return None;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(truncate_snippet(trimmed, 800))
        }
    }

    pub(crate) fn convert_location_list(&self, locations: Option<&Vec<Value>>) -> Vec<Value> {
        let Some(locations) = locations else {
            return Vec::new();
        };
        let mut line_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let mut items = Vec::new();
        for loc in locations {
            let uri = loc
                .get("uri")
                .or_else(|| loc.get("targetUri"))
                .and_then(Value::as_str);
            let Some(uri) = uri else { continue };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let full = normalize_path(&path);
            if !is_inside_workspace(&self.inner.workspace_root, &full) || !full.is_file() {
                continue;
            }
            let start = loc
                .get("range")
                .or_else(|| loc.get("targetSelectionRange"))
                .and_then(|r| r.get("start"));
            let line = start
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;
            let col = start
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;
            items.push(json!({
                "file": self.relative_path(&full),
                "line": line,
                "col": col,
                "snippet": read_snippet(&full, line, &mut line_cache),
            }));
        }
        items
    }

    fn parse_call_hierarchy_results(
        &self,
        calls: Option<&Vec<Value>>,
        node_key: &str,
        ranges_file_override: Option<&Path>,
    ) -> Vec<Value> {
        let Some(calls) = calls else {
            return Vec::new();
        };
        let mut line_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let mut items = Vec::new();

        for entry in calls {
            let Some(node) = entry.get(node_key) else {
                continue;
            };
            let Some(uri) = node.get("uri").and_then(Value::as_str) else {
                continue;
            };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let full = normalize_path(&path);
            if !is_inside_workspace(&self.inner.workspace_root, &full) {
                continue;
            }

            let name = node.get("name").and_then(Value::as_str).unwrap_or("");
            let sel_start = node
                .get("selectionRange")
                .or_else(|| node.get("range"))
                .and_then(|r| r.get("start"));
            let line = sel_start
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;
            let col = sel_start
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let rel = self.relative_path(&full);

            let mut item = json!({
                "id": build_symbol_id(&rel, line, col, name),
                "name": name,
                "file": rel,
                "line": line,
                "snippet": read_snippet(&full, line, &mut line_cache),
            });

            // Extract ALL callSites — NO silent 5-callSite cap!
            let ranges_file = ranges_file_override.unwrap_or(&full);
            if let Some(ranges) = entry.get("fromRanges").and_then(Value::as_array) {
                let mut call_sites = Vec::with_capacity(ranges.len());
                for r in ranges {
                    let call_line = r
                        .get("start")
                        .and_then(|s| s.get("line"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize
                        + 1;
                    let call_col = r
                        .get("start")
                        .and_then(|s| s.get("character"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize
                        + 1;
                    call_sites.push(json!({
                        "line": call_line,
                        "col": call_col,
                        "snippet": read_snippet(ranges_file, call_line, &mut line_cache),
                    }));
                }
                if !call_sites.is_empty() {
                    item["callSiteCount"] = json!(call_sites.len());
                    item["callSites"] = json!(call_sites);
                }
            }
            items.push(item);
        }

        items
    }

    fn collect_impl_locations(
        &self,
        locations: &[Value],
        trait_name: Option<&str>,
        require_impl_header: bool,
        file_cache: &mut HashMap<PathBuf, String>,
        seen: &mut HashSet<(String, usize)>,
        out: &mut Vec<Value>,
    ) {
        for loc in locations {
            let uri = loc
                .get("uri")
                .or_else(|| loc.get("targetUri"))
                .and_then(Value::as_str);
            let Some(uri) = uri else { continue };
            let Some(path) = uri_to_path(uri) else {
                continue;
            };
            let full = normalize_path(&path);
            if !is_inside_workspace(&self.inner.workspace_root, &full) || !full.is_file() {
                continue;
            }
            let start = loc
                .get("range")
                .or_else(|| loc.get("targetSelectionRange"))
                .and_then(|r| r.get("start"));
            let raw_line = start
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;
            let col = start
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize
                + 1;

            let content = file_cache
                .entry(full.clone())
                .or_insert_with(|| std::fs::read_to_string(&full).unwrap_or_default());

            let effective_line = if let Some(tname) = trait_name {
                match find_trait_impl_header_line(content, raw_line, tname) {
                    Some(header_line) => header_line,
                    None if require_impl_header => continue,
                    None => raw_line,
                }
            } else {
                raw_line
            };

            let key = (path_key(&full), effective_line);
            if !seen.insert(key) {
                continue;
            }

            let (_, end_line) = extract_block_range_at_line(content, effective_line);
            let snippet = content
                .lines()
                .nth(effective_line.saturating_sub(1))
                .map(|l| truncate_snippet(l.trim(), 150))
                .unwrap_or_default();

            out.push(json!({
                "file": self.relative_path(&full),
                "line": effective_line,
                "endLine": end_line,
                "col": col,
                "snippet": snippet,
            }));
        }
    }

    fn enrich_graph_page(
        &self,
        page: &mut Value,
        include: ReadIncludeOptions,
        find_enclosing_for_body: bool,
    ) {
        if include.mode == IncludeMode::None {
            return;
        }
        let Some(items) = page.get_mut("items").and_then(Value::as_array_mut) else {
            return;
        };
        let mut file_cache: HashMap<PathBuf, String> = HashMap::new();
        let mut decl_cache: HashMap<PathBuf, Vec<RustDeclaration>> = HashMap::new();
        let mut emitted_enclosing: HashMap<(String, usize), usize> = HashMap::new();
        // Reserve budget for compact per-item headers so rendered output stays safely under 10KB inline.
        let header_reserve = (items.len().saturating_mul(95)).min(include.budget / 2);
        let mut used_chars = header_reserve;
        let mut budget_hit = false;

        for item in items.iter_mut() {
            if budget_hit {
                break;
            }
            let Some(rel) = item.get("file").and_then(Value::as_str).map(ToString::to_string) else {
                continue;
            };
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(0) as usize;
            if line == 0 {
                continue;
            }
            let full = self.inner.workspace_root.join(&rel);
            let content = file_cache
                .entry(full.clone())
                .or_insert_with(|| std::fs::read_to_string(&full).unwrap_or_default());
            if content.is_empty() {
                continue;
            }
            let lines: Vec<&str> = content.lines().collect();

            match include.mode {
                IncludeMode::Body => {
                    let (start, end, enclosing_name) = if find_enclosing_for_body {
                        let decls = decl_cache
                            .entry(full.clone())
                            .or_insert_with(|| parse_declarations(content));
                        if let Some(d) = find_at_line(decls, line) {
                            (d.start_line, d.end_line, Some(d.name.clone()))
                        } else {
                            let (s, e) = extract_block_range_at_line(content, line);
                            (s, e, None)
                        }
                    } else {
                        let (s, e) = extract_block_range_at_line(content, line);
                        (s, e, None)
                    };

                    if let Some(en) = enclosing_name {
                        item["enclosing"] = json!(en);
                    }
                    item["endLine"] = json!(end);

                    // Avoid duplicating identical enclosing method bodies across multiple references in one fn.
                    let dedup_key = (rel.to_ascii_lowercase(), start);
                    if find_enclosing_for_body {
                        if let Some(&first_line) = emitted_enclosing.get(&dedup_key) {
                            item["sameBodyAsLine"] = json!(first_line);
                            continue;
                        }
                        emitted_enclosing.insert(dedup_key, line);
                    }

                    let shown_end = end.min(start.saturating_add(include.max_lines).saturating_sub(1));
                    let mut body = format_numbered_lines(&lines, start, shown_end);
                    if shown_end < end {
                        body.push_str(&format!("// ... (+{} lines)", end - shown_end));
                    }
                    if used_chars > header_reserve && used_chars + body.len() > include.budget {
                        budget_hit = true;
                        break;
                    }
                    used_chars += body.len();
                    item["body"] = json!(body);
                }
                IncludeMode::Context => {
                    let ctx_lines = include.context_lines.max(1);
                    // For callers with callSites, frame the first 2 call sites; otherwise frame `line`.
                    let focus_lines: Vec<usize> = item
                        .get("callSites")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|cs| cs.get("line").and_then(Value::as_u64).map(|n| n as usize))
                                .take(2)
                                .collect()
                        })
                        .filter(|v: &Vec<usize>| !v.is_empty())
                        .unwrap_or_else(|| vec![line]);

                    let mut parts = Vec::new();
                    for fl in focus_lines {
                        let s = fl.saturating_sub(ctx_lines).max(1);
                        let e = (fl + ctx_lines).min(lines.len());
                        parts.push(format_numbered_lines(&lines, s, e));
                    }
                    let ctx = parts.join("---\n");
                    if used_chars > header_reserve && used_chars + ctx.len() > include.budget {
                        budget_hit = true;
                        break;
                    }
                    used_chars += ctx.len();
                    item["context"] = json!(ctx);
                }
                IncludeMode::None => {}
            }
        }

        if budget_hit {
            page["bodyTruncated"] = json!(true);
        }
    }
}

fn format_numbered_lines(lines: &[&str], start_1based: usize, end_1based: usize) -> String {
    let mut out = String::new();
    let s = start_1based.max(1);
    let e = end_1based.min(lines.len());
    for idx in s..=e {
        if let Some(text) = lines.get(idx - 1) {
            out.push_str(&format!("{idx}: {text}\n"));
        }
    }
    out
}

// -----------------------------------------------------------------------------
// Outline & target parsing helpers
// -----------------------------------------------------------------------------

/// Computes 1-based inclusive line ranges of `#[cfg(test)]` (and `#[cfg(all(test, ...))]`) blocks in Rust source.
pub fn rust_cfg_test_ranges(content: &str) -> Vec<(usize, usize)> {
    let lines: Vec<&str> = content.lines().collect();
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        let is_cfg_test = trimmed.starts_with("#[cfg(test)]")
            || trimmed.starts_with("#[cfg(all(test,")
            || trimmed.starts_with("#[cfg(all(test ");
        if !is_cfg_test {
            i += 1;
            continue;
        }
        let start_1 = i + 1;
        let mut depth: i32 = 0;
        let mut saw_brace = false;
        let mut end_idx = i;
        let mut j = i;
        while j < lines.len() {
            let line = lines[j];
            let code_part = strip_rust_line_comment_and_strings(line);
            for ch in code_part.chars() {
                if ch == '{' {
                    depth += 1;
                    saw_brace = true;
                } else if ch == '}' {
                    depth -= 1;
                }
            }
            end_idx = j;
            if saw_brace && depth <= 0 {
                break;
            }
            // Single-statement cfg(test) item like `#[cfg(test)] use foo;` or `#[cfg(test)] mod tests;`
            if !saw_brace && code_part.trim_end().ends_with(';') {
                break;
            }
            j += 1;
        }
        ranges.push((start_1, end_idx + 1));
        i = end_idx + 1;
    }
    ranges
}

/// Counts production lines in a Rust source file (total lines minus lines inside `#[cfg(test)]` blocks).
pub fn count_rust_prod_lines(content: &str) -> usize {
    let total = content.lines().count();
    let test_lines: usize = rust_cfg_test_ranges(content)
        .into_iter()
        .map(|(s, e)| e.saturating_sub(s) + 1)
        .sum();
    total.saturating_sub(test_lines)
}

fn strip_rust_line_comment_and_strings(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_str = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            break;
        }
        if c == '"' {
            in_str = true;
            continue;
        }
        out.push(c);
    }
    out
}

fn build_outline_result(
    rel: &str,
    mode: &str,
    (total_lines, prod_lines): (usize, usize),
    all_decls: Vec<Value>,
    explicit_offset: Option<usize>,
    explicit_limit: Option<usize>,
    degraded: bool,
) -> AgentResult {
    let total = all_decls.len();
    let (decls, truncated, next_offset) = if explicit_offset.is_some() || explicit_limit.is_some() {
        let off = explicit_offset.unwrap_or(0);
        let lim = explicit_limit.unwrap_or(total.max(1)).clamp(1, MAX_LIST_LIMIT);
        let slice: Vec<Value> = all_decls.into_iter().skip(off).take(lim).collect();
        let ret = slice.len();
        let trunc = off + ret < total;
        (slice, trunc, trunc.then_some(off + ret))
    } else {
        (all_decls, false, None)
    };

    let returned = decls.len();
    let mut data = json!({
        "path": rel,
        "mode": mode,
        "totalLines": total_lines,
        "prodLines": prod_lines,
        "total": total,
        "returned": returned,
        "truncated": truncated,
        "declarations": decls,
    });
    if let Some(next_off) = next_offset {
        data["nextOffset"] = json!(next_off);
    }

    AgentResult::ok(
        format!(
            "Outline of '{rel}' ({total_lines} lines, {prod_lines} prod, {total} declaration(s), mode={mode})."
        ),
        data,
    )
    .with_degraded(degraded)
}

fn convert_document_symbols(arr: &[Value], content: &str, rel_path: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for sym in arr {
        collect_doc_symbol(sym, None, content, rel_path, &mut out);
    }
    out
}

fn collect_doc_symbol(
    sym: &Value,
    container: Option<&str>,
    content: &str,
    rel_path: &str,
    out: &mut Vec<Value>,
) {
    let Some(name) = sym.get("name").and_then(Value::as_str) else {
        return;
    };
    let kind_num = sym.get("kind").and_then(Value::as_u64).unwrap_or(0);
    let kind = map_lsp_symbol_kind(kind_num);

    // Support both hierarchical `DocumentSymbol` (`range`/`selectionRange`) and flat `SymbolInformation` (`location`).
    let range = sym
        .get("range")
        .or_else(|| sym.get("location").and_then(|l| l.get("range")));
    let sel_range = sym.get("selectionRange").or(range);

    let start_line = range
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize
        + 1;
    let end_line = range
        .and_then(|r| r.get("end"))
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .unwrap_or(start_line.saturating_sub(1) as u64) as usize
        + 1;
    let sel_line = sel_range
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("line"))
        .and_then(Value::as_u64)
        .unwrap_or(start_line.saturating_sub(1) as u64) as usize
        + 1;
    let sel_col = sel_range
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("character"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;

    let display_name = match container {
        Some(c) if !c.is_empty() => format!("{c}::{name}"),
        _ => name.to_string(),
    };
    let signature = extract_header_at_line(content, start_line)
        .or_else(|| sym.get("detail").and_then(Value::as_str).map(ToString::to_string))
        .unwrap_or_else(|| display_name.clone());

    let mut obj = json!({
        "id": build_symbol_id(rel_path, sel_line, sel_col, name),
        "kind": kind,
        "name": display_name,
        "lines": format!("{start_line}-{end_line}"),
        "signature": signature,
    });

    if let Some(members) = extract_members_in_range(content, kind, start_line, end_line) {
        obj["memberCount"] = json!(members.len());
        obj["members"] = json!(members);
    }

    out.push(obj);

    // Recurse into children ONLY for container symbols (Module=2, Namespace=3, Class=5, Interface/Trait=11, Object/Impl=19).
    // Never recurse into Function/Method bodies or Struct/Enum fields (already summarized cleanly above).
    if let Some(children) = sym.get("children").and_then(Value::as_array) {
        if matches!(kind_num, 2 | 3 | 5 | 11 | 19) {
            let child_container = clean_impl_container_name(name);
            for child in children {
                collect_doc_symbol(child, Some(&child_container), content, rel_path, out);
            }
        }
    }
}

fn clean_impl_container_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("impl ") {
        if let Some((_, rhs)) = rest.split_once(" for ") {
            return rhs
                .split('<')
                .next()
                .unwrap_or(rhs)
                .trim()
                .to_string();
        }
        return rest
            .split('<')
            .next()
            .unwrap_or(rest)
            .trim()
            .to_string();
    }
    trimmed.to_string()
}

pub(crate) fn missing_file_hint_result(hint: MissingFileHint) -> AgentResult {
    let mut detail_parts = Vec::new();
    if let Some(ref m) = hint.mod_file {
        detail_parts.push(format!("mod file: {m}"));
    }
    if !hint.submodules.is_empty() {
        detail_parts.push(format!("submodules: {}", hint.submodules.join(", ")));
    }
    let summary = format!(
        "File '{}' does not exist, but directory '{}/' exists ({}).",
        hint.requested,
        hint.directory,
        detail_parts.join("; ")
    );
    let next: Vec<String> = hint
        .submodules
        .iter()
        .take(10)
        .map(|f| format!("read(target=\"{f}\", view=\"outline\")"))
        .collect();
    AgentResult {
        status: "error".to_string(),
        summary,
        data: Some(json!(hint)),
        version: None,
        artifact: None,
        next: (!next.is_empty()).then_some(next),
        degraded: false,
    }
}

fn looks_like_file_path(target: &str) -> bool {
    let base = target.split("::").next().unwrap_or(target);
    base.ends_with(".rs") || base.contains('/') || base.contains('\\')
}

pub(crate) fn parse_line_range(target: &str) -> Option<(&str, usize, usize)> {
    let trimmed = target.trim();
    let colon = trimmed.rfind(':')?;
    if colon <= 1 {
        return None;
    }
    let (lhs, rhs) = (&trimmed[..colon], &trimmed[colon + 1..]);
    let (s, e) = rhs.split_once('-')?;
    let start: usize = s.parse().ok()?;
    let end: usize = e.parse().ok()?;
    Some((lhs, start.max(1), end.max(start.max(1))))
}

fn parse_bare_line_range(raw: &str) -> Option<(usize, usize)> {
    let (s, e) = raw.trim().split_once('-')?;
    let start: usize = s.parse().ok()?;
    let end: usize = e.parse().ok()?;
    Some((start.max(1), end.max(start.max(1))))
}

pub(crate) fn parse_line_col(target: &str) -> Option<(&str, usize, u32)> {
    let trimmed = target.trim();
    if trimmed.starts_with("rs:") || trimmed.starts_with("ts:") || trimmed.contains("::") {
        return None;
    }
    let col_colon = trimmed.rfind(':')?;
    if col_colon <= 2 {
        return None;
    }
    let col: u32 = trimmed[col_colon + 1..].parse().ok()?;
    let before_col = &trimmed[..col_colon];
    let line_colon = before_col.rfind(':')?;
    if line_colon <= 1 {
        return None;
    }
    let line: usize = before_col[line_colon + 1..].parse().ok()?;
    let file_part = &before_col[..line_colon];
    if file_part.is_empty() {
        return None;
    }
    Some((file_part, line.max(1), col.max(1)))
}

pub(crate) fn parse_single_line(target: &str) -> Option<(&str, usize)> {
    let trimmed = target.trim();
    let colon = trimmed.rfind(':')?;
    if colon <= 1 {
        return None;
    }
    let (lhs, rhs) = (&trimmed[..colon], &trimmed[colon + 1..]);
    if rhs.contains('-') || rhs.is_empty() {
        return None;
    }
    let line: usize = rhs.parse().ok()?;
    Some((lhs, line.max(1)))
}

pub(crate) fn parse_symbol_id(target: &str) -> Option<(&str, usize, u32, &str)> {
    let rest = target.trim().strip_prefix("rs:")?;
    // Format: `rs:<path>:<line>:<col>:<name>`
    let last_colon = rest.rfind(':')?;
    let name = &rest[last_colon + 1..];
    let before_name = &rest[..last_colon];

    let col_colon = before_name.rfind(':')?;
    let col: u32 = before_name[col_colon + 1..].parse().ok()?;
    let before_col = &before_name[..col_colon];

    let line_colon = before_col.rfind(':')?;
    let line: usize = before_col[line_colon + 1..].parse().ok()?;
    let rel_path = &before_col[..line_colon];

    if rel_path.is_empty() || name.is_empty() {
        return None;
    }
    Some((rel_path, line, col, name))
}

fn find_syntax_decl_at(
    full_path: &Path,
    line: usize,
    preferred_name: Option<&str>,
) -> Option<RustDeclaration> {
    if !is_rust_file(full_path) {
        return None;
    }
    let content = std::fs::read_to_string(full_path).ok()?;
    let decls = parse_declarations(&content);
    if let Some(name) = preferred_name {
        if let Some(exact) = decls
            .iter()
            .find(|d| d.start_line == line && d.name == name)
        {
            return Some(exact.clone());
        }
    }
    find_at_line(&decls, line).cloned()
}

fn first_identifier_column(full_path: &Path, line: usize) -> u32 {
    let Ok(content) = std::fs::read_to_string(full_path) else {
        return 0;
    };
    let Some(line_text) = content.lines().nth(line.saturating_sub(1)) else {
        return 0;
    };
    for (byte_idx, ch) in line_text.char_indices() {
        if ch.is_ascii_alphabetic() || ch == '_' {
            return byte_col_to_utf16(line_text, byte_idx);
        }
    }
    0
}

fn read_snippet(
    full_path: &Path,
    line: usize,
    cache: &mut HashMap<PathBuf, Vec<String>>,
) -> String {
    let lines = cache.entry(full_path.to_path_buf()).or_insert_with(|| {
        std::fs::read_to_string(full_path)
            .map(|s| s.lines().map(ToString::to_string).collect())
            .unwrap_or_default()
    });
    if line == 0 || line > lines.len() {
        return String::new();
    }
    truncate_snippet(lines[line - 1].trim(), 150)
}

fn identifier_at_1based_col(line_text: &str, col_1based: u32) -> Option<(&str, u32)> {
    let target_char_idx = col_1based.checked_sub(1)? as usize;
    let (byte_idx, ch) = line_text.char_indices().nth(target_char_idx)?;
    if !(ch.is_ascii_alphanumeric() || ch == '_') {
        return None;
    }
    let bytes = line_text.as_bytes();
    let mut start = byte_idx;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    let mut end = byte_idx + ch.len_utf8();
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    let ident = &line_text[start..end];
    let first = ident.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let is_raw_ident = start >= 2 && bytes[start - 2..start] == *b"r#";
    if !is_raw_ident && is_non_symbol_keyword(ident) {
        return None;
    }
    Some((ident, byte_col_to_utf16(line_text, byte_idx)))
}

fn is_non_symbol_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "pub" | "fn" | "let" | "mut" | "if" | "else" | "for" | "while" | "loop"
            | "match" | "return" | "break" | "continue" | "use" | "mod" | "struct"
            | "enum" | "union" | "trait" | "impl" | "where" | "async" | "await"
            | "unsafe" | "extern" | "in" | "as" | "ref" | "move" | "dyn" | "const"
            | "static" | "type" | "true" | "false"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn resolve_symbol_target_prefers_exact_line_col_and_falls_back_to_enclosing_line() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"lc_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let lib_rs = root.join("src/lib.rs");
        fs::write(
            &lib_rs,
            "pub fn helper(v: i32) -> i32 {\n    v + 1\n}\n\npub fn caller(x: i32) -> i32 {\n    helper(x)\n}\n",
        )
        .unwrap();

        let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

        // Exact line:col on call-site `helper` at line 6, col 5 -> resolves `helper` at exact position!
        let call_site = backend
            .resolve_symbol_target("src/lib.rs:6:5")
            .await
            .expect("call-site line:col should resolve");
        assert_eq!(call_site.name, "helper");
        assert_eq!(call_site.line, 6);
        assert_eq!(call_site.column, 4);
        assert!(call_site.syntax_decl.is_none());

        // Exact line:col on declaration `helper` at line 1, col 8 -> attaches syntax_decl!
        let decl_site = backend
            .resolve_symbol_target("src/lib.rs:1:8")
            .await
            .expect("decl line:col should resolve");
        assert_eq!(decl_site.name, "helper");
        assert_eq!(decl_site.line, 1);
        assert_eq!(decl_site.column, 7);
        assert_eq!(
            decl_site.syntax_decl.as_ref().map(|d| d.name.as_str()),
            Some("helper")
        );

        // Windows/absolute path with line:col works too!
        let abs_target = format!("{}:6:5", lib_rs.to_string_lossy());
        let abs_hit = backend
            .resolve_symbol_target(&abs_target)
            .await
            .expect("abs path line:col should resolve");
        assert_eq!(abs_hit.name, "helper");
        assert_eq!(abs_hit.line, 6);

        // Non-identifier position (leading whitespace at line 6, col 1) falls back to enclosing `caller`!
        let fallback = backend
            .resolve_symbol_target("src/lib.rs:6:1")
            .await
            .expect("whitespace line:col should fall back to enclosing declaration");
        assert_eq!(fallback.name, "caller");
        assert_eq!(fallback.line, 5);
        assert_eq!(
            fallback.syntax_decl.as_ref().map(|d| d.name.as_str()),
            Some("caller")
        );

        // `view="body"` on exact decl line:col returns the function body cleanly!
        let body_res = backend
            .handle_read(&serde_json::json!({
                "target": "src/lib.rs:1:8",
                "view": "body"
            }))
            .await;
        assert_eq!(body_res.status, "ok", "body failed: {}", body_res.summary);
        assert!(body_res.data.unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("v + 1"));
    }

    #[tokio::test]
    async fn file_symbol_miss_resolves_single_or_lists_up_to_five_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"miss_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub mod app;\npub mod blob;\npub mod d1;\npub mod d2;\npub mod d3;\npub mod d4;\npub mod d5;\npub mod d6;\n",
        )
        .unwrap();
        fs::write(root.join("src/app.rs"), "pub fn app_only() -> i32 { 1 }\n").unwrap();
        fs::write(
            root.join("src/blob.rs"),
            "pub fn active_blob_store() -> &'static str {\n    \"BLOB_OK\"\n}\n",
        )
        .unwrap();
        for idx in 1..=6 {
            fs::write(
                root.join(format!("src/d{idx}.rs")),
                format!("pub fn dup_helper() -> usize {{ {idx} }}\n"),
            )
            .unwrap();
        }

        let backend = RustWorkspaceBackend::new(root.join("Cargo.toml"));

        // 1. Single workspace candidate resolves cleanly with explicit note.
        let single = backend
            .handle_read(&serde_json::json!({
                "target": "src/app.rs::active_blob_store"
            }))
            .await;
        assert_eq!(single.status, "ok", "single miss failed: {}", single.summary);
        assert!(
            single
                .summary
                .contains("active_blob_store is not declared in src/app.rs; using src/blob.rs:1"),
            "expected resolution note in summary: {}",
            single.summary
        );
        let sdata = single.data.unwrap();
        assert_eq!(
            sdata["resolvedNote"],
            "active_blob_store is not declared in src/app.rs; using src/blob.rs:1"
        );
        assert!(sdata["content"].as_str().unwrap().contains("BLOB_OK"));

        // 2. Refactor target resolution does NOT cross-file resolve on file::symbol miss.
        assert!(backend
            .resolve_symbol_target("src/app.rs::active_blob_store")
            .await
            .is_none());

        // 3. Multiple candidates error lists at most 5 candidates with path:line.
        let multi = backend
            .handle_read(&serde_json::json!({
                "target": "src/app.rs::dup_helper"
            }))
            .await;
        assert_eq!(multi.status, "error");
        assert!(
            multi.summary.contains("dup_helper is not declared in src/app.rs")
                && multi.summary.contains("src/d1.rs:1"),
            "unexpected multi candidate summary: {}",
            multi.summary
        );
        let mdata = multi.data.unwrap();
        assert_eq!(mdata["totalCandidates"], 6);
        assert_eq!(mdata["candidates"].as_array().unwrap().len(), 5);

        // 4. Zero candidates error suggests bare symbol search (not file::symbol).
        let zero = backend
            .handle_read(&serde_json::json!({
                "target": "src/app.rs::never_exists_xyz"
            }))
            .await;
        assert_eq!(zero.status, "error");
        let next = zero.next.unwrap();
        assert!(
            next.iter().any(|s| s.contains("\"never_exists_xyz\""))
                && !next.iter().any(|s| s.contains("src/app.rs::never_exists_xyz")),
            "next hints must strip file prefix: {next:?}"
        );
    }
}
