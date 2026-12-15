use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex};

use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, SearcherBuilder};
use ignore::WalkBuilder;
use serde_json::{json, Value};

use crate::discovery::{glob_matches, is_ignored_dir};
use crate::routing::split_known_alias;
use crate::types::{
    lexical_normalize, relative_forward, strip_prefix_ci_path, AgentResult, AgentResultExt,
    WorkspaceUnit,
};

const MAX_COLLECTED_HITS: usize = 5000;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const CLIP_LEN: usize = 240;

#[derive(Debug, Clone)]
struct TextHit {
    file: String,
    line: usize,
    text: String,
    score: i32,
    context_before: Vec<String>,
    context_after: Vec<String>,
}

/// Executes compiler-free parallel text, regex, or file search at ripgrep speed.
pub fn run_fast_search(
    anchor_root: &Path,
    units: &[WorkspaceUnit],
    params: &Value,
) -> AgentResult {
    let query = params
        .get("query")
        .or_else(|| params.get("target"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("text")
        .to_ascii_lowercase();

    if query.is_empty() && kind != "file" {
        return AgentResult::error("query is required.");
    }

    let offset = params
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let limit = (params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30) as usize)
        .clamp(1, 2000);

    let scope = params
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let args = params.get("arguments").filter(|v| v.is_object());

    let (search_root, scope_path_filter) = resolve_search_scope(anchor_root, units, scope);
    if !search_root.exists() {
        return AgentResult::error(format!(
            "Search scope directory does not exist: {}",
            search_root.display()
        ));
    }

    let arg_path_filter = args
        .and_then(|a| a.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let path_filter = arg_path_filter.or(scope_path_filter);

    let extensions: HashSet<String> = args
        .and_then(|a| a.get("extensions"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|ext| {
                    let e = ext.trim().to_ascii_lowercase();
                    if e.starts_with('.') {
                        e
                    } else {
                        format!(".{e}")
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let exclude_tests = args
        .and_then(|a| a.get("excludeTests"))
        .or_else(|| params.get("excludeTests"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if kind == "file" {
        return run_file_search(
            anchor_root,
            &search_root,
            query,
            path_filter.as_deref(),
            &extensions,
            exclude_tests,
            (offset, limit),
        );
    }

    let is_regex = kind == "regex";
    let ignore_case = args
        .and_then(|a| a.get("ignoreCase"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let whole_word = args
        .and_then(|a| a.get("wholeWord"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_per_file = args
        .and_then(|a| a.get("maxPerFile"))
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 1000))
        .unwrap_or(100);
    let include_context = params
        .get("include")
        .or_else(|| args.and_then(|a| a.get("include")))
        .and_then(Value::as_str)
        .is_some_and(|s| s.to_ascii_lowercase().contains("context"));
    let context_lines = args
        .and_then(|a| a.get("contextLines"))
        .or_else(|| params.get("contextLines"))
        .and_then(Value::as_u64)
        .map(|v| (v as usize).min(5))
        .unwrap_or(if include_context { 2 } else { 0 });

    let mut matcher_builder = RegexMatcherBuilder::new();
    matcher_builder
        .fixed_strings(!is_regex)
        .case_insensitive(ignore_case)
        .word(whole_word);

    let matcher = match matcher_builder.build(query) {
        Ok(m) => Arc::new(m),
        Err(e) => return AgentResult::error(format!("Invalid search pattern: {e}")),
    };

    let unit_roots: Vec<PathBuf> = units.iter().map(|u| u.root_dir.clone()).collect();
    let hits: Arc<Mutex<Vec<TextHit>>> = Arc::new(Mutex::new(Vec::new()));
    let files_searched = Arc::new(AtomicUsize::new(0));
    let query_lower = query.to_ascii_lowercase();

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(4);

    let walker = build_walker(&search_root, threads);
    let anchor_owned = anchor_root.to_path_buf();
    let search_root_owned = search_root.clone();
    let path_filter_arc = Arc::new(path_filter);
    let extensions_arc = Arc::new(extensions);
    let unit_roots_arc = Arc::new(unit_roots);

    struct ThreadHitCollector {
        local: Vec<TextHit>,
        shared: Arc<Mutex<Vec<TextHit>>>,
    }
    impl Drop for ThreadHitCollector {
        fn drop(&mut self) {
            if self.local.is_empty() {
                return;
            }
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.append(&mut self.local);
        }
    }

    walker.build_parallel().run(|| {
        let matcher = Arc::clone(&matcher);
        let mut collector = ThreadHitCollector {
            local: Vec::new(),
            shared: Arc::clone(&hits),
        };
        let files_searched = Arc::clone(&files_searched);
        let anchor = anchor_owned.clone();
        let sroot = search_root_owned.clone();
        let path_filter = Arc::clone(&path_filter_arc);
        let extensions = Arc::clone(&extensions_arc);
        let unit_roots = Arc::clone(&unit_roots_arc);
        let query_lower = query_lower.clone();

        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .line_number(true)
            .build();

        Box::new(move |entry_res| {
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => return ignore::WalkState::Continue,
            };
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                return ignore::WalkState::Continue;
            }
            let path = entry.path();
            if !accepts_extension(path, &extensions) {
                return ignore::WalkState::Continue;
            }
            let rel_anchor = relative_forward(&anchor, path);
            if exclude_tests && is_strict_test_path(&rel_anchor) {
                return ignore::WalkState::Continue;
            }
            if let Some(ref pf) = *path_filter {
                let rel_scope = relative_forward(&sroot, path);
                let unit_rel = deepest_unit_rel(&unit_roots, path);
                let matches_path = glob_matches(pf, &rel_anchor)
                    || glob_matches(pf, &rel_scope)
                    || unit_rel
                        .as_deref()
                        .map(|ur| glob_matches(pf, ur))
                        .unwrap_or(false);
                if !matches_path {
                    return ignore::WalkState::Continue;
                }
            }

            files_searched.fetch_add(1, AtomicOrdering::Relaxed);

            let mut file_matches: Vec<(usize, String)> = Vec::new();
            let _ = searcher.search_path(
                &*matcher,
                path,
                UTF8(|lnum, line| {
                    file_matches.push((
                        lnum as usize,
                        line.trim_end_matches(&['\r', '\n'][..]).to_string(),
                    ));
                    Ok(file_matches.len() < 2000)
                }),
            );

            if file_matches.is_empty() {
                return ignore::WalkState::Continue;
            }

            let is_rs = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("rs"));
            let file_text_cache: Option<String> = if context_lines > 0 || (exclude_tests && is_rs) {
                std::fs::read_to_string(path).ok()
            } else {
                None
            };

            if exclude_tests && is_rs {
                if let Some(ref text) = file_text_cache {
                    let test_ranges = rust_backend::reads::rust_cfg_test_ranges(text);
                    if !test_ranges.is_empty() {
                        file_matches.retain(|(lnum, _)| {
                            !test_ranges.iter().any(|&(s, e)| *lnum >= s && *lnum <= e)
                        });
                    }
                }
                if file_matches.is_empty() {
                    return ignore::WalkState::Continue;
                }
            }

            let all_lines: Option<Vec<String>> = if context_lines > 0 {
                file_text_cache
                    .as_deref()
                    .map(|s| s.lines().map(ToOwned::to_owned).collect())
            } else {
                None
            };

            let is_test = is_test_path(&rel_anchor);
            let is_gen = is_generated_path(&rel_anchor);

            // Apply deterministic per-file ranking & cap inside each worker before merging!
            let mut file_hits = Vec::with_capacity(file_matches.len());
            for (line_num, raw_line) in file_matches {
                let trimmed = raw_line.trim();
                let mut score = if !is_regex {
                    score_literal_hit(trimmed, &query_lower, ignore_case)
                } else {
                    15
                };
                if !is_test {
                    score += 20;
                }
                if is_gen {
                    score -= 10;
                }

                let (before, after) = if let Some(ref lines) = all_lines {
                    let idx = line_num.saturating_sub(1);
                    let b_start = idx.saturating_sub(context_lines);
                    let a_end = (idx + 1 + context_lines).min(lines.len());
                    (
                        lines[b_start..idx].to_vec(),
                        if idx + 1 < lines.len() {
                            lines[idx + 1..a_end].to_vec()
                        } else {
                            Vec::new()
                        },
                    )
                } else {
                    (Vec::new(), Vec::new())
                };

                file_hits.push(TextHit {
                    file: rel_anchor.clone(),
                    line: line_num,
                    text: clip_line(trimmed),
                    score,
                    context_before: before,
                    context_after: after,
                });
            }

            file_hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.line.cmp(&b.line)));
            file_hits.truncate(max_per_file);
            collector.local.extend(file_hits);

            ignore::WalkState::Continue
        })
    });

    let searched_count = files_searched.load(AtomicOrdering::Relaxed);

    let mut ranked = match Arc::try_unwrap(hits) {
        Ok(m) => m.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    };

    // Sort deterministically across ALL workers BEFORE capping at MAX_COLLECTED_HITS so
    // `total` and returned items are 100% deterministic across repeated runs!
    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| cmp_ascii_ci(&a.file, &b.file))
            .then_with(|| a.line.cmp(&b.line))
    });

    let raw_total = ranked.len();
    // Auto-fallback: when `kind="text"` with `|` alternation returns 0 literal hits (a very common
    // agent mistake when intending regex OR), retry once as `kind="regex"` and mark clearly.
    if !is_regex && raw_total == 0 && query.contains('|') {
        let mut regex_probe = RegexMatcherBuilder::new();
        regex_probe
            .fixed_strings(false)
            .case_insensitive(ignore_case)
            .word(whole_word);
        if regex_probe.build(query).is_ok() {
            let mut regex_params = params.clone();
            if let Some(map) = regex_params.as_object_mut() {
                map.insert("kind".to_string(), json!("regex"));
            }
            let mut fallback = run_fast_search(anchor_root, units, &regex_params);
            let fb_total = fallback
                .data
                .as_ref()
                .and_then(|d| d.get("total"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if !fallback.is_error() && fb_total > 0 {
                if let Some(Value::Object(ref mut map)) = fallback.data {
                    map.insert("regexFallback".to_string(), json!(true));
                }
                fallback.summary = format!(
                    "{} (kind=\"text\" found 0 literal hits; auto-retried as kind=\"regex\" due to '|').",
                    fallback.summary.trim_end_matches('.')
                );
                return fallback;
            }
        }
    }
    let dropped = raw_total.saturating_sub(MAX_COLLECTED_HITS);
    if dropped > 0 {
        ranked.truncate(MAX_COLLECTED_HITS);
    }

    let total = raw_total;
    let start = offset.min(ranked.len());
    let end = (start + limit).min(ranked.len());
    let page_slice = &ranked[start..end];
    let truncated = end < ranked.len() || dropped > 0;

    let items: Vec<Value> = page_slice
        .iter()
        .map(|h| {
            let mut obj = serde_json::Map::new();
            obj.insert("file".to_string(), json!(h.file));
            obj.insert("line".to_string(), json!(h.line));
            obj.insert("text".to_string(), json!(h.text));
            if !h.context_before.is_empty() {
                obj.insert("contextBefore".to_string(), json!(h.context_before));
            }
            if !h.context_after.is_empty() {
                obj.insert("contextAfter".to_string(), json!(h.context_after));
            }
            Value::Object(obj)
        })
        .collect();

    let mut data = serde_json::Map::new();
    data.insert("items".to_string(), Value::Array(items));
    data.insert("returned".to_string(), json!(page_slice.len()));
    data.insert("total".to_string(), json!(total));
    data.insert("truncated".to_string(), json!(truncated));
    if end < ranked.len() {
        data.insert("nextOffset".to_string(), json!(end));
    }
    if dropped > 0 {
        data.insert("droppedHits".to_string(), json!(dropped));
    }
    data.insert("filesSearched".to_string(), json!(searched_count));

    let more_note = if end < ranked.len() {
        format!("; next offset {end}")
    } else {
        String::new()
    };
    let summary = format!(
        "{} of {} match(es); {} file(s) searched{more_note}.",
        page_slice.len(),
        total,
        searched_count
    );

    AgentResult::ok(summary, Value::Object(data))
}

fn run_file_search(
    anchor_root: &Path,
    search_root: &Path,
    query: &str,
    path_filter: Option<&str>,
    extensions: &HashSet<String>,
    exclude_tests: bool,
    (offset, limit): (usize, usize),
) -> AgentResult {
    let query_lower = query.to_ascii_lowercase();
    let has_glob = query.contains('*') || query.contains('?');
    let matched: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4);
    let walker = build_walker(search_root, threads);
    let anchor_owned = anchor_root.to_path_buf();
    let sroot_owned = search_root.to_path_buf();
    let pf_owned = path_filter.map(ToOwned::to_owned);
    let ext_arc = Arc::new(extensions.clone());

    walker.build_parallel().run(|| {
        let matched = Arc::clone(&matched);
        let anchor = anchor_owned.clone();
        let sroot = sroot_owned.clone();
        let pf = pf_owned.clone();
        let exts = Arc::clone(&ext_arc);
        let q = query.to_string();
        let ql = query_lower.clone();

        Box::new(move |entry_res| {
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => return ignore::WalkState::Continue,
            };
            if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                return ignore::WalkState::Continue;
            }
            let path = entry.path();
            if !accepts_extension(path, &exts) {
                return ignore::WalkState::Continue;
            }
            let rel = relative_forward(&anchor, path);
            if exclude_tests && is_strict_test_path(&rel) {
                return ignore::WalkState::Continue;
            }
            if let Some(ref filter) = pf {
                let rel_s = relative_forward(&sroot, path);
                if !glob_matches(filter, &rel) && !glob_matches(filter, &rel_s) {
                    return ignore::WalkState::Continue;
                }
            }
            let matches_query = if ql.is_empty() {
                true
            } else if has_glob {
                glob_matches(&q, &rel)
            } else {
                rel.to_ascii_lowercase().contains(&ql)
            };
            if matches_query {
                matched.lock().unwrap_or_else(|e| e.into_inner()).push(rel);
            }
            ignore::WalkState::Continue
        })
    });

    let mut files = match Arc::try_unwrap(matched) {
        Ok(m) => m.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).clone(),
    };
    files.sort_by(|a, b| cmp_ascii_ci(a, b));
    files.dedup();

    let total = files.len();
    let start = offset.min(total);
    let end = (start + limit).min(total);
    let slice = &files[start..end];
    let truncated = end < total;

    let mut data = serde_json::Map::new();
    data.insert("items".to_string(), json!(slice));
    data.insert("returned".to_string(), json!(slice.len()));
    data.insert("total".to_string(), json!(total));
    data.insert("truncated".to_string(), json!(truncated));
    if truncated {
        data.insert("nextOffset".to_string(), json!(end));
    }

    AgentResult::ok(
        format!("Found {} of {} file(s).", slice.len(), total),
        Value::Object(data),
    )
}

fn build_walker(root: &Path, threads: usize) -> WalkBuilder {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .max_filesize(Some(MAX_FILE_BYTES))
        .threads(threads)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                let name = entry.file_name().to_string_lossy();
                return !is_ignored_dir(&name);
            }
            true
        });
    wb
}

fn resolve_search_scope(
    anchor_root: &Path,
    units: &[WorkspaceUnit],
    scope: Option<&str>,
) -> (PathBuf, Option<String>) {
    let Some(scope) = scope else {
        return (anchor_root.to_path_buf(), None);
    };

    if let Some((unit, rest)) = split_known_alias(units, scope) {
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            return (unit.root_dir.clone(), None);
        }
        let candidate = unit.root_dir.join(trimmed.replace('\\', "/"));
        if candidate.is_dir() {
            return (candidate, None);
        }
        return (unit.root_dir.clone(), Some(trimmed.to_string()));
    }

    if let Some(unit) = units.iter().find(|u| u.alias.eq_ignore_ascii_case(scope)) {
        return (unit.root_dir.clone(), None);
    }

    let p = Path::new(scope);
    let candidate = if p.is_absolute() {
        lexical_normalize(p)
    } else {
        lexical_normalize(&anchor_root.join(scope.replace('\\', "/")))
    };
    if candidate.is_dir() {
        return (candidate, None);
    }

    (anchor_root.to_path_buf(), Some(scope.to_string()))
}

fn accepts_extension(path: &Path, explicit: &HashSet<String>) -> bool {
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default();
    if !explicit.is_empty() {
        return explicit.contains(&ext);
    }
    !matches!(
        ext.as_str(),
        ".exe"
            | ".dll"
            | ".pdb"
            | ".lib"
            | ".obj"
            | ".o"
            | ".rlib"
            | ".rmeta"
            | ".so"
            | ".dylib"
            | ".pyd"
            | ".pyc"
            | ".pyo"
            | ".whl"
            | ".egg"
            | ".png"
            | ".jpg"
            | ".jpeg"
            | ".gif"
            | ".ico"
            | ".webp"
            | ".pdf"
            | ".zip"
            | ".tar"
            | ".gz"
            | ".7z"
            | ".msi"
            | ".woff"
            | ".woff2"
            | ".ttf"
            | ".otf"
            | ".db"
            | ".sqlite"
            | ".bin"
            | ".dwg"
            | ".rvt"
            | ".rfa"
            | ".mkv"
            | ".mp4"
            | ".avi"
            | ".mov"
            | ".mp3"
            | ".wav"
            | ".flac"
            | ".parquet"
            | ".onnx"
            | ".pt"
            | ".pth"
            | ".safetensors"
    )
}

fn deepest_unit_rel(unit_roots: &[PathBuf], path: &Path) -> Option<String> {
    unit_roots
        .iter()
        .filter_map(|r| {
            strip_prefix_ci_path(r, path).map(|rel| (r.as_os_str().len(), rel))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, rel)| rel.to_string_lossy().replace('\\', "/"))
}

fn is_test_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.starts_with("test")
        || lower.contains("/test")
        || lower.ends_with("_test.rs")
        || lower.ends_with("tests.cs")
}

/// Strict test-file classifier used by `arguments.excludeTests: true` so production files like
/// `src/attestation.rs` or `src/contest.rs` are never mistakenly excluded.
pub fn is_strict_test_path(rel: &str) -> bool {
    let norm = rel.replace('\\', "/").to_ascii_lowercase();
    let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if segments.iter().any(|&seg| {
        matches!(seg, "tests" | "test" | "__tests__")
            || seg.ends_with(".tests")
            || seg.ends_with(".test")
    }) {
        return true;
    }
    let file_name = segments.last().copied().unwrap_or("");
    matches!(file_name, "tests.rs" | "test.rs")
        || file_name.ends_with("_test.rs")
        || file_name.ends_with("_tests.rs")
        || file_name.ends_with("tests.cs")
        || file_name.ends_with("test.cs")
        || file_name.ends_with(".test.ts")
        || file_name.ends_with(".spec.ts")
}

fn is_generated_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.contains("/obj/") || lower.ends_with(".g.cs") || lower.ends_with(".designer.cs")
}

fn score_literal_hit(line: &str, query_lower: &str, ignore_case: bool) -> i32 {
    let haystack = if ignore_case {
        line.to_ascii_lowercase()
    } else {
        line.to_string()
    };
    let Some(idx) = haystack.find(query_lower) else {
        return 10;
    };
    let end = idx + query_lower.len();
    let bytes = haystack.as_bytes();
    let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
    let right_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
    if left_ok && right_ok {
        30
    } else {
        10
    }
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn clip_line(s: &str) -> String {
    if s.chars().count() <= CLIP_LEN {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(CLIP_LEN).collect();
        out.push('…');
        out
    }
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase())
}
