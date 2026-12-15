//! Semantic symbol-aware `git diff` context for `context(target="changed")` / `changed:<base>`.
//!
//! Replaces hundreds of lines of raw unified diff text with a compact symbol map:
//! - Runs `git diff --unified=0` (+ staged diff + untracked files) via the bounded process runner
//!   with `GIT_PAGER=cat` and a 5 s timeout.
//! - Maps every changed line hunk onto its innermost enclosing tree-sitter declaration across
//!   Rust, C#, TypeScript/JS, and Angular HTML via the RAM file cache.
//! - When an owning semantic unit is warm, fetches 1-hop `callers` for the top modified symbols
//!   and highlights affected test files (`affectedTests`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::process::Command;
use tokio::task::JoinSet;

use rust_backend::process_exec::run_bounded_command;

use crate::fast_search::is_strict_test_path;
use crate::file_cache::read_cached_text_file;
use crate::hub::WorkspaceContext;
use crate::syntax::{extract_file_declarations, OutlineEntry};
use crate::types::{AgentResult, AgentResultExt};

const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const GIT_PIPE_GRACE: Duration = Duration::from_millis(200);
const MAX_CHANGED_FILES: usize = 30;
const MAX_CALLER_ENRICH_SYMBOLS: usize = 4;

#[derive(Debug, Clone)]
pub(crate) struct HunkSpan {
    pub start_line: usize,
    pub end_line: usize,
    pub added: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FileDiffInfo {
    pub(crate) added: usize,
    pub(crate) deleted: usize,
    pub(crate) untracked: bool,
    pub(crate) hunks: Vec<HunkSpan>,
}

struct CallerEnrichResult {
    file_idx: usize,
    sym_idx: usize,
    callers: Vec<String>,
    total: u64,
    tests: Vec<String>,
}

#[derive(Debug, Clone)]
struct ChangedSymbolInfo {
    file: String,
    path: PathBuf,
    name: String,
    qualified_name: String,
    kind: String,
    line: usize,
    end_line: usize,
    signature: String,
    added: usize,
    deleted: usize,
}

/// Detects whether a `context(...)` call requests semantic git-changed diff mode,
/// returning `Some(optional_base_ref)` (e.g. `target="changed"`, `"changed:HEAD~1"`, `"git:changed"`).
pub fn parse_changed_context_request(params: &Value) -> Option<Option<String>> {
    let explicit_base = params
        .get("base")
        .or_else(|| params.get("arguments").and_then(|a| a.get("base")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let check = |raw: &str| -> Option<Option<String>> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "changed" | "git:changed" | "git:diff" | "diff") {
            return Some(explicit_base.clone());
        }
        if let Some(rest) = trimmed
            .strip_prefix("changed:")
            .or_else(|| trimmed.strip_prefix("CHANGED:"))
            .or_else(|| trimmed.strip_prefix("git:diff:"))
        {
            let r = rest.trim();
            return Some(if r.is_empty() {
                explicit_base.clone()
            } else {
                Some(r.to_string())
            });
        }
        None
    };

    if let Some(t) = params.get("target").and_then(Value::as_str) {
        if let Some(res) = check(t) {
            return Some(res);
        }
    }
    if let Some(task) = params.get("task").and_then(Value::as_str) {
        if let Some(res) = check(task) {
            return Some(res);
        }
    }
    if params.get("target").is_none()
        && params.get("targets").is_none()
        && params.get("task").is_none()
    {
        if let Some(scope) = params.get("scope").and_then(Value::as_str) {
            if scope.trim().eq_ignore_ascii_case("changed") {
                return Some(explicit_base);
            }
        }
    }
    None
}

/// Builds a compact semantic symbol-level diff map for working-tree or `<base>` git changes.
pub async fn build_changed_context(
    ctx: &Arc<WorkspaceContext>,
    base_ref: Option<&str>,
) -> AgentResult {
    if let Some(b) = base_ref {
        if !is_safe_git_ref(b) {
            return AgentResult::error(format!(
                "Invalid git base ref '{b}'. Must not start with '-' or contain whitespace."
            ));
        }
    }

    let root = ctx.anchor().root.clone();
    let diff_map = match collect_git_changes(&root, base_ref).await {
        Ok(m) => m,
        Err(msg) => return AgentResult::error(msg),
    };

    if diff_map.is_empty() {
        let label = base_ref.unwrap_or("working tree");
        return AgentResult::ok(
            format!("No changed files detected ({label})."),
            json!({
                "changedContext": true,
                "base": base_ref,
                "totalFiles": 0,
                "totalSymbols": 0,
                "files": [],
                "affectedTests": [],
            }),
        );
    }

    let total_files = diff_map.len();
    let mut file_entries: Vec<Value> = Vec::new();
    let mut enrich_candidates: Vec<(usize, usize, ChangedSymbolInfo)> = Vec::new();
    let mut total_symbols = 0usize;

    for (rel, info) in diff_map.into_iter().take(MAX_CHANGED_FILES) {
        let full_path = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let symbols = map_hunks_to_symbols(&full_path, &root, &rel, &info);
        total_symbols += symbols.len();

        let file_idx = file_entries.len();
        let sym_json: Vec<Value> = symbols
            .iter()
            .enumerate()
            .map(|(sym_idx, s)| {
                if enrich_candidates.len() < MAX_CALLER_ENRICH_SYMBOLS
                    && !is_strict_test_path(&s.file)
                    && matches!(
                        s.kind.as_str(),
                        "fn" | "function" | "method" | "constructor" | "struct" | "class" | "trait" | "interface"
                    )
                {
                    enrich_candidates.push((file_idx, sym_idx, s.clone()));
                }
                json!({
                    "name": s.qualified_name,
                    "kind": s.kind,
                    "line": s.line,
                    "endLine": s.end_line,
                    "signature": s.signature,
                    "added": s.added,
                    "deleted": s.deleted,
                })
            })
            .collect();

        let hunk_ranges: Vec<String> = info
            .hunks
            .iter()
            .take(8)
            .map(|h| {
                if h.end_line > h.start_line {
                    format!("{}-{}", h.start_line, h.end_line)
                } else {
                    h.start_line.to_string()
                }
            })
            .collect();

        file_entries.push(json!({
            "file": rel,
            "added": info.added,
            "deleted": info.deleted,
            "untracked": info.untracked,
            "hunks": hunk_ranges,
            "symbols": sym_json,
        }));
    }

    // Parallel 1-hop caller lookup for top modified symbols in ALREADY-warm units (zero cold stall).
    let mut affected_tests: Vec<String> = Vec::new();
    let mut seen_tests: HashSet<String> = HashSet::new();
    let mut jobs: JoinSet<CallerEnrichResult> = JoinSet::new();

    for (file_idx, sym_idx, sym) in enrich_candidates {
        if !ctx.is_path_unit_warm_fast(&sym.path) {
            continue;
        }
        let ctx_c = Arc::clone(ctx);
        let target = format!("{}::{}", sym.file, sym.name);
        jobs.spawn(async move {
            let res = ctx_c
                .read_single_for_slice(json!({
                    "target": target,
                    "view": "callers",
                    "limit": 8,
                    "budget": 1_200,
                }))
                .await;
            let mut callers = Vec::new();
            let mut tests = Vec::new();
            let mut total = 0u64;
            if !res.is_error() {
                if let Some(data) = res.data.as_ref() {
                    total = data.get("total").and_then(Value::as_u64).unwrap_or(0);
                    if let Some(items) = data.get("items").and_then(Value::as_array) {
                        for it in items {
                            let file = it.get("file").and_then(Value::as_str).unwrap_or("");
                            let line = it.get("line").and_then(Value::as_u64).unwrap_or(0);
                            let cname = it
                                .get("name")
                                .or_else(|| it.get("containingSymbol"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let label = if !cname.is_empty() && !file.is_empty() && line > 0 {
                                format!("{cname} ({file}:{line})")
                            } else if !file.is_empty() && line > 0 {
                                format!("{file}:{line}")
                            } else {
                                continue;
                            };
                            if is_strict_test_path(file) {
                                tests.push(label);
                            } else if callers.len() < 4 {
                                callers.push(label);
                            }
                        }
                    }
                }
            }
            CallerEnrichResult {
                file_idx,
                sym_idx,
                callers,
                total,
                tests,
            }
        });
    }

    while let Some(joined) = jobs.join_next().await {
        if let Ok(CallerEnrichResult {
            file_idx: f_idx,
            sym_idx: s_idx,
            callers,
            total,
            tests,
        }) = joined
        {
            for t in tests {
                if seen_tests.insert(t.clone()) {
                    affected_tests.push(t);
                }
            }
            if total > 0 || !callers.is_empty() {
                if let Some(sym_obj) = file_entries
                    .get_mut(f_idx)
                    .and_then(|f| f.get_mut("symbols"))
                    .and_then(Value::as_array_mut)
                    .and_then(|arr| arr.get_mut(s_idx))
                    .and_then(Value::as_object_mut)
                {
                    sym_obj.insert(
                        "callers".to_string(),
                        json!({ "total": total, "top": callers }),
                    );
                }
            }
        }
    }

    let scope_desc = base_ref
        .map(|b| format!("vs {b}"))
        .unwrap_or_else(|| "working tree".to_string());
    let summary = format!(
        "Semantic diff ({scope_desc}): {total_files} file(s), {total_symbols} changed symbol(s), {} affected test(s).",
        affected_tests.len()
    );

    AgentResult::ok(
        summary,
        json!({
            "changedContext": true,
            "base": base_ref,
            "totalFiles": total_files,
            "totalSymbols": total_symbols,
            "truncated": total_files > MAX_CHANGED_FILES,
            "files": file_entries,
            "affectedTests": affected_tests,
        }),
    )
}

async fn collect_git_changes(
    root: &Path,
    base_ref: Option<&str>,
) -> Result<BTreeMap<String, FileDiffInfo>, String> {
    let mut map: BTreeMap<String, FileDiffInfo> = BTreeMap::new();

    if let Some(base) = base_ref {
        let out = run_git(root, &["diff", "--unified=0", "--no-color", base]).await?;
        parse_unified_diff(&out, &mut map);
    } else {
        // Working tree (unstaged) + index (staged) + untracked new files.
        let unstaged = run_git(root, &["diff", "--unified=0", "--no-color"]).await?;
        parse_unified_diff(&unstaged, &mut map);

        let staged = run_git(root, &["diff", "--cached", "--unified=0", "--no-color"]).await?;
        parse_unified_diff(&staged, &mut map);

        if let Ok(untracked) =
            run_git(root, &["ls-files", "--others", "--exclude-standard"]).await
        {
            for line in untracked.lines().map(str::trim).filter(|s| !s.is_empty()) {
                let norm = line.replace('\\', "/");
                let full = root.join(norm.replace('/', std::path::MAIN_SEPARATOR_STR));
                let line_count = read_cached_text_file(&full, root)
                    .map(|s| s.lines().count())
                    .unwrap_or(0);
                let entry = map.entry(norm).or_default();
                entry.untracked = true;
                if line_count > 0 {
                    entry.added = entry.added.max(line_count);
                    entry.hunks.push(HunkSpan {
                        start_line: 1,
                        end_line: line_count,
                        added: line_count,
                        deleted: 0,
                    });
                }
            }
        }
    }

    Ok(map)
}

async fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.current_dir(root)
        .args(args)
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat");
    let out = run_bounded_command(cmd, GIT_TIMEOUT, GIT_PIPE_GRACE)
        .await
        .map_err(|e| format!("Failed to run git {}: {e}", args.first().copied().unwrap_or("")))?;
    if out.timed_out {
        return Err(format!("git diff timed out after {}s.", GIT_TIMEOUT.as_secs()));
    }
    if out.exit_code != 0 {
        let msg = out.stderr.trim();
        return Err(if msg.is_empty() {
            format!("git {} failed (exit {}).", args.first().copied().unwrap_or(""), out.exit_code)
        } else {
            format!("git error: {msg}")
        });
    }
    Ok(out.stdout)
}

/// Parses `git diff --unified=0` output into per-file changed line spans and +/- counts.
pub(crate) fn parse_unified_diff(diff_text: &str, out: &mut BTreeMap<String, FileDiffInfo>) {
    let mut current_file: Option<String> = None;

    for line in diff_text.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            let clean = rest.trim().trim_matches('"').replace('\\', "/");
            if !clean.is_empty() {
                current_file = Some(clean);
            }
            continue;
        }
        if line.starts_with("+++ /dev/null") {
            current_file = None;
            continue;
        }
        if line.starts_with("@@ ") {
            if let Some(ref file) = current_file {
                if let Some(hunk) = parse_hunk_header(line) {
                    let entry = out.entry(file.clone()).or_default();
                    entry.added += hunk.added;
                    entry.deleted += hunk.deleted;
                    entry.hunks.push(hunk);
                }
            }
        }
    }
}

/// Parses `@@ -old_s[,old_c] +new_s[,new_c] @@` into a `HunkSpan`.
pub(crate) fn parse_hunk_header(line: &str) -> Option<HunkSpan> {
    let inner = line.strip_prefix("@@ ")?;
    let end_marker = inner.find(" @@")?;
    let ranges = &inner[..end_marker];
    let mut parts = ranges.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;

    let (_, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;

    let start_line = new_start.max(1);
    let end_line = if new_count == 0 {
        start_line
    } else {
        start_line + new_count - 1
    };

    Some(HunkSpan {
        start_line,
        end_line,
        added: new_count,
        deleted: old_count,
    })
}

fn parse_range_pair(spec: &str) -> Option<(usize, usize)> {
    if let Some((a, b)) = spec.split_once(',') {
        Some((a.parse().ok()?, b.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}

fn map_hunks_to_symbols(
    full_path: &Path,
    anchor_root: &Path,
    rel: &str,
    info: &FileDiffInfo,
) -> Vec<ChangedSymbolInfo> {
    if info.hunks.is_empty() {
        return Vec::new();
    }
    let Ok(content) = read_cached_text_file(full_path, anchor_root) else {
        return Vec::new();
    };
    let Some((_, decls)) = extract_file_declarations(full_path, &content) else {
        return Vec::new();
    };
    if decls.is_empty() {
        return Vec::new();
    }

    let mut acc: HashMap<(String, usize), ChangedSymbolInfo> = HashMap::new();
    for hunk in &info.hunks {
        // Find all declarations overlapping this hunk; prefer innermost (smallest span).
        let mut overlapping: Vec<&OutlineEntry> = decls
            .iter()
            .filter(|d| d.line <= hunk.end_line && d.end_line >= hunk.start_line)
            .collect();
        if overlapping.is_empty() {
            continue;
        }
        overlapping.sort_by_key(|d| d.end_line.saturating_sub(d.line));
        // If a hunk spans multiple sibling declarations, keep non-container leaves; otherwise innermost.
        let chosen: Vec<&OutlineEntry> = if overlapping.len() == 1 {
            overlapping
        } else {
            let innermost_span = overlapping[0].end_line.saturating_sub(overlapping[0].line);
            overlapping
                .into_iter()
                .filter(|d| {
                    let span = d.end_line.saturating_sub(d.line);
                    !matches!(d.kind.as_str(), "impl" | "mod" | "namespace")
                        || span <= innermost_span
                })
                .take(4)
                .collect()
        };

        for decl in chosen {
            let qualified = match decl.parent.as_deref() {
                Some(p) if !p.is_empty() => format!("{p}::{}", decl.name),
                _ => decl.name.clone(),
            };
            let key = (qualified.clone(), decl.line);
            let entry = acc.entry(key).or_insert_with(|| ChangedSymbolInfo {
                file: rel.to_string(),
                path: full_path.to_path_buf(),
                name: decl.name.clone(),
                qualified_name: qualified,
                kind: decl.kind.clone(),
                line: decl.line,
                end_line: decl.end_line,
                signature: decl.signature.clone(),
                added: 0,
                deleted: 0,
            });
            entry.added += hunk.added;
            entry.deleted += hunk.deleted;
        }
    }

    let mut list: Vec<ChangedSymbolInfo> = acc.into_values().collect();
    list.sort_by_key(|s| s.line);
    list
}

fn is_safe_git_ref(raw: &str) -> bool {
    !raw.is_empty()
        && !raw.starts_with('-')
        && !raw.chars().any(char::is_whitespace)
        && raw.len() <= 128
}
