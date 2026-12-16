use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::discovery::{
    detect_anchor, discover_from_anchor, discover_workspace, list_git_worktrees,
};
use crate::telemetry::{handle_telemetry_report, record_agent_feedback};
use crate::tree::render_tree;
use crate::types::{
    canonical_windows_key, is_path_within, lexical_normalize, relative_forward, AgentResult,
    AgentResultExt,
};

use super::{str_param, Hub, WorkspaceContext};

impl Hub {
    // ---------------- Hub-Level Workspace Tool ----------------

    pub(super) async fn handle_workspace(&self, mut params: Value) -> AgentResult {
        let has_feedback_payload = params
            .get("arguments")
            .and_then(|a| a.get("message"))
            .or_else(|| params.get("message"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let action = match str_param(&params, "action") {
            Some(a) => a.to_ascii_lowercase(),
            None if has_feedback_payload => "feedback".to_string(),
            None => "status".to_string(),
        };
        let target = str_param(&params, "target").map(ToOwned::to_owned);
        let primary = self.primary_context();

        // Stateless per-call `workspace` parameter binds the inspected context without touching `primary`.
        let ctx = if !matches!(action.as_str(), "open" | "switch" | "close") {
            match self.resolve_explicit_workspace_param(&primary, &mut params) {
                Ok(Some((bound, evicted))) => {
                    for old in evicted {
                        tokio::spawn(async move {
                            old.shutdown().await;
                        });
                    }
                    bound
                }
                Ok(None) => self.touch_context_guarded(&primary),
                Err(msg) => return AgentResult::error(msg),
            }
        } else {
            self.touch_context_guarded(&primary)
        };

        let explicit_ws_requested =
            str_param(&params, "workspace").is_some() || str_param(&params, "root").is_some();

        let mut res = match action.as_str() {
            "status" => {
                // Probe warm C# daemons asynchronously so `degraded: true` is accurately surfaced!
                let mut any_degraded = false;
                for unit in &ctx.units {
                    if unit.kind.is_dotnet() && ctx.is_unit_warm_fast(unit) {
                        let _ = ctx.is_unit_warm(unit).await;
                        any_degraded |= ctx.is_unit_degraded_fast(unit);
                    }
                }
                self.build_status_result(&ctx, any_degraded)
            }
            "solutions" | "units" => self.build_solutions_result(&ctx),
            "worktrees" => self.build_worktrees_result(&ctx),
            "open" | "switch" => {
                let (mut res, evicted) = self.handle_workspace_open_sync(target.as_deref());
                for old in evicted {
                    old.shutdown().await;
                }
                if !res.is_error() {
                    let opened = self.primary_context();
                    let mut probed_any = false;
                    for unit in &opened.units {
                        if unit.kind.is_dotnet() && opened.is_unit_warm_fast(unit) {
                            let _ = opened.is_unit_warm(unit).await;
                            probed_any = true;
                        }
                    }
                    if probed_any {
                        let refreshed = self.build_solutions_result(&opened);
                        res.data = refreshed.data;
                        res.degraded = refreshed.degraded;
                    }
                }
                res
            }
            "close" => self.handle_workspace_close(target.as_deref()).await,
            "select" => ctx.handle_workspace_select(target.as_deref()),
            "tree" => {
                let depth = params
                    .get("depth")
                    .and_then(Value::as_u64)
                    .map(|d| (d as usize).clamp(1, 8))
                    .unwrap_or(2);
                ctx.handle_workspace_tree(target.as_deref(), depth)
            }
            "capabilities" => WorkspaceContext::handle_workspace_capabilities(),
            "reload" => {
                let (reloaded, evicted, rediscovered) = self.reload_context_for_root(&ctx.anchor.root);
                for old in evicted {
                    tokio::spawn(async move {
                        old.shutdown().await;
                    });
                }
                if reloaded.units.is_empty() {
                    return AgentResult::error(
                        "No workspace units discovered after reload. Pass --dir or --sln pointing to a Cargo.toml or .sln.",
                    );
                }
                if rediscovered {
                    let res = self.build_solutions_result(&reloaded);
                    return AgentResult::ok(
                        format!(
                            "Reloaded workspace '{}' ({} unit(s) discovered).",
                            reloaded.anchor.root.display(),
                            reloaded.units.len()
                        ),
                        res.data.unwrap_or_else(|| json!({})),
                    );
                }
                reloaded
                    .forward_single_tool("workspace", params, target.as_deref())
                    .await
            }
            "crates" => ctx.handle_workspace_crates(params, target.as_deref()).await,
            "projects" => ctx.handle_workspace_projects(params, target.as_deref()).await,
            "feedback" | "report_friction" => record_agent_feedback(&params, &ctx.anchor.root),
            "telemetry" | "friction" => handle_telemetry_report(&params),
            "shutdown" => self.handle_workspace_shutdown(target.as_deref()).await,
            _ => {
                ctx.forward_single_tool("workspace", params, target.as_deref())
                    .await
            }
        };

        if !matches!(action.as_str(), "shutdown" | "close") {
            let mut report = ctx.bg_verify.take_completed();
            if report.is_none() && action == "status" && !explicit_ws_requested {
                let contexts: Vec<Arc<WorkspaceContext>> = {
                    let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
                    guard.values().map(|e| Arc::clone(&e.ctx)).collect()
                };
                for other in contexts {
                    if let Some(found) = other.bg_verify.take_completed() {
                        report = Some(found);
                        break;
                    }
                }
            }
            if let Some(found) = report {
                crate::bg_verify_hook::attach_report(&mut res, found);
            }
            let mut bg_builds = ctx.drain_completed_bg_builds();
            if bg_builds.is_empty() && action == "status" && !explicit_ws_requested {
                bg_builds = rust_backend::bg_build::take_any_completed_bg_builds();
            }
            crate::bg_verify_hook::attach_bg_builds(&mut res, bg_builds);
            let mut remote_bg = ctx.drain_remote_bg_builds().await;
            if remote_bg.is_empty() && action == "status" && !explicit_ws_requested {
                let contexts: Vec<Arc<WorkspaceContext>> = {
                    let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
                    guard.values().map(|e| Arc::clone(&e.ctx)).collect()
                };
                for other in contexts {
                    remote_bg.extend(other.drain_remote_bg_builds().await);
                }
            }
            crate::bg_verify_hook::attach_bg_build_values(&mut res, remote_bg);
        }
        res
    }

    async fn handle_workspace_close(&self, target: Option<&str>) -> AgentResult {
        let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            return AgentResult::error(
                "workspace(action=\"close\") requires a workspace path or unit alias in 'target'.",
            );
        };
        let primary = self.primary_context();
        let primary_key = canonical_windows_key(&primary.anchor.root);
        let resolved_path = self.resolve_workspace_target_path(&primary, raw);
        let path_key = canonical_windows_key(&resolved_path);

        let removed_ctx = {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            let matched_key = if guard.contains_key(&path_key) {
                Some(path_key)
            } else {
                guard
                    .iter()
                    .find(|(_, e)| {
                        e.ctx
                            .units
                            .iter()
                            .any(|u| u.alias.eq_ignore_ascii_case(raw))
                    })
                    .map(|(k, _)| k.clone())
            };
            let Some(key) = matched_key else {
                return AgentResult::error(format!("No loaded workspace context matches '{raw}'."));
            };
            if key == primary_key {
                // Keep primary entry in map, just shut down its semantic backends.
                guard.get(&key).map(|e| (Arc::clone(&e.ctx), false))
            } else {
                guard.remove(&key).map(|e| (e.ctx, true))
            }
        };

        let Some((ctx, evicted)) = removed_ctx else {
            return AgentResult::error(format!("No loaded workspace context matches '{raw}'."));
        };
        ctx.shutdown_explicit().await;
        for unit in &ctx.units {
            let key = unit.alias.to_ascii_lowercase();
            if let Some(dc) = ctx.dotnet_clients.get(&key) {
                if dc.is_warm_fast() {
                    let _ = dc.call_tool("shutdown", json!({})).await;
                }
            } else if let Some(ts) = ctx.ts_backends.get(&key) {
                ts.shutdown().await;
            }
        }
        AgentResult::ok(
            format!(
                "Closed workspace '{}' (evicted={evicted}).",
                ctx.anchor.root.display()
            ),
            json!({
                "root": ctx.anchor.root.to_string_lossy(),
                "evicted": evicted
            }),
        )
    }

    pub(super) fn build_status_result(&self, primary: &WorkspaceContext, probed_degraded: bool) -> AgentResult {
        let active = primary.active_alias();
        let warm = primary.warm_aliases_fast();
        let worktrees = list_git_worktrees(&primary.anchor);
        let loaded_contexts = self
            .contexts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();

        let mut any_degraded = probed_degraded;
        let unit_summaries: Vec<Value> = primary
            .units
            .iter()
            .map(|u| {
                let deg = primary.is_unit_degraded_fast(u);
                any_degraded |= deg;
                let mut obj = json!({
                    "alias": u.alias,
                    "kind": u.kind.as_str(),
                    "entryPoint": relative_forward(&primary.anchor.root, &u.entry_point),
                    "warm": primary.is_unit_warm_fast(u),
                });
                if let Some(ref cfg) = u.configuration {
                    obj["configuration"] = json!(cfg);
                }
                if deg {
                    obj["degraded"] = json!(true);
                }
                if let Some(ar) = primary.unit_auto_restore_fast(u) {
                    obj["autoRestore"] = ar;
                }
                obj
            })
            .collect();

        let mut anchor_obj = json!({
            "source": primary.anchor.source,
            "root": primary.anchor.root.to_string_lossy(),
            "isWorktree": primary.anchor.is_worktree,
        });
        if let Some(ref common) = primary.anchor.git_common_root {
            anchor_obj["gitCommonRoot"] = json!(common.to_string_lossy());
        }

        let budget = crate::client_budget::current_budget();
        let mut res = AgentResult::ok(
            format!(
                "Hub workspace at {}:{} with {} unit(s).",
                primary.anchor.source,
                primary.anchor.root.display(),
                primary.units.len()
            ),
            json!({
                "status": "hub",
                "anchor": anchor_obj,
                "active": active,
                "warm": warm,
                "units": unit_summaries,
                "worktreesCount": worktrees.len(),
                "loadedContexts": loaded_contexts,
                "clientBudget": {
                    "profile": budget.profile,
                    "client": budget.client_name,
                    "inlineRead": budget.inline_read,
                    "batchRead": budget.batch_read
                },
                "warnings": primary.warnings,
                "degraded": any_degraded
            }),
        );
        res.degraded = any_degraded;
        res
    }

    pub(super) fn build_solutions_result(&self, primary: &WorkspaceContext) -> AgentResult {
        let active = primary.active_alias();
        let warm = primary.warm_aliases_fast();
        let worktrees = list_git_worktrees(&primary.anchor);
        let mut any_degraded = false;
        let units: Vec<Value> = primary
            .units
            .iter()
            .map(|u| {
                let deg = primary.is_unit_degraded_fast(u);
                any_degraded |= deg;
                let mut obj = json!({
                    "alias": u.alias,
                    "kind": u.kind.as_str(),
                    "entryPoint": relative_forward(&primary.anchor.root, &u.entry_point),
                    "rootDir": relative_forward(&primary.anchor.root, &u.root_dir),
                    "warm": primary.is_unit_warm_fast(u),
                });
                if let Some(ref cfg) = u.configuration {
                    obj["configuration"] = json!(cfg);
                }
                if deg {
                    obj["degraded"] = json!(true);
                }
                if let Some(ar) = primary.unit_auto_restore_fast(u) {
                    obj["autoRestore"] = ar;
                }
                obj
            })
            .collect();

        let mut anchor_obj = json!({
            "source": primary.anchor.source,
            "root": primary.anchor.root.to_string_lossy(),
            "isWorktree": primary.anchor.is_worktree,
        });
        if let Some(ref common) = primary.anchor.git_common_root {
            anchor_obj["gitCommonRoot"] = json!(common.to_string_lossy());
        }

        let mut res = AgentResult::ok(
            format!("Discovered {} workspace unit(s).", primary.units.len()),
            json!({
                "anchor": anchor_obj,
                "active": active,
                "warm": warm,
                "units": units,
                "worktrees": worktrees,
                "warnings": primary.warnings,
                "degraded": any_degraded,
            }),
        );
        res.degraded = any_degraded;
        res
    }

    pub(super) fn build_worktrees_result(&self, primary: &WorkspaceContext) -> AgentResult {
        let worktrees = list_git_worktrees(&primary.anchor);
        let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
        let items: Vec<Value> = worktrees
            .iter()
            .map(|wt| {
                let key = canonical_windows_key(Path::new(&wt.root));
                let entry = guard.get(&key);
                let loaded = entry.is_some();
                let warm = entry.is_some_and(|e| e.ctx.is_any_unit_warm_fast());
                json!({
                    "name": wt.name,
                    "root": wt.root,
                    "isMain": wt.is_main,
                    "isCurrent": wt.is_current,
                    "loaded": loaded,
                    "warm": warm,
                })
            })
            .collect();
        AgentResult::ok(
            format!("Discovered {} git worktree(s).", items.len()),
            json!({
                "anchorRoot": primary.anchor.root.to_string_lossy(),
                "isWorktree": primary.anchor.is_worktree,
                "worktrees": items,
            }),
        )
    }

    pub(super) fn handle_workspace_open_sync(
        &self,
        target: Option<&str>,
    ) -> (AgentResult, Vec<Arc<WorkspaceContext>>) {
        let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            return (
                AgentResult::error("workspace(action=\"open\") requires a worktree name or path in 'target'."),
                Vec::new(),
            );
        };
        let primary = self.primary_context();

        // 1. Match a known git worktree by name (e.g. "fix-1" or "main").
        let worktrees = list_git_worktrees(&primary.anchor);
        let matched_wt = worktrees.iter().find(|wt| {
            wt.name.eq_ignore_ascii_case(raw)
                || (raw.eq_ignore_ascii_case("main") && wt.is_main)
        });

        let resolved_target: PathBuf = if let Some(wt) = matched_wt {
            PathBuf::from(&wt.root)
        } else {
            let raw_slash = raw.replace('\\', "/");
            let p = Path::new(&raw_slash);
            if p.is_absolute() {
                lexical_normalize(p)
            } else {
                let under_primary = lexical_normalize(&primary.anchor.root.join(p));
                if under_primary.exists() {
                    under_primary
                } else {
                    let wt_candidate = primary.anchor.root.join(".worktrees").join(raw);
                    if wt_candidate.is_dir() {
                        lexical_normalize(&wt_candidate)
                    } else {
                        under_primary
                    }
                }
            }
        };

        if !resolved_target.exists() {
            return (
                AgentResult::error(format!(
                    "Workspace target does not exist: '{raw}' (resolved '{}').",
                    resolved_target.display()
                )),
                Vec::new(),
            );
        }

        let discovery = if resolved_target.is_file() {
            match discover_workspace(None, Some(&resolved_target)) {
                Ok(d) => d,
                Err(e) => return (AgentResult::error(e), Vec::new()),
            }
        } else {
            let anchor = detect_anchor(&resolved_target);
            discover_from_anchor(anchor)
        };

        let (new_ctx, evicted) = self.get_or_load_context(discovery.anchor);
        *self.primary.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(new_ctx.arc());

        let res = self.build_solutions_result(&new_ctx);
        (
            AgentResult::ok(
                format!(
                    "Switched active workspace to '{}' ({} unit(s)).",
                    new_ctx.anchor.root.display(),
                    new_ctx.units.len()
                ),
                res.data.unwrap_or_else(|| json!({})),
            ),
            evicted,
        )
    }

    async fn handle_workspace_shutdown(&self, target: Option<&str>) -> AgentResult {
        let all: Vec<Arc<WorkspaceContext>> = {
            let guard = self.contexts.read().unwrap_or_else(|e| e.into_inner());
            guard.values().map(|e| Arc::clone(&e.ctx)).collect()
        };
        let mut stopped = Vec::new();
        for ctx in all {
            for unit in &ctx.units {
                if let Some(t) = target {
                    if !unit.alias.eq_ignore_ascii_case(t.trim()) {
                        continue;
                    }
                }
                let key = unit.alias.to_ascii_lowercase();
                if let Some(rb) = ctx.rust_backends.get(&key) {
                    rb.shutdown_explicit().await;
                    stopped.push(unit.alias.clone());
                } else if let Some(dc) = ctx.dotnet_clients.get(&key) {
                    if dc.is_warm_fast() {
                        let _ = dc.call_tool("shutdown", json!({})).await;
                        stopped.push(unit.alias.clone());
                    }
                } else if let Some(ts) = ctx.ts_backends.get(&key) {
                    ts.shutdown().await;
                    stopped.push(unit.alias.clone());
                }
            }
        }
        AgentResult::ok(
            format!("Shutdown sent to {} unit(s).", stopped.len()),
            json!({ "stopped": stopped }),
        )
    }
}

impl WorkspaceContext {
    pub(super) async fn handle_workspace_crates(
        &self,
        params: Value,
        target: Option<&str>,
    ) -> AgentResult {
        let rust_units: Vec<&crate::types::WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_rust()).collect();
        if rust_units.is_empty() {
            return AgentResult::error("No Rust Cargo workspaces discovered in this workspace.");
        }
        if let Some(t) = target {
            if let Some(&u) = rust_units.iter().find(|u| u.alias.eq_ignore_ascii_case(t)) {
                return self.call_unit(u, "workspace", params).await;
            }
        }
        if rust_units.len() == 1 {
            return self.call_unit(rust_units[0], "workspace", params).await;
        }
        let outcomes = self.fanout_units(&rust_units, "workspace", params).await;
        let items: Vec<Value> = outcomes
            .into_iter()
            .map(|(alias, res)| {
                json!({
                    "alias": alias,
                    "status": res.status,
                    "summary": res.summary,
                    "data": res.data,
                })
            })
            .collect();
        AgentResult::ok(
            format!("Discovered Rust crates across {} unit(s).", items.len()),
            json!({ "items": items }),
        )
    }

    pub(super) async fn handle_workspace_projects(
        &self,
        params: Value,
        target: Option<&str>,
    ) -> AgentResult {
        let all_dotnet: Vec<&crate::types::WorkspaceUnit> =
            self.units.iter().filter(|u| u.kind.is_dotnet()).collect();
        if all_dotnet.is_empty() {
            return AgentResult::error("No C#/.NET solutions or projects discovered in this workspace.");
        }
        if let Some(t) = target {
            if let Some(&u) = all_dotnet.iter().find(|u| u.alias.eq_ignore_ascii_case(t)) {
                return self.call_unit(u, "workspace", params).await;
            }
        }
        let slns: Vec<&crate::types::WorkspaceUnit> = all_dotnet
            .iter()
            .copied()
            .filter(|u| u.kind == crate::types::WorkspaceUnitKind::Solution)
            .collect();
        let targets = if !slns.is_empty() { slns } else { all_dotnet };
        if targets.len() == 1 {
            return self.call_unit(targets[0], "workspace", params).await;
        }
        let outcomes = self.fanout_units(&targets, "workspace", params).await;
        let items: Vec<Value> = outcomes
            .into_iter()
            .map(|(alias, res)| {
                json!({
                    "alias": alias,
                    "status": res.status,
                    "summary": res.summary,
                    "data": res.data,
                })
            })
            .collect();
        AgentResult::ok(
            format!("Discovered .NET projects across {} unit(s).", items.len()),
            json!({ "items": items }),
        )
    }

    pub(super) fn handle_workspace_select(&self, target: Option<&str>) -> AgentResult {
        let Some(req) = target.map(str::trim).filter(|s| !s.is_empty()) else {
            *self.active_alias.write().unwrap_or_else(|e| e.into_inner()) = None;
            return AgentResult::ok(
                "Cleared active workspace unit selection (federation active).",
                json!({ "active": null }),
            );
        };

        let Some(found) = self
            .units
            .iter()
            .find(|u| u.alias.eq_ignore_ascii_case(req))
        else {
            let known: Vec<&str> = self.units.iter().map(|u| u.alias.as_str()).collect();
            return AgentResult::error_with_data(
                format!(
                    "Unknown alias '{req}'. Known aliases: {}.",
                    known.join(", ")
                ),
                json!({ "known": known }),
                vec!["workspace(action=\"solutions\")".to_string()],
            );
        };

        *self.active_alias.write().unwrap_or_else(|e| e.into_inner()) = Some(found.alias.clone());
        AgentResult::ok(
            format!("Active workspace unit set to '{}'.", found.alias),
            json!({ "active": found.alias, "kind": found.kind.as_str() }),
        )
    }

    pub(super) fn handle_workspace_tree(&self, target: Option<&str>, depth: usize) -> AgentResult {
        let resolved = target.and_then(|t| {
            let trimmed = t.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some(unit) = self
                .units
                .iter()
                .find(|u| u.alias.eq_ignore_ascii_case(trimmed))
            {
                return Some(unit.root_dir.clone());
            }
            let p = Path::new(trimmed);
            let candidate = if p.is_absolute() {
                lexical_normalize(p)
            } else {
                lexical_normalize(&self.anchor.root.join(trimmed.replace('\\', "/")))
            };
            if candidate.is_dir() && is_path_within(&self.anchor.root, &candidate) {
                Some(candidate)
            } else {
                None
            }
        });

        let rendered = render_tree(&self.anchor.root, resolved.as_deref(), depth);
        AgentResult::ok("Workspace tree.", Value::String(rendered))
    }

    pub(super) fn handle_workspace_capabilities() -> AgentResult {
        AgentResult::ok(
            "Available operations behind the 8-tool unified C#/.NET, Rust, and TypeScript/Angular hub.",
            json!({
                "tools": ["workspace", "search", "read", "context", "refactor", "cleanup", "verify", "build"],
                "workspace": ["status", "solutions", "select", "tree", "worktrees", "open", "switch", "close", "projects", "crates", "capabilities", "reload", "feedback", "telemetry", "shutdown"],
                "search": ["symbol", "text", "regex", "file"],
                "read": ["outline", "skeleton", "range", "content", "signature", "body", "callers", "callees", "references", "implementations", "diagnostics"],
                "refactor": ["edit", "rename", "change_signature", "safe_delete", "split_to_dir_mod", "extract_module", "move_items", "delete_file", "move_file", "rewrite_use_path", "auto_import", "code_action", "commit", "undo"],
                "cleanup": ["auto_import", "format", "code-actions", "safe"],
                "verify": ["syntax", "semantic", "analyzers", "cargo", "ngc", "tsc"],
                "build": ["check", "typecheck", "build", "rebuild", "restore", "lint", "test", "clippy", "build_test", "clippy_test", "check_test", "fmt", "fmt_check"],
                "backends": crate::normalize::capabilities_backends_json(),
                "investigation": {
                    "views": [
                        { "name": "connect", "required": ["targets"], "optional": ["depth", "verify", "include", "excludeTests", "budget"] },
                        { "name": "shape", "required": ["targets|target"], "optional": ["include", "excludeTests", "budget"] },
                        { "name": "compare", "required": ["targets"], "optional": ["include", "excludeTests", "budget"] },
                        { "name": "timeline", "required": ["target"], "optional": ["events", "include", "excludeTests", "budget"] }
                    ],
                    "questions": {
                        "max": 12,
                        "minBudgetPerQuestion": 600,
                        "required": ["id", "view"],
                        "fields": ["id", "view", "target", "targets", "depth", "events", "include", "verify", "excludeTests"]
                    },
                    "languages": {
                        "indexed": ["rust", "csharp", "ts/js", "config"],
                        "skipped": []
                    },
                    "confidence": ["PROVEN", "SYNTACTIC", "AMBIGUOUS(k)", "HEURISTIC", "WEAK", "UNKNOWN"]
                },
            }),
        )
    }
}
