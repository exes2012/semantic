use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::task::JoinSet;

use rust_backend::build_log::inspect_existing_log;

use crate::changed_context::{build_changed_context, parse_changed_context_request};
use crate::fast_search::run_fast_search;
use crate::intent_context::build_intent_context;
use crate::routing::{
    append_line_col_suffix, degrade_target_line_col, looks_like_bare_symbol, looks_like_file_path,
    parse_rust_symbol_handle, parse_target_line_col_spec, parse_ts_symbol_handle,
    prefix_value_ids_in_place, resolve_target_path, route_unit, split_file_symbol,
    split_known_alias, strip_alias_in_params, RouteDecision,
};
use crate::slicer::{has_slice_targets, slice_context};
use crate::types::{
    strip_prefix_ascii_ci, strip_prefix_ci_path, AgentResult, AgentResultExt, WorkspaceUnit,
    WorkspaceUnitKind,
};

use super::{first_batch_target, str_param, symbol_match_rank, WorkspaceContext};

impl WorkspaceContext {
    pub(super) async fn handle_context(&self, ctx_arc: &Arc<WorkspaceContext>, params: Value) -> AgentResult {
        if let Some(base_ref) = parse_changed_context_request(&params) {
            return build_changed_context(ctx_arc, base_ref.as_deref()).await;
        }
        if has_slice_targets(&params) {
            return slice_context(ctx_arc, &params).await;
        }
        build_intent_context(ctx_arc, &params).await
    }

    pub(super) async fn handle_refactor(&self, params: Value) -> AgentResult {
        let op = str_param(&params, "operation")
            .unwrap_or("")
            .to_ascii_lowercase();
        let rename_hint = crate::normalize::detect_manual_rename_hint(&params);
        let target = str_param(&params, "target")
            .or_else(|| first_batch_edit_target(&params))
            .map(ToOwned::to_owned);
        if matches!(
            op.as_str(),
            "rewrite_use_path" | "split_to_dir_mod" | "extract_module" | "move_items" | "delete_file" | "move_file"
        ) && target.is_none()
        {
            let rust_units: Vec<&WorkspaceUnit> =
                self.units.iter().filter(|u| u.kind.is_rust()).collect();
            if rust_units.len() == 1 {
                return self.call_unit(rust_units[0], "refactor", params).await;
            }
        }
        let mut res = self
            .forward_with_bare_symbol_fallback("refactor", params, target.as_deref())
            .await;

        if let Some(hint) = rename_hint {
            if !res.is_error() && !res.status.eq_ignore_ascii_case("unchanged") {
                append_result_hint(&mut res, hint);
            }
        }

        // After applying/committing a rename, run a ~5ms ripgrep residual scan for the old identifier
        // so agents immediately know whether comments/strings/uncompiled files still mention it.
        if matches!(op.as_str(), "rename" | "commit") && !res.is_error() {
            let applied = res.status.eq_ignore_ascii_case("applied")
                || res
                    .data
                    .as_ref()
                    .and_then(|d| d.get("mode"))
                    .and_then(Value::as_str)
                    .is_some_and(|m| m.eq_ignore_ascii_case("applied"));
            let old_name = res
                .data
                .as_ref()
                .and_then(|d| d.get("oldName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            if applied {
                if let Some(old) = old_name {
                    let anchor = self.anchor.root.clone();
                    let units = self.units.clone();
                    let scan_params = json!({
                        "query": old,
                        "kind": "text",
                        "limit": 15,
                        "arguments": { "wholeWord": true, "ignoreCase": false }
                    });
                    if let Ok(scan_res) = tokio::task::spawn_blocking(move || {
                        run_fast_search(&anchor, &units, &scan_params)
                    })
                    .await
                    {
                        if let Some(Value::Object(ref mut data)) = res.data {
                            let total = scan_res
                                .data
                                .as_ref()
                                .and_then(|d| d.get("total"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            if total == 0 {
                                data.insert(
                                    "residualTextMatches".to_string(),
                                    json!({ "oldName": old, "total": 0 }),
                                );
                            } else {
                                let items = scan_res
                                    .data
                                    .as_ref()
                                    .and_then(|d| d.get("items"))
                                    .cloned()
                                    .unwrap_or_else(|| json!([]));
                                data.insert(
                                    "residualTextMatches".to_string(),
                                    json!({ "oldName": old, "total": total, "items": items }),
                                );
                            }
                        }
                    }
                }
            }
        }
        res
    }

    pub(super) async fn handle_cleanup(&self, params: Value) -> AgentResult {
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        self.forward_single_tool("cleanup", params, target.as_deref())
            .await
    }

    pub(super) async fn handle_verify(&self, params: Value) -> AgentResult {
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        let scope = str_param(&params, "scope").map(ToOwned::to_owned);
        let level = str_param(&params, "level").map(str::to_ascii_lowercase);

        if level.as_deref() == Some("cargo") && target.is_none() {
            let rust_units: Vec<&WorkspaceUnit> =
                self.units.iter().filter(|u| u.kind.is_rust()).collect();
            if rust_units.len() == 1 {
                return self.call_unit(rust_units[0], "verify", params).await;
            }
        }
        if matches!(
            level.as_deref(),
            Some("ngc" | "tsc" | "typecheck" | "compiler")
        ) && target.is_none()
        {
            let fe_units: Vec<&WorkspaceUnit> =
                self.units.iter().filter(|u| u.kind.is_frontend()).collect();
            if fe_units.len() == 1 {
                return self.call_unit(fe_units[0], "verify", params).await;
            }
        }

        let batch_first = first_batch_target(&params).map(ToOwned::to_owned);
        let route_hint = target
            .as_deref()
            .or(batch_first.as_deref())
            .or_else(|| {
                scope.as_deref().filter(|s| {
                    !matches!(
                        s.to_ascii_lowercase().as_str(),
                        "file" | "project" | "solution" | "workspace" | "changed" | "files"
                    )
                })
            });

        let semantic_units: Vec<&WorkspaceUnit> = self
            .units
            .iter()
            .filter(|u| u.kind.is_semantic())
            .collect();

        if route_hint.is_none() && self.active_alias().is_none() && semantic_units.len() > 1 {
            let warm_units: Vec<&WorkspaceUnit> = semantic_units
                .iter()
                .copied()
                .filter(|u| self.is_unit_warm_fast(u))
                .collect();
            let targets = if !warm_units.is_empty() {
                warm_units
            } else {
                semantic_units
            };
            let outcomes = self.fanout_units(&targets, "verify", params).await;
            let mut items = Vec::new();
            let mut any_error = false;
            for (alias, res) in outcomes {
                any_error |= res.is_error();
                items.push(json!({
                    "alias": alias,
                    "status": res.status,
                    "summary": res.summary,
                    "result": res.data,
                }));
            }
            let status = if any_error { "error" } else { "ok" };
            return AgentResult {
                status: status.to_string(),
                summary: format!("Verification across {} unit(s).", items.len()),
                data: Some(json!({ "items": items })),
                version: None,
                artifact: None,
                next: None,
                degraded: false,
            };
        }

        self.forward_single_tool("verify", params, route_hint).await
    }

    pub(super) async fn handle_build(&self, mut params: Value) -> AgentResult {
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        let action = str_param(&params, "action").map(str::to_ascii_lowercase);
        let is_changed = target.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("changed"));
        let mut res = if is_changed && self.active_alias().is_none() {
            self.handle_build_changed(params, action.as_deref()).await
        } else if let Some(inferred) =
            self.infer_build_unit(action.as_deref(), target.as_deref(), &params).await
        {
            let unit = inferred.unit;
            // Strip bare unit alias or workspace Cargo.toml target so backends run the full unit.
            if let Some(ref raw_t) = target {
                let is_manifest_root = unit.kind.is_rust()
                    && raw_t.to_ascii_lowercase().ends_with("cargo.toml");
                let is_empty_alias_prefix = split_known_alias(&self.units, raw_t)
                    .is_some_and(|(_, rest)| rest.trim().is_empty());
                if is_manifest_root
                    || is_empty_alias_prefix
                    || (raw_t.eq_ignore_ascii_case(&unit.alias)
                        && !Self::unit_has_named_subtarget(unit, raw_t))
                {
                    if let Value::Object(ref mut map) = params {
                        map.remove("target");
                    }
                }
            }
            let mut r = self.call_unit(unit, "build", params).await;
            if let Some(reason) = inferred.auto_selected_reason {
                r.summary.push_str(&format!(" [{reason}]"));
                if let Some(Value::Object(ref mut map)) = r.data {
                    map.insert("autoSelectedUnit".to_string(), json!(unit.alias));
                }
            }
            r
        } else {
            self.forward_single_tool("build", params, target.as_deref()).await
        };

        // Enrich any persisted artifact (e.g. from C# DotnetRunner) with totalLines + structural TOC.
        if let Some(ref handle) = res.artifact {
            let needs_toc = res
                .data
                .as_ref()
                .map(|d| d.get("logToc").is_none() && d.get("totalLines").is_none())
                .unwrap_or(true);
            if needs_toc {
                if let Some((total_lines, toc)) = inspect_existing_log(handle) {
                    let data = res.data.get_or_insert_with(|| json!({}));
                    if let Value::Object(ref mut map) = data {
                        map.insert("totalLines".to_string(), json!(total_lines));
                        if !toc.is_empty() {
                            map.insert("logToc".to_string(), json!(toc));
                        }
                    }
                }
            }
        }
        res
    }

    // ---------------- Routing & Backend Execution ----------------

    pub(super) async fn forward_with_bare_symbol_fallback(
        &self,
        tool: &str,
        params: Value,
        target: Option<&str>,
    ) -> AgentResult {
        let decision = route_unit(
            &self.units,
            &self.anchor.root,
            target,
            self.active_alias().as_deref(),
        );
        match decision {
            RouteDecision::Unit(unit) => self.call_unit(unit, tool, params).await,
            RouteDecision::OutsideWorkspace(err) => AgentResult::error(err),
            RouteDecision::Ambiguous(err) => {
                if let Some(sym) = target.filter(|t| looks_like_bare_symbol(&self.units, t)) {
                    return self.route_bare_symbol(tool, params, sym).await;
                }
                AgentResult::error(err)
            }
        }
    }

    async fn route_bare_symbol(&self, tool: &str, params: Value, symbol: &str) -> AgentResult {
        let all_semantic: Vec<&WorkspaceUnit> = self
            .units
            .iter()
            .filter(|u| u.kind.is_semantic())
            .collect();
        let has_primary = all_semantic
            .iter()
            .any(|u| matches!(u.kind, WorkspaceUnitKind::Solution | WorkspaceUnitKind::RustWorkspace));
        let semantic_units: Vec<&WorkspaceUnit> = if has_primary {
            all_semantic
                .iter()
                .copied()
                .filter(|u| u.kind != WorkspaceUnitKind::Project)
                .collect()
        } else {
            all_semantic
        };
        if semantic_units.is_empty() {
            return AgentResult::error("No semantic units available.");
        }
        if semantic_units.len() == 1 {
            return self.call_unit(semantic_units[0], tool, params).await;
        }

        let search_params = json!({ "query": symbol, "kind": "symbol", "limit": 20 });
        let outcomes = self
            .fanout_units(&semantic_units, "search", search_params)
            .await;

        let mut matching_units: Vec<(&WorkspaceUnit, Vec<Value>)> = Vec::new();
        let mut near_matches: Vec<(String, Value)> = Vec::new();
        let sym_lower = symbol.to_ascii_lowercase();
        for (alias, res) in outcomes {
            if res.is_error() {
                continue;
            }
            let Some(unit) = semantic_units
                .iter()
                .copied()
                .find(|u| u.alias.eq_ignore_ascii_case(&alias))
            else {
                continue;
            };
            let items_arr = res
                .data
                .as_ref()
                .and_then(|d| d.get("items"))
                .and_then(Value::as_array);
            let mut exact: Vec<Value> = Vec::new();
            if let Some(arr) = items_arr {
                for item in arr {
                    let rank = symbol_match_rank(item, &sym_lower);
                    if rank >= 2 {
                        exact.push(item.clone());
                    } else if near_matches.len() < 8 {
                        near_matches.push((unit.alias.clone(), item.clone()));
                    }
                }
            }
            if !exact.is_empty() {
                matching_units.push((unit, exact));
            }
        }

        if matching_units.len() == 1 {
            return self.call_unit(matching_units[0].0, tool, params).await;
        }
        if matching_units.is_empty() {
            // Dogfooding fix: if exact symbol missed (e.g. `syntax_outline_file` vs `syntax_outline`),
            // try 1 fast prefix/sub-token lookup so the error immediately suggests real candidates!
            if near_matches.is_empty() {
                if let Some(stem) = derive_fuzzy_symbol_stem(symbol) {
                    let stem_outcomes = self
                        .fanout_units(
                            &semantic_units,
                            "search",
                            json!({ "query": stem, "kind": "symbol", "limit": 8 }),
                        )
                        .await;
                    for (alias, res) in stem_outcomes {
                        if res.is_error() {
                            continue;
                        }
                        if let Some(arr) = res
                            .data
                            .as_ref()
                            .and_then(|d| d.get("items"))
                            .and_then(Value::as_array)
                        {
                            for item in arr.iter().take(4) {
                                near_matches.push((alias.clone(), item.clone()));
                                if near_matches.len() >= 6 {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let aliases: Vec<&str> = semantic_units.iter().map(|u| u.alias.as_str()).collect();
            if !near_matches.is_empty() {
                let suggestions: Vec<String> = near_matches
                    .iter()
                    .take(5)
                    .map(|(u, it)| {
                        let n = it.get("name").and_then(Value::as_str).unwrap_or("?");
                        let f = it.get("file").and_then(Value::as_str).unwrap_or("");
                        let l = it.get("line").and_then(Value::as_u64).unwrap_or(0);
                        if f.is_empty() {
                            format!("{u}::{n}")
                        } else {
                            format!("{n} ({f}:{l})")
                        }
                    })
                    .collect();
                return AgentResult::error_with_next(
                    format!(
                        "Symbol '{symbol}' was not found across ({}). Did you mean: {}?",
                        aliases.join(", "),
                        suggestions.join(", ")
                    ),
                    vec![format!("search(\"{symbol}\", kind=\"symbol\")")],
                );
            }
            return AgentResult::error_with_next(
                format!(
                    "Symbol '{symbol}' was not found in any semantic unit ({}).",
                    aliases.join(", ")
                ),
                vec![format!("search(\"{symbol}\", kind=\"symbol\")")],
            );
        }

        let candidates: Vec<Value> = matching_units
            .iter()
            .flat_map(|(u, items)| {
                items.iter().take(5).map(|item| {
                    json!({
                        "unit": u.alias,
                        "name": item.get("name"),
                        "id": item.get("id").or_else(|| item.get("handle")),
                        "file": item.get("file"),
                        "line": item.get("line"),
                    })
                })
            })
            .collect();
        AgentResult::error_with_data(
            format!("Symbol '{symbol}' is defined in multiple units; prefix with '<alias>::'."),
            json!({ "candidates": candidates }),
            vec![format!(
                "Pass '<alias>::{symbol}' or a specific symbol handle."
            )],
        )
    }

    pub(super) async fn forward_single_tool(
        &self,
        tool: &str,
        params: Value,
        route_hint: Option<&str>,
    ) -> AgentResult {
        match route_unit(
            &self.units,
            &self.anchor.root,
            route_hint,
            self.active_alias().as_deref(),
        ) {
            RouteDecision::Unit(unit) => self.call_unit(unit, tool, params).await,
            RouteDecision::OutsideWorkspace(err) | RouteDecision::Ambiguous(err) => {
                AgentResult::error(err)
            }
        }
    }

    pub(super) async fn call_unit(&self, unit: &WorkspaceUnit, tool: &str, mut params: Value) -> AgentResult {
        strip_alias_in_params(&mut params, &unit.alias);
        self.rebase_target_for_unit(unit, &mut params);
        if tool == "read" && !unit.kind.is_rust() {
            degrade_read_line_col_params(&self.units, &mut params);
        }
        let mut ignored_args_hint: Option<String> = None;
        if tool == "refactor" && crate::normalize::is_refactor_edit_params(&params) {
            let backend_name = if unit.kind.is_rust() {
                Some("rust")
            } else if unit.kind.is_frontend() {
                Some("typescript")
            } else if unit.kind.is_dotnet() {
                Some("csharp")
            } else {
                None
            };
            if let Some(backend) = backend_name {
                match crate::normalize::validate_edit_args_for_backend(backend, &params) {
                    Ok(hint) => ignored_args_hint = hint,
                    Err(msg) => return AgentResult::error(msg),
                }
            }
        }

        let key = unit.alias.to_ascii_lowercase();
        let mut res = if let Some(rust_backend) = self.rust_backends.get(&key) {
            rust_backend.handle_tool(tool, params).await
        } else if let Some(dotnet_client) = self.dotnet_clients.get(&key) {
            dotnet_client.call_tool(tool, params).await
        } else if let Some(ts_backend) = self.ts_backends.get(&key) {
            ts_backend.handle_tool(tool, params).await
        } else {
            AgentResult::error(format!(
                "Unit '{}' ({}) has no semantic backend; use fast text/file search or direct file read.",
                unit.alias,
                unit.kind.as_str()
            ))
        };

        if let Some(hint) = ignored_args_hint {
            if !res.is_error() {
                append_result_hint(&mut res, hint);
            }
        }

        if self.semantic_unit_count() > 1 && !res.is_error() {
            if let Some(ref mut data) = res.data {
                prefix_value_ids_in_place(data, &unit.alias);
            }
        }
        res
    }

    pub(super) async fn fanout_units(
        &self,
        targets: &[&WorkspaceUnit],
        tool: &str,
        params: Value,
    ) -> Vec<(String, AgentResult)> {
        let mut set = JoinSet::new();
        let multi = self.semantic_unit_count() > 1;

        for &unit in targets {
            let alias = unit.alias.clone();
            let key = alias.to_ascii_lowercase();
            let tool_name = tool.to_string();
            let mut unit_params = params.clone();
            strip_alias_in_params(&mut unit_params, &alias);
            self.rebase_target_for_unit(unit, &mut unit_params);
            if tool == "read" && !unit.kind.is_rust() {
                degrade_read_line_col_params(&self.units, &mut unit_params);
            }

            if let Some(rb) = self.rust_backends.get(&key).cloned() {
                set.spawn(async move {
                    let mut res = rb.handle_tool(&tool_name, unit_params).await;
                    if multi && !res.is_error() {
                        if let Some(ref mut data) = res.data {
                            prefix_value_ids_in_place(data, &alias);
                        }
                    }
                    (alias, res)
                });
            } else if let Some(dc) = self.dotnet_clients.get(&key).cloned() {
                set.spawn(async move {
                    let mut res = dc.call_tool(&tool_name, unit_params).await;
                    if multi && !res.is_error() {
                        if let Some(ref mut data) = res.data {
                            prefix_value_ids_in_place(data, &alias);
                        }
                    }
                    (alias, res)
                });
            } else if let Some(ts) = self.ts_backends.get(&key).cloned() {
                set.spawn(async move {
                    let mut res = ts.handle_tool(&tool_name, unit_params).await;
                    if multi && !res.is_error() {
                        if let Some(ref mut data) = res.data {
                            prefix_value_ids_in_place(data, &alias);
                        }
                    }
                    (alias, res)
                });
            }
        }

        let mut results = Vec::with_capacity(targets.len());
        while let Some(joined) = set.join_next().await {
            if let Ok(pair) = joined {
                results.push(pair);
            }
        }
        let order: HashMap<String, usize> = targets
            .iter()
            .enumerate()
            .map(|(i, u)| (u.alias.to_ascii_lowercase(), i))
            .collect();
        results.sort_by_key(|(alias, _)| {
            order
                .get(&alias.to_ascii_lowercase())
                .copied()
                .unwrap_or(usize::MAX)
        });
        results
    }

    /// Windows case-insensitive rebasing of container-relative targets (`rust/src/main.rs:42`,
    /// `rust/src/main.rs::Foo`, `rs:rust/src/main.rs:42:7:Foo`) to unit-relative paths.
    fn rebase_single_target_str(&self, unit: &WorkspaceUnit, raw: &str) -> Option<String> {
        let alias_prefix = format!("{}::", unit.alias);
        let unaliased = strip_prefix_ascii_ci(raw, &alias_prefix)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw);

        if let Some((rel_path, tail)) = parse_rust_symbol_handle(unaliased) {
            let resolved = resolve_target_path(&self.units, &self.anchor.root, rel_path)?;
            let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
            return Some(format!(
                "rs:{}{tail}",
                rel_to_unit.to_string_lossy().replace('\\', "/")
            ));
        }

        if let Some((rel_path, tail)) = parse_ts_symbol_handle(unaliased) {
            let resolved = resolve_target_path(&self.units, &self.anchor.root, rel_path)?;
            let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
            return Some(format!(
                "ts:{}{tail}",
                rel_to_unit.to_string_lossy().replace('\\', "/")
            ));
        }

        if let Some((file_part, sym_part)) = split_file_symbol(unaliased) {
            let resolved = resolve_target_path(&self.units, &self.anchor.root, file_part)?;
            let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
            return Some(format!(
                "{}::{sym_part}",
                rel_to_unit.to_string_lossy().replace('\\', "/")
            ));
        }

        let parsed = parse_target_line_col_spec(unaliased);
        if !looks_like_file_path(parsed.path) {
            return (unaliased != raw).then(|| unaliased.to_string());
        }
        let resolved = resolve_target_path(&self.units, &self.anchor.root, parsed.path)?;
        let rel_to_unit = strip_prefix_ci_path(&unit.root_dir, &resolved)?;
        let mut rebased = rel_to_unit.to_string_lossy().replace('\\', "/");
        append_line_col_suffix(&mut rebased, &parsed.line_spec, parsed.column);
        Some(rebased)
    }

    fn rebase_edits_array(&self, unit: &WorkspaceUnit, arr: &mut [Value]) {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                if let Some(raw) = obj.get("target").and_then(Value::as_str).map(ToOwned::to_owned) {
                    if let Some(rebased) = self.rebase_single_target_str(unit, &raw) {
                        obj.insert("target".to_string(), Value::String(rebased));
                    }
                }
            }
        }
    }

    fn rebase_target_for_unit(&self, unit: &WorkspaceUnit, params: &mut Value) {
        let Some(map) = params.as_object_mut() else {
            return;
        };
        if let Some(Value::Array(ref mut arr)) = map.get_mut("targets") {
            for item in arr.iter_mut() {
                if let Value::String(s) = item {
                    if let Some(rebased) = self.rebase_single_target_str(unit, s) {
                        *s = rebased;
                    }
                }
            }
        }
        if let Some(Value::Array(ref mut arr)) = map.get_mut("edits") {
            self.rebase_edits_array(unit, arr);
        }
        if let Some(Value::Object(ref mut args_map)) = map.get_mut("arguments") {
            if let Some(Value::Array(ref mut arr)) = args_map.get_mut("edits") {
                self.rebase_edits_array(unit, arr);
            }
            for path_key_name in ["to", "destination", "newPath"] {
                if let Some(raw_to) = args_map
                    .get(path_key_name)
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                {
                    if let Some(rebased) = self.rebase_single_target_str(unit, &raw_to) {
                        args_map.insert(path_key_name.to_string(), Value::String(rebased));
                    }
                }
            }
        }
        let Some(raw) = map.get("target").and_then(Value::as_str).map(ToOwned::to_owned) else {
            return;
        };
        if let Some(rebased) = self.rebase_single_target_str(unit, &raw) {
            map.insert("target".to_string(), Value::String(rebased));
        }
    }
}


fn append_result_hint(res: &mut AgentResult, hint: String) {
    let data = res.data.get_or_insert_with(|| json!({}));
    if let Value::Object(ref mut map) = data {
        let entry = map
            .entry("hints".to_string())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(ref mut arr) = entry {
            if !arr.iter().any(|v| v.as_str() == Some(hint.as_str())) {
                arr.push(Value::String(hint));
            }
        }
    }
}

fn degrade_read_line_col_params(units: &[WorkspaceUnit], params: &mut Value) {
    if let Some(map) = params.as_object_mut() {
        if let Some(raw) = map.get("target").and_then(Value::as_str).map(ToOwned::to_owned) {
            if let Some(degraded) = degrade_target_line_col(units, &raw) {
                map.insert("target".to_string(), Value::String(degraded));
            }
        }
    }
}

pub(super) fn first_batch_edit_target(params: &Value) -> Option<&str> {
    params
        .get("edits")
        .or_else(|| params.get("arguments").and_then(|a| a.get("edits")))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| item.get("target").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}


pub(super) fn derive_fuzzy_symbol_stem(symbol: &str) -> Option<String> {
    let clean = symbol.trim();
    if let Some((prefix, _)) = clean.rsplit_once('_') {
        if prefix.len() >= 4 {
            return Some(prefix.to_string());
        }
    }
    if let Some((prefix, _)) = clean.rsplit_once('.') {
        if prefix.len() >= 4 {
            return Some(prefix.to_string());
        }
    }
    // CamelCase drop last word (e.g. `OrderCardServiceImpl` -> `OrderCardService`)
    let mut last_upper: Option<usize> = None;
    for (idx, ch) in clean.char_indices().skip(1) {
        if ch.is_uppercase() {
            last_upper = Some(idx);
        }
    }
    if let Some(pos) = last_upper {
        if pos >= 4 {
            return Some(clean[..pos].to_string());
        }
    }
    None
}
