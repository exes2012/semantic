//! TypeScript & Angular symbol search (warm LSP workspace/symbol + instant tree-sitter fallback)
//! with `endLine` spans for auto-body enrichment.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use rust_backend::protocol::map_lsp_symbol_kind;
use rust_backend::uri::{enumerate_workspace_files, is_inside_workspace, uri_to_path};
use rust_backend::AgentResult;
use serde_json::{json, Value};

use crate::backend::{build_ts_symbol_id, get_arg_str, get_str, get_usize, TsWorkspaceBackend};
use crate::reads::{rank_ts_symbol, MAX_LIST_LIMIT};
use crate::syntax::{is_tsx_or_jsx_file, parse_ts_declarations, TsDeclaration};

impl TsWorkspaceBackend {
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

                        let (_, decls) = file_cache.entry(full_path.clone()).or_insert_with(|| {
                            let txt = std::fs::read_to_string(&full_path).unwrap_or_default();
                            let ds = parse_ts_declarations(&txt, is_tsx_or_jsx_file(&full_path));
                            (txt, ds)
                        });
                        let matched_decl = decls.iter().find(|d| {
                            d.name == name
                                && (d.start_line.abs_diff(line_1) <= 3
                                    || (line_1 >= d.start_line && line_1 <= d.end_line))
                        });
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
                            item["endLine"] = json!(d.end_line);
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

    pub(crate) fn syntax_symbol_search(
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
                    "endLine": d.end_line,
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
}
