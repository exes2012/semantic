use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use rust_backend::build_log::parse_build_log_target;

use crate::changed_context::parse_changed_context_request;
use crate::discovery::{
    detect_anchor, discover_from_anchor, discover_workspace, has_git_marker, is_valid_code_root,
    is_worktrees_slot, list_git_worktrees,
};
use crate::routing::{
    append_line_col_suffix, extract_path_hint, parse_rust_symbol_handle,
    parse_target_line_col_spec, parse_ts_symbol_handle, split_file_symbol,
};
use crate::types::{
    canonical_windows_key, is_path_within, lexical_normalize, strip_prefix_ci_path, AgentResult,
    AgentResultExt, AnchorInfo,
};

use super::{
    extract_search_path_hint, first_batch_edit_target, first_batch_target, str_param,
    strip_glob_tail, ContextEntry, Hub, LoadedContext, OwnedInFlightGuard, WorkspaceContext,
};

pub(super) struct ResolvedCall {
    pub(super) ctx: OwnedInFlightGuard,
    pub(super) params: Value,
    pub(super) rebound: bool,
    pub(super) evicted: Vec<Arc<WorkspaceContext>>,
}

impl Hub {
    // ---------------- HubRegistry Dynamic Binding ----------------

    /// Inspects stateless `workspace` param, cross-context `<alias>::` prefixes, and explicit path arguments
    /// to bind the right `WorkspaceContext` WITHOUT mutating global `primary` (multi-agent safe!).
    pub(super) fn resolve_context_for_call(
        &self,
        tool: &str,
        mut params: Value,
    ) -> Result<ResolvedCall, String> {
        let primary = self.primary_context();
        let primary_key = canonical_windows_key(&primary.anchor.root);
        let mut evicted_all = Vec::new();

        // Step 0: Explicit stateless `workspace` / `root` parameter binds a context without touching `primary`!
        let base_ctx = if let Some((explicit_ctx, evicted)) =
            self.resolve_explicit_workspace_param(&primary, &mut params)?
        {
            evicted_all.extend(evicted);
            explicit_ctx
        } else if let Some(alias_ctx) = self.find_loaded_context_for_alias(&primary, tool, &params)
        {
            // Step 1: Route `<alias>::...` handles/scopes to whichever loaded context owns that alias!
            alias_ctx
        } else {
            self.touch_context_guarded(&primary)
        };

        let base_rebound = canonical_windows_key(&base_ctx.anchor.root) != primary_key;

        let path_hint = match tool {
            "search" => extract_search_path_hint(&base_ctx.units, &params),
            "read" | "verify" | "refactor" | "cleanup" | "build" => str_param(&params, "target")
                .or_else(|| first_batch_target(&params))
                .or_else(|| first_batch_edit_target(&params))
                .and_then(|t| extract_path_hint(&base_ctx.units, t))
                .map(ToOwned::to_owned),
            "context" => {
                if parse_changed_context_request(&params).is_some() {
                    None
                } else {
                    str_param(&params, "target")
                        .or_else(|| first_batch_target(&params))
                        .or_else(|| str_param(&params, "scope"))
                        .and_then(|s| extract_path_hint(&base_ctx.units, s))
                        .map(ToOwned::to_owned)
                }
            }
            _ => None,
        };

        let Some(hint) = path_hint else {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        };

        // Stored build log / investigation artifact handles (`artifact://build/<id>`,
        // `build-log:<id>`, `artifact://investigation/<id>`) resolve against the shared
        // artifacts directory rather than workspace files.
        if parse_build_log_target(&hint).is_some()
            || crate::investigate::artifact::is_investigation_artifact_target(&hint)
        {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        }

        // Strip trailing wildcards from globs like `.worktrees/fix-1/**` to locate the target directory.
        let base_hint = strip_glob_tail(&hint);
        if base_hint.is_empty() {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        }

        let slash = base_hint.replace('\\', "/");
        let p = Path::new(&slash);
        let abs = if p.is_absolute() {
            lexical_normalize(p)
        } else {
            // If it matches `<alias>/...` without parent traversal, stay in base_ctx!
            if !slash.split('/').any(|seg| seg == "..")
                && base_ctx.units.iter().any(|u| {
                    slash.eq_ignore_ascii_case(&u.alias)
                        || crate::types::strip_prefix_ascii_ci(&slash, &u.alias)
                            .is_some_and(|r| r.starts_with('/'))
                })
            {
                return Ok(ResolvedCall {
                    ctx: base_ctx,
                    params,
                    rebound: base_rebound,
                    evicted: evicted_all,
                });
            }
            lexical_normalize(&base_ctx.anchor.root.join(p))
        };

        let inside_base = is_path_within(&base_ctx.anchor.root, &abs);
        let nested_git = if inside_base {
            find_nested_git_boundary(&base_ctx.anchor.root, &abs)
                .filter(|g| !base_ctx.owns_git_root(g))
        } else {
            None
        };

        // Fast path: inside base_ctx workspace and does NOT cross an unowned `.git` worktree boundary!
        if inside_base && nested_git.is_none() {
            return Ok(ResolvedCall {
                ctx: base_ctx,
                params,
                rebound: base_rebound,
                evicted: evicted_all,
            });
        }

        // Dynamic rebinding needed: either crossed into `.worktrees/<name>` OR points outside base root.
        let target_anchor = if let Some(wt_root) = nested_git {
            detect_anchor(&wt_root)
        } else {
            let probe_dir = nearest_existing_dir(&abs).ok_or_else(|| {
                format!(
                    "Access denied: path '{hint}' is outside workspace '{}' and does not exist.",
                    base_ctx.anchor.root.display()
                )
            })?;
            let detected = detect_anchor(&probe_dir);
            if !is_valid_code_root(&detected) {
                return Err(format!(
                    "Access denied: path '{hint}' is outside workspace '{}' and not inside a recognized project/git root.",
                    base_ctx.anchor.root.display()
                ));
            }
            detected
        };

        let (bound_ctx, evicted) = self.get_or_load_context(target_anchor);
        evicted_all.extend(evicted);
        rebase_params_for_context(tool, &base_ctx.anchor.root, &bound_ctx.anchor.root, &mut params);
        let rebound = canonical_windows_key(&bound_ctx.anchor.root) != primary_key;
        Ok(ResolvedCall {
            ctx: bound_ctx,
            params,
            rebound,
            evicted: evicted_all,
        })
    }

    pub(super) fn resolve_explicit_workspace_param(
        &self,
        primary: &WorkspaceContext,
        params: &mut Value,
    ) -> Result<Option<LoadedContext>, String> {
        let raw = {
            let Some(map) = params.as_object_mut() else {
                return Ok(None);
            };
            let ws = map
                .remove("workspace")
                .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                .filter(|s| !s.is_empty());
            let root = map
                .remove("root")
                .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
                .filter(|s| !s.is_empty());
            ws.or(root)
        };
        let Some(raw) = raw else {
            return Ok(None);
        };

        let resolved_target = self.resolve_workspace_target_path(primary, &raw);
        if !resolved_target.exists() {
            return Err(format!(
                "Workspace target does not exist: '{raw}' (resolved '{}').",
                resolved_target.display()
            ));
        }

        let anchor = if resolved_target.is_file() {
            discover_workspace(None, Some(&resolved_target))?.anchor
        } else {
            detect_anchor(&resolved_target)
        };
        Ok(Some(self.get_or_load_context(anchor)))
    }

    pub(super) fn resolve_workspace_target_path(&self, primary: &WorkspaceContext, raw: &str) -> PathBuf {
        let worktrees = list_git_worktrees(&primary.anchor);
        if let Some(wt) = worktrees.iter().find(|wt| {
            wt.name.eq_ignore_ascii_case(raw)
                || (raw.eq_ignore_ascii_case("main") && wt.is_main)
        }) {
            return PathBuf::from(&wt.root);
        }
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
    }

    /// Scans all loaded contexts in `HubRegistry` when a handle/target/scope names an alias not present
    /// in `primary` (e.g., `ab-cs-mcp::sym:...` while another concurrent agent opened `rust-dxf`).
    fn find_loaded_context_for_alias(
        &self,
        primary: &WorkspaceContext,
        tool: &str,
        params: &Value,
    ) -> Option<OwnedInFlightGuard> {
        let candidate_alias = extract_candidate_alias(tool, params)?;
        if primary
            .units
            .iter()
            .any(|u| u.alias.eq_ignore_ascii_case(&candidate_alias))
        {
            return None;
        }

        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
        let best_key = guard
            .iter()
            .filter(|(_, entry)| {
                entry
                    .ctx
                    .units
                    .iter()
                    .any(|u| u.alias.eq_ignore_ascii_case(&candidate_alias))
            })
            .max_by_key(|(_, entry)| entry.last_used)
            .map(|(k, _)| k.clone())?;
        let entry = guard.get_mut(&best_key)?;
        entry.last_used = tick;
        entry.last_used_at = now;
        Some(OwnedInFlightGuard::acquire(Arc::clone(&entry.ctx)))
    }

    pub(super) fn touch_context_guarded(&self, ctx: &Arc<WorkspaceContext>) -> OwnedInFlightGuard {
        let key = canonical_windows_key(&ctx.anchor.root);
        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&key) {
            entry.last_used = tick;
            entry.last_used_at = Instant::now();
        }
        OwnedInFlightGuard::acquire(Arc::clone(ctx))
    }

    pub(super) fn get_or_load_context(
        &self,
        anchor: AnchorInfo,
    ) -> (OwnedInFlightGuard, Vec<Arc<WorkspaceContext>>) {
        let key = canonical_windows_key(&anchor.root);
        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();

        let mut replace_empty_cached = false;
        {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&key) {
                if !entry.ctx.units.is_empty() {
                    entry.last_used = tick;
                    entry.last_used_at = now;
                    return (
                        OwnedInFlightGuard::acquire(Arc::clone(&entry.ctx)),
                        Vec::new(),
                    );
                }
                replace_empty_cached = true;
            }
        }

        let discovery = discover_from_anchor(anchor);
        if replace_empty_cached && discovery.units.is_empty() {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&key) {
                entry.last_used = tick;
                entry.last_used_at = now;
                return (
                    OwnedInFlightGuard::acquire(Arc::clone(&entry.ctx)),
                    Vec::new(),
                );
            }
        }
        let new_ctx = WorkspaceContext::from_discovery(discovery);
        let primary_key = canonical_windows_key(&self.primary_context().anchor.root);

        let mut evicted = Vec::new();
        let (leased, replaced_primary) = {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            if !replace_empty_cached {
                if let Some(existing) = guard.get_mut(&key) {
                    if !existing.ctx.units.is_empty() {
                        existing.last_used = tick;
                        existing.last_used_at = now;
                        return (
                            OwnedInFlightGuard::acquire(Arc::clone(&existing.ctx)),
                            Vec::new(),
                        );
                    }
                }
            }
            let leased = OwnedInFlightGuard::acquire(Arc::clone(&new_ctx));
            if let Some(old_entry) = guard.insert(
                key.clone(),
                ContextEntry {
                    ctx: Arc::clone(&new_ctx),
                    last_used: tick,
                    last_used_at: now,
                },
            ) {
                evicted.push(old_entry.ctx);
            }
            // Soft LRU eviction: NEVER evict primary, the newly loaded context, OR any context with active in-flight calls!
            while guard.len() > self.max_contexts {
                let victim = guard
                    .iter()
                    .filter(|(k, e)| {
                        **k != primary_key && **k != key && e.ctx.in_flight_count() == 0
                    })
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone());
                let Some(vkey) = victim else { break };
                if let Some(removed) = guard.remove(&vkey) {
                    evicted.push(removed.ctx);
                }
            }
            (leased, key == primary_key)
        };
        if replaced_primary {
            *self.primary.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(leased.arc());
        }
        (leased, evicted)
    }

    /// Re-discovers workspace units for `root` and replaces the cached `WorkspaceContext`
    /// if the unit list changed (e.g. `Cargo.toml` or `.sln` appeared after initial open).
    pub(super) fn reload_context_for_root(
        &self,
        root: &Path,
    ) -> (OwnedInFlightGuard, Vec<Arc<WorkspaceContext>>, bool) {
        let key = canonical_windows_key(root);
        let anchor = detect_anchor(root);
        let discovery = discover_from_anchor(anchor);
        let new_sig: Vec<(String, String, PathBuf)> = discovery
            .units
            .iter()
            .map(|u| (u.alias.clone(), u.kind.as_str().to_string(), u.entry_point.clone()))
            .collect();

        let primary_key = canonical_windows_key(&self.primary_context().anchor.root);
        let tick = self.lru_seq.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();

        {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&key) {
                let old_sig: Vec<(String, String, PathBuf)> = entry
                    .ctx
                    .units
                    .iter()
                    .map(|u| (u.alias.clone(), u.kind.as_str().to_string(), u.entry_point.clone()))
                    .collect();
                if old_sig == new_sig {
                    entry.last_used = tick;
                    entry.last_used_at = now;
                    return (
                        OwnedInFlightGuard::acquire(Arc::clone(&entry.ctx)),
                        Vec::new(),
                        false,
                    );
                }
            }
        }

        let new_ctx = WorkspaceContext::from_discovery(discovery);
        let mut evicted = Vec::new();
        let leased = {
            let mut guard = self.contexts.write().unwrap_or_else(|e| e.into_inner());
            let leased = OwnedInFlightGuard::acquire(Arc::clone(&new_ctx));
            if let Some(old) = guard.insert(
                key.clone(),
                ContextEntry {
                    ctx: Arc::clone(&new_ctx),
                    last_used: tick,
                    last_used_at: now,
                },
            ) {
                evicted.push(old.ctx);
            }
            leased
        };
        if key == primary_key {
            *self.primary.write().unwrap_or_else(|e| e.into_inner()) = Arc::clone(leased.arc());
        }
        (leased, evicted, true)
    }
}

fn find_nested_git_boundary(primary_root: &Path, abs_path: &Path) -> Option<PathBuf> {
    let primary_key = canonical_windows_key(primary_root);
    let mut cur = if abs_path.is_dir() {
        abs_path.to_path_buf()
    } else {
        abs_path.parent()?.to_path_buf()
    };

    loop {
        let cur_key = canonical_windows_key(&cur);
        if cur_key == primary_key || !is_path_within(primary_root, &cur) {
            return None;
        }
        if has_git_marker(&cur) || is_worktrees_slot(&cur) {
            return Some(cur);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
}

fn nearest_existing_dir(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    for _ in 0..16 {
        if cur.is_dir() {
            return Some(cur);
        }
        if cur.is_file() {
            return cur.parent().map(Path::to_path_buf);
        }
        let parent = cur.parent()?;
        if parent == cur {
            return None;
        }
        cur = parent.to_path_buf();
    }
    None
}

/// Rebases `target`, `scope`, and `arguments.path` from `old_root` into `new_root` after dynamic context rebinding.
fn rebase_params_for_context(tool: &str, old_root: &Path, new_root: &Path, params: &mut Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };

    if tool == "search" {
        if let Some(scope) = map.get("scope").and_then(Value::as_str).map(ToOwned::to_owned) {
            if let Some(rebased) = rebase_dir_or_glob(old_root, new_root, &scope) {
                if rebased.is_empty() || rebased == "**" {
                    map.remove("scope");
                } else {
                    map.insert("scope".to_string(), Value::String(rebased));
                }
            }
        }
        if let Some(Value::Object(ref mut args)) = map.get_mut("arguments") {
            if let Some(p) = args.get("path").and_then(Value::as_str).map(ToOwned::to_owned) {
                if let Some(rebased) = rebase_dir_or_glob(old_root, new_root, &p) {
                    if rebased.is_empty() || rebased == "**" {
                        args.remove("path");
                    } else {
                        args.insert("path".to_string(), Value::String(rebased));
                    }
                }
            }
        }
        return;
    }

    if let Some(Value::Array(ref mut arr)) = map.get_mut("targets") {
        for item in arr.iter_mut() {
            if let Value::String(raw) = item {
                if let Some(rebased) = rebase_target_string(old_root, new_root, raw) {
                    *raw = rebased;
                }
            }
        }
    }

    if let Some(raw) = map.get("target").and_then(Value::as_str).map(ToOwned::to_owned) {
        if let Some(rebased) = rebase_target_string(old_root, new_root, &raw) {
            map.insert("target".to_string(), Value::String(rebased));
        }
    }

    if let Some(Value::Array(ref mut arr)) = map.get_mut("edits") {
        rebase_edits_for_context(old_root, new_root, arr);
    }

    if let Some(Value::Object(ref mut args)) = map.get_mut("arguments") {
        if let Some(Value::Array(ref mut arr)) = args.get_mut("edits") {
            rebase_edits_for_context(old_root, new_root, arr);
        }
        for path_key in ["to", "destination", "newPath"] {
            if let Some(raw_to) = args
                .get(path_key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
            {
                if let Some(rebased) = rebase_target_string(old_root, new_root, &raw_to) {
                    args.insert(path_key.to_string(), Value::String(rebased));
                }
            }
        }
    }
}

fn rebase_edits_for_context(old_root: &Path, new_root: &Path, arr: &mut [Value]) {
    for item in arr.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if let Some(raw) = obj.get("target").and_then(Value::as_str).map(ToOwned::to_owned) {
            if let Some(rebased) = rebase_target_string(old_root, new_root, &raw) {
                obj.insert("target".to_string(), Value::String(rebased));
            }
        }
    }
}

fn rebase_target_string(old_root: &Path, new_root: &Path, raw: &str) -> Option<String> {
    if let Some((rel, tail)) = parse_rust_symbol_handle(raw) {
        return rebase_plain_path(old_root, new_root, rel).map(|r| format!("rs:{r}{tail}"));
    }
    if let Some((rel, tail)) = parse_ts_symbol_handle(raw) {
        return rebase_plain_path(old_root, new_root, rel).map(|r| format!("ts:{r}{tail}"));
    }
    if let Some((file_part, sym_part)) = split_file_symbol(raw) {
        return rebase_plain_path(old_root, new_root, file_part).map(|r| format!("{r}::{sym_part}"));
    }
    let parsed = parse_target_line_col_spec(raw);
    let mut rebased = rebase_plain_path(old_root, new_root, parsed.path)?;
    append_line_col_suffix(&mut rebased, &parsed.line_spec, parsed.column);
    Some(rebased)
}

fn rebase_plain_path(old_root: &Path, new_root: &Path, raw: &str) -> Option<String> {
    let norm_slashes = raw.replace('\\', "/");
    let p = Path::new(&norm_slashes);
    let abs = if p.is_absolute() {
        lexical_normalize(p)
    } else {
        lexical_normalize(&old_root.join(p))
    };
    let rel = strip_prefix_ci_path(new_root, &abs)?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn rebase_dir_or_glob(old_root: &Path, new_root: &Path, raw: &str) -> Option<String> {
    let norm = raw.replace('\\', "/");
    let base = strip_glob_tail(&norm);
    let tail = norm
        .strip_prefix(&base)
        .unwrap_or("")
        .trim_start_matches('/');
    let rebased_base = rebase_plain_path(old_root, new_root, &base)?;
    if rebased_base.is_empty() {
        Some(tail.to_string())
    } else if tail.is_empty() {
        Some(rebased_base)
    } else {
        Some(format!("{rebased_base}/{tail}"))
    }
}

impl WorkspaceContext {
    pub(super) fn start_rust_unit_warmup(&self, unit: &crate::types::WorkspaceUnit) {
        if !unit.kind.is_rust() {
            return;
        }
        let key = unit.alias.to_ascii_lowercase();
        if let Some(rb) = self.rust_backends.get(&key) {
            rb.start_warmup();
        }
    }

    pub(super) fn maybe_warmup_rust_for_path(&self, path: &Path, route_target: &str) {
        if !path.is_file()
            || !path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
        {
            return;
        }
        if let crate::routing::RouteDecision::Unit(unit) = crate::routing::route_unit(
            &self.units,
            &self.anchor.root,
            Some(route_target),
            self.active_alias().as_deref(),
        ) {
            self.start_rust_unit_warmup(unit);
        }
    }
}

pub(super) fn tag_rebound_root(res: &mut AgentResult, root: &Path) {
    let root_str = root.to_string_lossy().to_string();
    match res.data {
        Some(Value::Object(ref mut map)) => {
            map.entry("workspaceRoot".to_string())
                .or_insert_with(|| Value::String(root_str));
        }
        None if !res.is_error() => {
            res.data = Some(json!({ "workspaceRoot": root_str }));
        }
        _ => {}
    }
}

fn extract_candidate_alias(tool: &str, params: &Value) -> Option<String> {
    let probe = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        let cut = trimmed.find("::")?;
        let prefix = trimmed[..cut].trim();
        if prefix.is_empty()
            || prefix.contains('/')
            || prefix.contains('\\')
            || prefix.contains('.')
            || prefix.eq_ignore_ascii_case("crate")
            || prefix.eq_ignore_ascii_case("self")
            || prefix.eq_ignore_ascii_case("super")
            || prefix.eq_ignore_ascii_case("std")
            || prefix.eq_ignore_ascii_case("core")
            || prefix.eq_ignore_ascii_case("alloc")
        {
            return None;
        }
        Some(prefix.to_string())
    };

    if tool == "search" {
        if let Some(scope) = str_param(params, "scope") {
            if let Some(alias) = probe(scope) {
                return Some(alias);
            }
            if !scope.contains('/') && !scope.contains('\\') && !scope.contains('.') {
                return Some(scope.to_string());
            }
        }
        if let Some(q) = str_param(params, "query") {
            return probe(q);
        }
        return None;
    }

    if let Some(target) = str_param(params, "target") {
        if let Some(alias) = probe(target) {
            return Some(alias);
        }
    }
    if let Some(scope) = str_param(params, "scope") {
        if let Some(alias) = probe(scope) {
            return Some(alias);
        }
        if !scope.contains('/') && !scope.contains('\\') && !scope.contains('.') {
            return Some(scope.to_string());
        }
    }
    None
}

