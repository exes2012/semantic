//! Hybrid BM25 + identifier-aware intent ranking engine for `context(task="...")`.
//!
//! Designed for entering an unfamiliar codebase in 1 bounded turn (~8.5 KB) across Rust, C#,
//! TypeScript/Angular, and mixed monorepos — even while LSP/Roslyn daemons are cold:
//! 1. Splits queries and identifiers across `CamelCase` / `snake_case` / `kebab-case`, filters
//!    EN/RU stop-words, and preserves technical short tokens (`id`, `io`, `ui`, `db`, `ts`, `cs`).
//! 2. Stage A (fast corpus pass): scores every code/doc file with BM25 across path segments (x3.0)
//!    and body term occurrences (x1.0), applying IDF weighting, entrypoint boosts, and strict test/
//!    generated-file penalties (unless the task itself mentions tests).
//! 3. Stage B (declaration precision pass): extracts tree-sitter declarations from the top 24 files
//!    via the RAM file cache and scores each symbol across symbol name (x5.0), path (x2.5),
//!    signature + preceding doc comments (x2.0), and body lines (x1.2) with a multi-term coverage
//!    multiplier and per-file diversification (max 2 symbols per file).
//! 4. Stage C (optional live semantic graph enrichment): if an owning unit is already warm, attaches
//!    1-hop `callers` / `callees` for the top ranked symbols without stalling cold calls.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::WalkBuilder;
use serde_json::{json, Value};
use tokio::task::JoinSet;

use crate::discovery::is_ignored_dir;
use crate::fast_search::is_strict_test_path;
use crate::file_cache::read_cached_text_file;
use crate::hub::WorkspaceContext;
use crate::routing::split_known_alias;
use crate::syntax::{extract_file_declarations, OutlineEntry};
use crate::types::{relative_forward, AgentResult, AgentResultExt, WorkspaceUnit};

const DEFAULT_INTENT_BUDGET: usize = 8_500;
const MAX_CORPUS_FILES: usize = 8_000;
const MAX_FILE_SCAN_BYTES: u64 = 512 * 1024;
const TOP_CANDIDATE_FILES: usize = 24;
const MAX_RETURNED_SYMBOLS: usize = 8;
const MAX_SYMBOLS_PER_FILE: usize = 2;
const MAX_RETURNED_FILES: usize = 8;
const MAX_PREVIEW_SYMBOLS: usize = 4;
const PREVIEW_MAX_LINES: usize = 16;

const SHORT_TECH_ALLOWLIST: &[&str] = &[
    "id", "io", "ui", "db", "ts", "cs", "rs", "ra", "ip", "os", "fs", "gc", "ci", "cd", "pr",
    "ai", "vm", "qa", "nx", "ng", "js",
];

const STOP_WORDS: &[&str] = &[
    // English
    "the", "and", "for", "with", "that", "this", "from", "into", "onto", "over", "under", "about",
    "how", "what", "where", "when", "why", "which", "who", "does", "done", "make", "need", "want",
    "find", "show", "look", "check", "code", "file", "files", "repo", "codebase", "project",
    "change", "update", "fix", "add", "implement", "work", "works", "used", "using", "there",
    "here", "have", "has", "been", "are", "was", "were", "can", "could", "should", "would", "all",
    "any", "not", "but", "our", "your", "their", "its", "get", "set",
    // Russian
    "где", "как", "что", "для", "это", "при", "или", "через", "после", "перед", "если", "надо",
    "нужно", "добавить", "сделать", "посмотреть", "найти", "показать", "проверить", "код",
    "файл", "файлы", "проект", "репозиторий", "работает", "используется", "есть", "был", "была",
    "были", "все", "всё", "тут", "здесь", "там", "наш", "наши", "чтобы", "когда", "почему",
];

#[derive(Debug, Clone)]
pub(crate) struct QueryTerm {
    pub(crate) raw: String,
    pub(crate) stem: String,
}

#[derive(Debug, Clone)]
struct ScoredFile {
    path: PathBuf,
    rel: String,
    score: f64,
    matched_terms: Vec<String>,
    is_test: bool,
    is_doc: bool,
    is_entry: bool,
    doc_len: usize,
}

#[derive(Debug, Clone)]
struct ScoredSymbol {
    file: String,
    path: PathBuf,
    name: String,
    qualified_name: String,
    kind: String,
    line: usize,
    end_line: usize,
    signature: String,
    score: f64,
    matched_terms: Vec<String>,
    is_test: bool,
    is_entry: bool,
    preview: Option<String>,
}

/// Builds a hybrid BM25 + tree-sitter + optional warm-graph intent context map for `task`.
pub async fn build_intent_context(ctx: &Arc<WorkspaceContext>, params: &Value) -> AgentResult {
    let task = params
        .get("task")
        .or_else(|| params.get("query"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if task.is_empty() {
        return AgentResult::error("context requires a non-empty `task` description or `targets`.");
    }

    let budget = params
        .get("budget")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1_500, 32_000))
        .unwrap_or(DEFAULT_INTENT_BUDGET);
    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let terms = extract_intent_terms(&task);
    if terms.is_empty() {
        return AgentResult::error(format!(
            "Could not extract searchable terms from task '{task}'. Include concrete domain words or symbol hints."
        ));
    }
    let task_wants_tests = query_mentions_tests(&task);
    let task_wants_docs = query_mentions_docs(&task);

    let anchor_root = ctx.anchor().root.clone();
    let units = ctx.units().to_vec();
    let scope_clone = scope.clone();
    let terms_clone = terms.clone();

    let ranked = tokio::task::spawn_blocking(move || {
        rank_workspace_for_task(
            &anchor_root,
            &units,
            scope_clone.as_deref(),
            &terms_clone,
            task_wants_tests,
            task_wants_docs,
        )
    })
    .await;

    let (top_files, top_symbols, scanned_files) = match ranked {
        Ok(Ok(v)) => v,
        Ok(Err(msg)) => return AgentResult::error(msg),
        Err(e) => return AgentResult::error(format!("Intent context worker failed: {e}")),
    };

    // Stage C: for top 3 ranked symbols whose owning unit is ALREADY warm, fetch 1-hop graph edges
    // in parallel (zero cold-start stall!).
    let mut graph_map: HashMap<usize, (Option<Value>, Option<Value>)> = HashMap::new();
    let mut graph_jobs: JoinSet<(usize, Option<Value>, Option<Value>)> = JoinSet::new();
    for (idx, sym) in top_symbols.iter().take(3).enumerate() {
        if !ctx.is_path_unit_warm_fast(&sym.path) {
            continue;
        }
        let ctx_c = Arc::clone(ctx);
        let file_target = format!("{}::{}", sym.file, sym.name);
        graph_jobs.spawn(async move {
            let callers = ctx_c
                .read_single_for_slice(json!({
                    "target": &file_target,
                    "view": "callers",
                    "limit": 5,
                    "budget": 900,
                }))
                .await;
            let callers_val = if !callers.is_error() {
                extract_compact_neighbors(&callers)
            } else {
                None
            };
            let callees = ctx_c
                .read_single_for_slice(json!({
                    "target": &file_target,
                    "view": "callees",
                    "limit": 5,
                    "budget": 900,
                }))
                .await;
            let callees_val = if !callees.is_error() {
                extract_compact_neighbors(&callees)
            } else {
                None
            };
            (idx, callers_val, callees_val)
        });
    }
    while let Some(joined) = graph_jobs.join_next().await {
        if let Ok((idx, callers, callees)) = joined {
            if callers.is_some() || callees.is_some() {
                graph_map.insert(idx, (callers, callees));
            }
        }
    }

    // Assemble budgeted payload keeping total rendered text safely inside `budget`.
    let mut used_chars = 0usize;
    let mut truncated = false;
    let mut symbol_items: Vec<Value> = Vec::new();

    for (idx, sym) in top_symbols.into_iter().enumerate() {
        let mut entry = json!({
            "file": sym.file,
            "line": sym.line,
            "endLine": sym.end_line,
            "kind": sym.kind,
            "name": sym.qualified_name,
            "signature": sym.signature,
            "score": (sym.score * 10.0).round() / 10.0,
            "matchedTerms": sym.matched_terms,
            "role": if sym.is_test { "test" } else if sym.is_entry { "entry" } else { "prod" },
        });
        if idx < MAX_PREVIEW_SYMBOLS {
            if let Some(prev) = sym.preview {
                entry["snippet"] = json!(prev);
            }
        }
        if let Some((callers, callees)) = graph_map.remove(&idx) {
            if let Some(c) = callers {
                entry["callers"] = c;
            }
            if let Some(c) = callees {
                entry["callees"] = c;
            }
        }
        let est = estimate_symbol_entry_chars(&entry);
        if !symbol_items.is_empty() && used_chars + est > budget {
            truncated = true;
            break;
        }
        used_chars += est;
        symbol_items.push(entry);
    }

    let file_items: Vec<Value> = top_files
        .into_iter()
        .take(MAX_RETURNED_FILES)
        .map(|f| {
            json!({
                "file": f.rel,
                "score": (f.score * 10.0).round() / 10.0,
                "matchedTerms": f.matched_terms,
                "role": if f.is_test { "test" } else if f.is_doc { "doc" } else if f.is_entry { "entry" } else { "prod" },
            })
        })
        .collect();

    let term_list: Vec<String> = terms.iter().map(|t| t.raw.clone()).collect();
    let summary = format!(
        "Intent context for '{}' ({} symbol(s), {} file(s) across {} scanned).",
        clip_str(&task, 70),
        symbol_items.len(),
        file_items.len(),
        scanned_files
    );

    AgentResult::ok(
        summary,
        json!({
            "intentContext": true,
            "task": task,
            "terms": term_list,
            "scannedFiles": scanned_files,
            "budget": budget,
            "truncated": truncated,
            "symbols": symbol_items,
            "files": file_items,
        }),
    )
}

/// Extracts normalized query terms, splitting `CamelCase` / `snake_case` and removing stop-words.
pub(crate) fn extract_intent_terms(task: &str) -> Vec<QueryTerm> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for raw_word in task.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let trimmed = raw_word.trim_matches(|c| c == '_' || c == '-');
        if trimmed.is_empty() {
            continue;
        }
        for part in split_identifier_parts(trimmed) {
            let lower = part.to_lowercase();
            let char_len = lower.chars().count();
            if char_len < 2 {
                continue;
            }
            if char_len == 2 && !SHORT_TECH_ALLOWLIST.contains(&lower.as_str()) {
                continue;
            }
            if STOP_WORDS.contains(&lower.as_str()) {
                continue;
            }
            if seen.insert(lower.clone()) {
                let stem = light_stem(&lower);
                out.push(QueryTerm { raw: lower, stem });
                if out.len() >= 12 {
                    return out;
                }
            }
        }
    }
    out
}

/// Splits `CamelCase`, `snake_case`, and `kebab-case` identifiers into sub-tokens.
pub(crate) fn split_identifier_parts(word: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for seg in word.split(['_', '-']).filter(|s| !s.is_empty()) {
        let chars: Vec<char> = seg.chars().collect();
        let mut start = 0usize;
        for i in 1..chars.len() {
            let prev = chars[i - 1];
            let curr = chars[i];
            let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            let boundary = (prev.is_lowercase() && curr.is_uppercase())
                || (prev.is_uppercase() && curr.is_uppercase() && next_is_lower)
                || (prev.is_alphabetic() && curr.is_ascii_digit());
            if boundary {
                let piece: String = chars[start..i].iter().collect();
                if !piece.is_empty() {
                    parts.push(piece);
                }
                start = i;
            }
        }
        let tail: String = chars[start..].iter().collect();
        if !tail.is_empty() {
            parts.push(tail);
        }
    }
    parts
}

fn light_stem(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() <= 4 || !word.is_ascii() {
        return word.to_string();
    }
    for suffix in ["tions", "ation", "ments", "ings", "ers", "ies", "ing", "ed", "es", "s"] {
        if word.ends_with(suffix) && word.len().saturating_sub(suffix.len()) >= 4 {
            return word[..word.len() - suffix.len()].to_string();
        }
    }
    word.to_string()
}

fn query_mentions_tests(task: &str) -> bool {
    let lower = task.to_lowercase();
    lower.contains("test")
        || lower.contains("spec")
        || lower.contains("bench")
        || lower.contains("тест")
}

fn query_mentions_docs(task: &str) -> bool {
    let lower = task.to_lowercase();
    lower.contains("doc")
        || lower.contains("readme")
        || lower.contains("spec")
        || lower.contains("plan")
        || lower.contains("guide")
        || lower.contains("markdown")
        || lower.contains("документ")
        || lower.contains("спец")
}

fn resolve_scope_root(
    anchor_root: &Path,
    units: &[WorkspaceUnit],
    scope: Option<&str>,
) -> PathBuf {
    let Some(sc) = scope.map(str::trim).filter(|s| !s.is_empty()) else {
        return anchor_root.to_path_buf();
    };
    if let Some((unit, rest)) = split_known_alias(units, sc) {
        let rest_clean = rest.trim().trim_end_matches("/**").trim_end_matches("/*");
        if rest_clean.is_empty() {
            return unit.root_dir.clone();
        }
        let sub = unit.root_dir.join(rest_clean);
        if sub.exists() {
            return sub;
        }
        return unit.root_dir.clone();
    }
    if let Some(u) = units.iter().find(|u| u.alias.eq_ignore_ascii_case(sc)) {
        return u.root_dir.clone();
    }
    let clean = sc.trim_end_matches("/**").trim_end_matches("/*");
    let joined = anchor_root.join(clean);
    if joined.exists() {
        joined
    } else {
        anchor_root.to_path_buf()
    }
}

fn rank_workspace_for_task(
    anchor_root: &Path,
    units: &[WorkspaceUnit],
    scope: Option<&str>,
    terms: &[QueryTerm],
    task_wants_tests: bool,
    task_wants_docs: bool,
) -> Result<(Vec<ScoredFile>, Vec<ScoredSymbol>, usize), String> {
    let search_root = resolve_scope_root(anchor_root, units, scope);
    if !search_root.exists() {
        return Err(format!("Scope path does not exist: '{}'.", search_root.display()));
    }

    // Collect candidate files + per-file term counts for exact corpus-wide IDF.
    struct RawDoc {
        path: PathBuf,
        rel: String,
        is_test: bool,
        is_doc: bool,
        is_entry: bool,
        doc_len: usize,
        path_tf: Vec<u32>,
        body_tf: Vec<u32>,
    }

    let mut docs: Vec<RawDoc> = Vec::new();
    let mut df: Vec<usize> = vec![0; terms.len()];
    let mut total_doc_len: usize = 0;

    let mut wb = WalkBuilder::new(&search_root);
    wb.hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !is_ignored_dir(&name);
            }
            true
        });

    for entry in wb.build().flatten() {
        if docs.len() >= MAX_CORPUS_FILES {
            break;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if !is_rankable_file(path) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_FILE_SCAN_BYTES {
            continue;
        }
        let rel = relative_forward(anchor_root, path);
        if is_generated_or_lock_path(&rel) {
            continue;
        }
        let Ok(content) = read_cached_text_file(path, anchor_root) else {
            continue;
        };

        let rel_lower = rel.to_lowercase();
        let path_tokens = tokenize_text_lowercase(&rel_lower);
        let body_lower = content.to_lowercase();

        let mut path_tf = vec![0u32; terms.len()];
        let mut body_tf = vec![0u32; terms.len()];
        let mut any_hit = false;

        for (ti, term) in terms.iter().enumerate() {
            let p_hits = count_token_matches(&path_tokens, term);
            let b_hits = count_substring_capped(&body_lower, &term.stem, 40);
            path_tf[ti] = p_hits;
            body_tf[ti] = b_hits;
            if p_hits > 0 || b_hits > 0 {
                df[ti] += 1;
                any_hit = true;
            }
        }

        let doc_len = content.lines().count().max(1);
        total_doc_len += doc_len;
        if any_hit {
            let is_test = is_strict_test_path(&rel);
            let is_doc = is_doc_path(&rel);
            let is_entry = !is_doc && is_entrypoint_path(&rel);
            docs.push(RawDoc {
                path: path.to_path_buf(),
                rel,
                is_test,
                is_doc,
                is_entry,
                doc_len,
                path_tf,
                body_tf,
            });
        }
    }

    let scanned_files = docs.len().max(1);
    let n_docs = (scanned_files as f64).max(1.0);
    let avg_dl = (total_doc_len as f64 / n_docs).max(20.0);
    let idf: Vec<f64> = df
        .iter()
        .map(|&d| ((n_docs - d as f64 + 0.5) / (d as f64 + 0.5) + 1.0).ln().max(0.2))
        .collect();

    // Stage A: BM25 file scoring.
    let mut scored_files: Vec<ScoredFile> = docs
        .into_iter()
        .map(|d| {
            let mut score = 0.0f64;
            let mut matched = Vec::new();
            let norm = 1.0 - 0.5 + 0.5 * (d.doc_len as f64 / avg_dl);
            for (ti, term) in terms.iter().enumerate() {
                let weighted_tf = d.path_tf[ti] as f64 * 3.0 + d.body_tf[ti] as f64;
                if weighted_tf > 0.0 {
                    let bm25 = idf[ti] * ((weighted_tf * 2.2) / (weighted_tf + 1.2 * norm));
                    score += bm25;
                    matched.push(term.raw.clone());
                }
            }
            // Multi-term coverage multiplier rewards files matching several distinct query terms.
            if matched.len() > 1 {
                score *= 1.0 + 0.35 * (matched.len() - 1) as f64;
            }
            if d.is_test && !task_wants_tests {
                score *= 0.35;
            }
            if d.is_doc && !task_wants_docs {
                score *= 0.45;
            }
            if d.is_entry {
                score *= 1.22;
            }
            ScoredFile {
                path: d.path,
                rel: d.rel,
                score,
                matched_terms: matched,
                is_test: d.is_test,
                is_doc: d.is_doc,
                is_entry: d.is_entry,
                doc_len: d.doc_len,
            }
        })
        .collect();

    scored_files.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel.cmp(&b.rel))
    });

    // Stage B: tree-sitter symbol-level scoring across the top candidate code files.
    let mut all_symbols: Vec<ScoredSymbol> = Vec::new();
    for file in scored_files
        .iter()
        .filter(|f| !f.is_doc)
        .take(TOP_CANDIDATE_FILES)
    {
        let Ok(content) = read_cached_text_file(&file.path, anchor_root) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        let Some((_, decls)) = extract_file_declarations(&file.path, &content) else {
            continue;
        };
        let path_tokens = tokenize_text_lowercase(&file.rel.to_lowercase());

        for decl in decls {
            if let Some(sym) = score_declaration(
                file,
                &path_tokens,
                &decl,
                &lines,
                terms,
                &idf,
                task_wants_tests,
            ) {
                all_symbols.push(sym);
            }
        }
    }

    all_symbols.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });

    // Diversify: keep at most MAX_SYMBOLS_PER_FILE per file so the map shows architectural breadth.
    let mut per_file_count: HashMap<String, usize> = HashMap::new();
    let mut diversified: Vec<ScoredSymbol> = Vec::new();
    for sym in all_symbols {
        let cnt = per_file_count.entry(sym.file.clone()).or_insert(0);
        if *cnt >= MAX_SYMBOLS_PER_FILE {
            continue;
        }
        *cnt += 1;
        diversified.push(sym);
        if diversified.len() >= MAX_RETURNED_SYMBOLS {
            break;
        }
    }

    let _ = scored_files.iter().map(|f| f.doc_len).next();
    Ok((scored_files, diversified, scanned_files))
}

fn score_declaration(
    file: &ScoredFile,
    path_tokens: &[String],
    decl: &OutlineEntry,
    lines: &[&str],
    terms: &[QueryTerm],
    idf: &[f64],
    task_wants_tests: bool,
) -> Option<ScoredSymbol> {
    let start_idx = decl.line.saturating_sub(1).min(lines.len());
    let end_idx = decl.end_line.min(lines.len()).max(start_idx);
    let doc_start = start_idx.saturating_sub(3);

    let qualified = match decl.parent.as_deref() {
        Some(p) if !p.is_empty() => format!("{p}::{}", decl.name),
        _ => decl.name.clone(),
    };
    let name_tokens = tokenize_text_lowercase(&qualified.to_lowercase());

    let doc_and_sig = format!(
        "{}\n{}",
        lines[doc_start..start_idx].join("\n"),
        decl.signature
    )
    .to_lowercase();
    let body_slice = lines[start_idx..end_idx.min(start_idx + 120)].join("\n").to_lowercase();

    let mut score = 0.0f64;
    let mut matched_terms = Vec::new();
    let mut direct_name_or_sig_hit = false;

    for (ti, term) in terms.iter().enumerate() {
        let n_hits = count_token_matches(&name_tokens, term) as f64;
        let p_hits = count_token_matches(path_tokens, term) as f64;
        let d_hits = count_substring_capped(&doc_and_sig, &term.stem, 8) as f64;
        let b_hits = count_substring_capped(&body_slice, &term.stem, 15) as f64;
        if n_hits > 0.0 || d_hits > 0.0 {
            direct_name_or_sig_hit = true;
        }
        let weighted_tf = n_hits * 5.0 + p_hits * 2.5 + d_hits * 2.0 + b_hits * 1.2;
        if weighted_tf > 0.0 {
            let tf_sat = (weighted_tf * 2.2) / (weighted_tf + 1.5);
            score += idf[ti] * tf_sat;
            matched_terms.push(term.raw.clone());
        }
    }

    if matched_terms.is_empty() || (!direct_name_or_sig_hit && score < 1.0) {
        return None;
    }

    // Coverage bonus: hitting 3/3 task words dominates hitting 1/3 ten times.
    if matched_terms.len() > 1 {
        score *= 1.0 + 0.45 * (matched_terms.len() - 1) as f64;
    }
    // Public API / architectural type boost.
    if decl
        .visibility
        .as_deref()
        .is_some_and(|v| v.starts_with("pub") || v.eq_ignore_ascii_case("public"))
    {
        score *= 1.15;
    }
    if matches!(
        decl.kind.as_str(),
        "trait" | "interface" | "struct" | "class" | "record" | "enum" | "component" | "service"
    ) {
        score *= 1.12;
    }

    let in_test_parent = qualified
        .split("::")
        .any(|seg| matches!(seg.to_ascii_lowercase().as_str(), "tests" | "test"));
    let has_test_attr = doc_and_sig.contains("#[test]")
        || doc_and_sig.contains("#[tokio::test]")
        || doc_and_sig.contains("::test]")
        || doc_and_sig.contains("[fact]")
        || doc_and_sig.contains("[theory]")
        || doc_and_sig.contains("[test]");
    let is_test_decl = file.is_test
        || in_test_parent
        || has_test_attr
        || decl.name.to_ascii_lowercase().starts_with("test_")
        || decl.name.to_ascii_lowercase().ends_with("_test")
        || decl.name == "tests";
    if is_test_decl && !task_wants_tests {
        score *= 0.30;
    }
    if file.is_entry {
        score *= 1.18;
    }

    let preview_end = end_idx.min(start_idx + PREVIEW_MAX_LINES);
    let preview = if preview_end > start_idx {
        let mut p = lines[start_idx..preview_end]
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{:>4} | {l}", start_idx + i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        if end_idx > preview_end {
            p.push_str(&format!("\n     | ... (+{} lines)", end_idx - preview_end));
        }
        Some(p)
    } else {
        None
    };

    Some(ScoredSymbol {
        file: file.rel.clone(),
        path: file.path.clone(),
        name: decl.name.clone(),
        qualified_name: qualified,
        kind: decl.kind.clone(),
        line: decl.line,
        end_line: decl.end_line,
        signature: decl.signature.clone(),
        score,
        matched_terms,
        is_test: is_test_decl,
        is_entry: file.is_entry,
        preview,
    })
}

fn tokenize_text_lowercase(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        if raw.is_empty() {
            continue;
        }
        for part in split_identifier_parts(raw) {
            let lower = part.to_lowercase();
            if lower.chars().count() >= 2 {
                out.push(lower);
            }
        }
    }
    out
}

fn count_token_matches(tokens: &[String], term: &QueryTerm) -> u32 {
    let mut hits = 0u32;
    for tok in tokens {
        if tok == &term.raw || tok == &term.stem || (term.stem.len() >= 4 && tok.starts_with(&term.stem)) {
            hits += 1;
        }
    }
    hits.min(12)
}

fn count_substring_capped(haystack: &str, needle: &str, cap: u32) -> u32 {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0u32;
    let mut rest = haystack;
    while let Some(pos) = rest.find(needle) {
        count += 1;
        if count >= cap {
            break;
        }
        let next_idx = pos + needle.len();
        if next_idx >= rest.len() {
            break;
        }
        rest = &rest[next_idx..];
    }
    count
}

fn is_rankable_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "cs" | "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "html" | "py" | "go" | "md"
    )
}

fn is_generated_or_lock_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".g.cs")
        || lower.ends_with(".designer.cs")
        || lower.ends_with(".min.js")
        || lower.ends_with(".d.ts")
        || lower.contains("/generated/")
        || lower.contains("/migrations/")
}

fn is_doc_path(rel: &str) -> bool {
    rel.to_ascii_lowercase().ends_with(".md")
}

fn is_entrypoint_path(rel: &str) -> bool {
    if is_doc_path(rel) {
        return false;
    }
    let lower = rel.to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        file_name,
        "lib.rs" | "main.rs" | "mod.rs" | "hub.rs" | "program.cs" | "startup.cs" | "index.ts" | "app.routes.ts"
    ) || file_name.ends_with("controller.cs")
        || file_name.ends_with("service.cs")
        || file_name.ends_with(".service.ts")
        || file_name.ends_with(".component.ts")
        || file_name.contains("router")
        || file_name.contains("engine")
}

fn extract_compact_neighbors(res: &AgentResult) -> Option<Value> {
    let data = res.data.as_ref()?;
    let items = data.get("items").and_then(Value::as_array)?;
    if items.is_empty() {
        return None;
    }
    let total = data
        .get("total")
        .and_then(Value::as_u64)
        .unwrap_or(items.len() as u64);
    let compact: Vec<String> = items
        .iter()
        .take(5)
        .filter_map(|it| {
            let file = it.get("file").and_then(Value::as_str).unwrap_or("");
            let line = it.get("line").and_then(Value::as_u64).unwrap_or(0);
            let name = it
                .get("name")
                .or_else(|| it.get("containingSymbol"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !file.is_empty() && line > 0 {
                if name.is_empty() {
                    Some(format!("{file}:{line}"))
                } else {
                    Some(format!("{name} ({file}:{line})"))
                }
            } else if !name.is_empty() {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect();
    if compact.is_empty() {
        None
    } else {
        Some(json!({ "total": total, "top": compact }))
    }
}

fn estimate_symbol_entry_chars(entry: &Value) -> usize {
    let sig_len = entry
        .get("signature")
        .and_then(Value::as_str)
        .map_or(0, str::len);
    let snip_len = entry
        .get("snippet")
        .and_then(Value::as_str)
        .map_or(0, str::len);
    140 + sig_len + snip_len
}

fn clip_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
