//! Unified on-disk build/test log store with structural table-of-contents extraction,
//! bounded line-range reading, and keyword/regex querying.
//!
//! Stores logs in `%LOCALAPPDATA%\semantic\artifacts\<id>.log` (the exact same
//! folder used by C# `WorkspaceHost.StoreArtifact`) so all three backends (C# daemon,
//! detached `--rust-daemon`, and in-process TS/hub) share one durable handle space:
//! `artifact://build/<id>` (also accepted via short alias `build-log:<id>`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::AgentResult;

const MIN_ARTIFACT_KEEP_SECS: u64 = 48 * 3600;
const MAX_ARTIFACT_AGE_SECS: u64 = 14 * 24 * 3600;
const MAX_ARTIFACT_DIR_BYTES: u64 = 512 * 1024 * 1024;
const MAX_YOUNG_ARTIFACT_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_TOC_ENTRIES: usize = 20;
const DEFAULT_LOG_READ_BUDGET: usize = 8_500;
const MAX_LOG_READ_BUDGET: usize = 32_000;
const MAX_LOG_FILE_BYTES: u64 = 16 * 1024 * 1024;
const CLIP_LINE_CHARS: usize = 260;

static LOG_SEQ: AtomicU64 = AtomicU64::new(1);

/// One structural landmark inside a stored build/test log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LogTocEntry {
    pub line: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    pub kind: String,
    pub label: String,
}

/// Metadata returned when a full build/test log is persisted.
#[derive(Debug, Clone)]
pub struct StoredBuildLog {
    pub id: String,
    pub handle: String,
    pub path: PathBuf,
    pub total_lines: usize,
    pub toc: Vec<LogTocEntry>,
}

/// Parsed `artifact://build/<id>` or `build-log:<id>` target with optional `:start[-end]` slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLogTarget {
    pub id: String,
    pub handle: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

/// Resolves the shared artifacts directory (`SEMANTIC_ARTIFACTS_DIR` overrides for tests).
pub fn artifacts_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("SEMANTIC_ARTIFACTS_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let trimmed = local.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("semantic").join("artifacts");
            }
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("semantic").join("artifacts");
        }
    }
    std::env::temp_dir().join("semantic").join("artifacts")
}

/// Parses `artifact://build/<id>[:L1[-L2]]` or `build-log:<id>[:L1[-L2]]`.
pub fn parse_build_log_target(raw: &str) -> Option<ParsedLogTarget> {
    let trimmed = raw.trim();
    let rest = strip_prefix_ci(trimmed, "artifact://build/")
        .or_else(|| strip_prefix_ci(trimmed, "build-log:"))?;

    let (id_part, range_part) = match rest.split_once(':') {
        Some((id, range)) => (id.trim(), Some(range.trim())),
        None => (rest.trim(), None),
    };
    if !is_valid_log_id(id_part) {
        return None;
    }

    let (start_line, end_line) = match range_part {
        Some(r) if !r.is_empty() => parse_line_range_spec(r)?,
        _ => (None, None),
    };

    Some(ParsedLogTarget {
        id: id_part.to_string(),
        handle: format!("artifact://build/{id_part}"),
        start_line,
        end_line,
    })
}

/// Resolves a validated build-log ID to its `.log` file path on disk.
pub fn resolve_build_log_path(id: &str) -> Option<PathBuf> {
    if !is_valid_log_id(id) {
        return None;
    }
    Some(artifacts_dir().join(format!("{id}.log")))
}

/// Persists full build/test output to the shared artifacts folder and extracts its TOC.
pub fn store_build_log(content: &str) -> Option<StoredBuildLog> {
    let dir = artifacts_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("[build-log] failed to create artifacts dir '{}': {e}", dir.display());
        return None;
    }
    prune_old_logs(&dir);

    let id = next_log_id();
    let path = dir.join(format!("{id}.log"));
    if let Err(e) = fs::write(&path, content.as_bytes()) {
        eprintln!("[build-log] failed to write log '{}': {e}", path.display());
        return None;
    }

    let (total_lines, toc) = extract_log_toc(content);
    Some(StoredBuildLog {
        handle: format!("artifact://build/{id}"),
        id,
        path,
        total_lines,
        toc,
    })
}

/// Atomically replaces the contents of an existing build log `id` (used when a background build
/// finishes after a soft-timeout handoff so `read("artifact://build/<id>")` returns the full output).
pub fn update_build_log(id: &str, content: &str) -> Option<StoredBuildLog> {
    let path = resolve_build_log_path(id)?;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("log.tmp.{}", std::process::id()));
    let wrote = if fs::write(&tmp, content.as_bytes()).is_ok() && fs::rename(&tmp, &path).is_ok() {
        true
    } else {
        let _ = fs::remove_file(&tmp);
        fs::write(&path, content.as_bytes()).is_ok()
    };
    if !wrote {
        eprintln!("[build-log] failed to update log '{}'", path.display());
        return None;
    }
    let (total_lines, toc) = extract_log_toc(content);
    Some(StoredBuildLog {
        handle: format!("artifact://build/{id}"),
        id: id.to_string(),
        path,
        total_lines,
        toc,
    })
}

/// Loads an existing persisted log (for example one created by C# `DotnetRunner`) and computes its TOC.
pub fn inspect_existing_log(handle: &str) -> Option<(usize, Vec<LogTocEntry>)> {
    let parsed = parse_build_log_target(handle)?;
    let path = resolve_build_log_path(&parsed.id)?;
    let content = read_log_file_bounded(&path).ok()?;
    Some(extract_log_toc(&content))
}

/// Extracts a compact structural table of contents (failing test sections, compiler errors,
/// panics, and summary lines) with 1-based line numbers from raw build/test output.
pub fn extract_log_toc(content: &str) -> (usize, Vec<LogTocEntry>) {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    let mut toc: Vec<LogTocEntry> = Vec::new();
    let mut active_rust_section: Option<usize> = None;

    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();

        // Close an open Rust `---- <test> stdout ----` section on the next header or summary.
        if let Some(sec_idx) = active_rust_section {
            let is_boundary = (trimmed.starts_with("---- ") && trimmed.ends_with(" ----"))
                || trimmed == "failures:"
                || trimmed.starts_with("test result:");
            if is_boundary {
                if let Some(entry) = toc.get_mut(sec_idx) {
                    entry.end_line = Some(line_no.saturating_sub(1).max(entry.line));
                }
                active_rust_section = None;
            }
        }

        if trimmed.is_empty() {
            continue;
        }

        if toc.len() >= MAX_TOC_ENTRIES {
            continue;
        }

        // Rust test failure stdout blocks: `---- my_mod::my_test stdout ----`
        if trimmed.starts_with("---- ") && trimmed.ends_with(" ----") {
            let label = trimmed
                .trim_start_matches("---- ")
                .trim_end_matches(" ----")
                .trim();
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: "test_failure".to_string(),
                label: clip_chars(label, 140),
            });
            active_rust_section = Some(toc.len() - 1);
            continue;
        }

        // Rust panic line (only if not right inside an already indexed test section header)
        if trimmed.starts_with("thread '") && trimmed.contains("panicked at") {
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: "panic".to_string(),
                label: clip_chars(trimmed, 140),
            });
            continue;
        }

        // Rust compiler error header: `error[E0308]: ...` or `error: ...`
        if (trimmed.starts_with("error[") || trimmed.starts_with("error:"))
            && !trimmed.starts_with("error: could not compile")
        {
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: "error".to_string(),
                label: clip_chars(trimmed, 140),
            });
            continue;
        }

        // Rust / Cargo test result summary
        if trimmed.starts_with("test result:") {
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: "summary".to_string(),
                label: clip_chars(trimmed, 140),
            });
            continue;
        }

        // Jest / Vitest / Nx test failure sections
        if trimmed.starts_with("FAIL ") || trimmed.starts_with("● ") {
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: "test_failure".to_string(),
                label: clip_chars(trimmed, 140),
            });
            continue;
        }

        // TypeScript / Angular / esbuild errors
        if trimmed.contains("error TS")
            || trimmed.contains("error NG")
            || trimmed.starts_with("X [ERROR]")
            || trimmed.starts_with("✘ [ERROR]")
        {
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: "error".to_string(),
                label: clip_chars(trimmed, 140),
            });
            continue;
        }

        // .NET / MSBuild errors & test failures
        if trimmed.contains(": error ")
            || (trimmed.starts_with("Failed ") && trimmed.contains('['))
            || trimmed.starts_with("Build FAILED")
            || trimmed.starts_with("Failed!")
            || trimmed.starts_with("Passed!")
            || trimmed.starts_with("Test Suites:")
        {
            let kind = if trimmed.starts_with("Build FAILED")
                || trimmed.starts_with("Failed!")
                || trimmed.starts_with("Passed!")
                || trimmed.starts_with("Test Suites:")
            {
                "summary"
            } else if trimmed.starts_with("Failed ") {
                "test_failure"
            } else {
                "error"
            };
            toc.push(LogTocEntry {
                line: line_no,
                end_line: None,
                kind: kind.to_string(),
                label: clip_chars(trimmed, 140),
            });
        }
    }

    if let Some(sec_idx) = active_rust_section {
        if let Some(entry) = toc.get_mut(sec_idx) {
            entry.end_line = Some(total_lines.max(entry.line));
        }
    }

    (total_lines, toc)
}

/// Reads a stored build log by range, query filter, or structural outline/TOC.
pub fn read_build_log(
    raw_target: &str,
    explicit_start: Option<usize>,
    explicit_end: Option<usize>,
    query: Option<&str>,
    context_lines: usize,
    budget: Option<usize>,
) -> AgentResult {
    let Some(parsed) = parse_build_log_target(raw_target) else {
        return AgentResult::error(format!(
            "Invalid build log handle '{raw_target}'. Expected 'artifact://build/<id>' or 'build-log:<id>'."
        ));
    };
    let Some(path) = resolve_build_log_path(&parsed.id) else {
        return AgentResult::error(format!("Invalid build log id '{}'.", parsed.id));
    };
    let content = match read_log_file_bounded(&path) {
        Ok(c) => c,
        Err(msg) => return AgentResult::error(msg),
    };

    let char_budget = budget
        .unwrap_or(DEFAULT_LOG_READ_BUDGET)
        .clamp(800, MAX_LOG_READ_BUDGET);

    if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        return search_build_log_content(&parsed.handle, &content, q, false, context_lines, 40, 0);
    }

    let start = explicit_start.or(parsed.start_line);
    let end = explicit_end.or(parsed.end_line);
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();

    if let Some(s) = start {
        if total_lines == 0 {
            return AgentResult::ok(
                format!("{} is empty (0 lines).", parsed.handle),
                json!({
                    "handle": parsed.handle,
                    "totalLines": 0,
                    "content": "",
                }),
            );
        }
        let s_clamped = s.max(1).min(total_lines);
        let e_clamped = end
            .unwrap_or_else(|| (s_clamped + 199).min(total_lines))
            .max(s_clamped)
            .min(total_lines);

        let mut out = String::new();
        let mut last_included = s_clamped.saturating_sub(1);
        let mut truncated = false;
        for line_no in s_clamped..=e_clamped {
            let formatted = format!("{line_no:>5} | {}\n", lines[line_no - 1]);
            if !out.is_empty() && out.len() + formatted.len() > char_budget {
                truncated = true;
                break;
            }
            out.push_str(&formatted);
            last_included = line_no;
        }
        let mut data = json!({
            "handle": parsed.handle,
            "startLine": s_clamped,
            "endLine": last_included,
            "totalLines": total_lines,
            "truncated": truncated,
            "content": out.trim_end_matches('\n'),
        });
        if truncated && last_included < total_lines {
            data["nextStartLine"] = json!(last_included + 1);
        }
        return AgentResult::ok(
            format!(
                "{}:{}-{} (of {} lines).",
                parsed.handle, s_clamped, last_included, total_lines
            ),
            data,
        );
    }

    // Default / outline view: return compact TOC + tail preview so the agent can drill down surgically.
    let (_, toc) = extract_log_toc(&content);
    let tail_count = 25usize;
    let tail_start = total_lines.saturating_sub(tail_count);
    let tail_preview: String = lines[tail_start..]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{:>5} | {l}", tail_start + i + 1))
        .collect::<Vec<_>>()
        .join("\n");

    let mut summary_text = String::new();
    if !toc.is_empty() {
        summary_text.push_str("LOG MAP:\n");
        for entry in &toc {
            match entry.end_line {
                Some(end_l) if end_l > entry.line => {
                    summary_text.push_str(&format!(
                        "  L{}-L{} [{}] {}\n",
                        entry.line, end_l, entry.kind, entry.label
                    ));
                }
                _ => {
                    summary_text.push_str(&format!(
                        "  L{} [{}] {}\n",
                        entry.line, entry.kind, entry.label
                    ));
                }
            }
        }
    }
    if !tail_preview.is_empty() {
        if !summary_text.is_empty() {
            summary_text.push('\n');
        }
        summary_text.push_str(&format!("TAIL (last {} lines):\n{tail_preview}", total_lines.min(tail_count)));
    }
    if summary_text.len() > char_budget {
        summary_text = clip_chars(&summary_text, char_budget);
    }

    AgentResult::ok(
        format!(
            "Build log {} ({total_lines} lines, {} landmark(s)). Read slices with '{}:L1-L2' or query with search(scope='{}').",
            parsed.handle,
            toc.len(),
            parsed.handle,
            parsed.handle
        ),
        json!({
            "handle": parsed.handle,
            "totalLines": total_lines,
            "logToc": toc,
            "content": summary_text,
        }),
    )
}

/// Searches a stored build log by case-insensitive substring or regex.
pub fn search_build_log(
    raw_scope: &str,
    query: &str,
    is_regex: bool,
    context_lines: usize,
    limit: usize,
    offset: usize,
) -> AgentResult {
    let Some(parsed) = parse_build_log_target(raw_scope) else {
        return AgentResult::error(format!(
            "Invalid build log handle '{raw_scope}'. Expected 'artifact://build/<id>'."
        ));
    };
    let Some(path) = resolve_build_log_path(&parsed.id) else {
        return AgentResult::error(format!("Invalid build log id '{}'.", parsed.id));
    };
    let content = match read_log_file_bounded(&path) {
        Ok(c) => c,
        Err(msg) => return AgentResult::error(msg),
    };
    search_build_log_content(
        &parsed.handle,
        &content,
        query,
        is_regex,
        context_lines,
        limit.clamp(1, 200),
        offset,
    )
}

fn search_build_log_content(
    handle: &str,
    content: &str,
    query: &str,
    is_regex: bool,
    context_lines: usize,
    limit: usize,
    offset: usize,
) -> AgentResult {
    let q = query.trim();
    if q.is_empty() {
        return AgentResult::error("query is required to search a build log.");
    }
    let ctx = context_lines.min(10);
    let lines: Vec<&str> = content.lines().collect();

    let regex_matcher = if is_regex {
        match RegexBuilder::new(q).case_insensitive(true).build() {
            Ok(r) => Some(r),
            Err(e) => return AgentResult::error(format!("Invalid regex '{q}': {e}")),
        }
    } else {
        None
    };
    let q_lower = q.to_ascii_lowercase();

    let mut matches: Vec<Value> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let hit = match regex_matcher {
            Some(ref rx) => rx.is_match(line),
            None => line.to_ascii_lowercase().contains(&q_lower),
        };
        if !hit {
            continue;
        }
        let mut item = json!({
            "file": handle,
            "line": idx + 1,
            "text": clip_chars(line, CLIP_LINE_CHARS),
        });
        if ctx > 0 {
            let before_start = idx.saturating_sub(ctx);
            let before: Vec<String> = lines[before_start..idx]
                .iter()
                .enumerate()
                .map(|(j, l)| format!("{}: {}", before_start + j + 1, clip_chars(l, CLIP_LINE_CHARS)))
                .collect();
            let after_end = (idx + 1 + ctx).min(lines.len());
            let after: Vec<String> = lines[idx + 1..after_end]
                .iter()
                .enumerate()
                .map(|(j, l)| format!("{}: {}", idx + 2 + j, clip_chars(l, CLIP_LINE_CHARS)))
                .collect();
            if !before.is_empty() {
                item["contextBefore"] = json!(before);
            }
            if !after.is_empty() {
                item["contextAfter"] = json!(after);
            }
        }
        matches.push(item);
        if matches.len() >= 1000 {
            break;
        }
    }

    let total = matches.len();
    let page: Vec<Value> = matches.into_iter().skip(offset).take(limit).collect();
    let returned = page.len();
    let truncated = offset + returned < total;

    let mut data = json!({
        "handle": handle,
        "totalLines": lines.len(),
        "total": total,
        "returned": returned,
        "offset": offset,
        "truncated": truncated,
        "items": page,
    });
    if truncated {
        data["nextOffset"] = json!(offset + returned);
    }

    AgentResult::ok(
        format!("{returned} of {total} match(es) in {handle} ({} lines).", lines.len()),
        data,
    )
}

fn read_log_file_bounded(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|_| {
        format!(
            "Build log not found on disk: '{}'. Build logs are kept 48 h (up to 14 days within 512 MB); re-run the build to get a new handle.",
            path.file_name().unwrap_or_default().to_string_lossy()
        )
    })?;
    if !meta.is_file() {
        return Err(format!("Build log path is not a file: '{}'.", path.display()));
    }
    if meta.len() > MAX_LOG_FILE_BYTES {
        return Err(format!(
            "Build log exceeds size cap ({:.1} MB > 16 MB).",
            meta.len() as f64 / (1024.0 * 1024.0)
        ));
    }
    let bytes = fs::read(path).map_err(|e| format!("Failed to read build log: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn next_log_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = LOG_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("{nanos:016x}{pid:06x}{seq:04x}")
}

/// Selects artifact files to delete under the age- and size-based retention policy:
/// - Keep every file younger than 48 h, unless young files alone exceed 1 GB (delete oldest first).
/// - Delete every file older than 14 days.
/// - Between 48 h and 14 days, keep newest-first while total directory size stays <= 512 MB.
pub fn select_files_to_prune(files: &[(PathBuf, SystemTime, u64)], now: SystemTime) -> Vec<PathBuf> {
    let min_keep_cutoff = now
        .checked_sub(Duration::from_secs(MIN_ARTIFACT_KEEP_SECS))
        .unwrap_or(UNIX_EPOCH);
    let max_age_cutoff = now
        .checked_sub(Duration::from_secs(MAX_ARTIFACT_AGE_SECS))
        .unwrap_or(UNIX_EPOCH);

    let mut young: Vec<(&PathBuf, SystemTime, u64)> = Vec::new();
    let mut middle: Vec<(&PathBuf, SystemTime, u64)> = Vec::new();
    let mut to_prune: Vec<PathBuf> = Vec::new();

    for (path, mtime, size) in files {
        if *mtime >= min_keep_cutoff {
            young.push((path, *mtime, *size));
        } else if *mtime < max_age_cutoff {
            to_prune.push(path.clone());
        } else {
            middle.push((path, *mtime, *size));
        }
    }

    // Keep young files (< 48 h) newest-first up to the 1 GB hard safety cap.
    young.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut kept_bytes: u64 = 0;
    let mut young_cap_hit = false;
    for (path, _, size) in young {
        if !young_cap_hit && kept_bytes.saturating_add(size) <= MAX_YOUNG_ARTIFACT_BYTES {
            kept_bytes = kept_bytes.saturating_add(size);
        } else {
            young_cap_hit = true;
            to_prune.push(path.clone());
        }
    }

    // Keep middle-band files (48 h .. 14 d) newest-first while total size stays <= 512 MB.
    middle.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut dir_cap_hit = false;
    for (path, _, size) in middle {
        if !dir_cap_hit && kept_bytes.saturating_add(size) <= MAX_ARTIFACT_DIR_BYTES {
            kept_bytes = kept_bytes.saturating_add(size);
        } else {
            dir_cap_hit = true;
            to_prune.push(path.clone());
        }
    }

    to_prune
}

/// Prunes matching artifact files in `dir` according to `select_files_to_prune`.
pub fn prune_artifacts_with(dir: &Path, log_tag: &str, matches: impl Fn(&Path) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let files: Vec<(PathBuf, SystemTime, u64)> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| matches(p))
        .filter_map(|p| {
            let meta = fs::metadata(&p).ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().ok()?;
            Some((p, mtime, meta.len()))
        })
        .collect();

    for path in select_files_to_prune(&files, SystemTime::now()) {
        if let Err(e) = fs::remove_file(&path) {
            eprintln!("[{log_tag}] prune skipped '{}': {e}", path.display());
        }
    }
}

fn prune_old_logs(dir: &Path) {
    prune_artifacts_with(dir, "build-log", |p| {
        p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
    });
}

pub fn is_valid_log_id(id: &str) -> bool {
    (6..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn parse_line_range_spec(spec: &str) -> Option<(Option<usize>, Option<usize>)> {
    let s = spec.trim().trim_start_matches(['L', 'l']);
    if let Some((a, b)) = s.split_once('-') {
        let start = a.trim().trim_start_matches(['L', 'l']).parse::<usize>().ok()?;
        let end = b.trim().trim_start_matches(['L', 'l']).parse::<usize>().ok()?;
        Some((Some(start.max(1)), Some(end.max(start.max(1)))))
    } else {
        let start = s.parse::<usize>().ok()?;
        Some((Some(start.max(1)), None))
    }
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let sb = s.as_bytes();
    let pb = prefix.as_bytes();
    if sb.len() >= pb.len() && sb[..pb.len()].eq_ignore_ascii_case(pb) && s.is_char_boundary(pb.len()) {
        Some(&s[pb.len()..])
    } else {
        None
    }
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_build_log_target_accepts_handles_with_ranges_and_blocks_traversal() {
        let a = parse_build_log_target("artifact://build/abc12345:10-25").unwrap();
        assert_eq!(a.id, "abc12345");
        assert_eq!(a.handle, "artifact://build/abc12345");
        assert_eq!(a.start_line, Some(10));
        assert_eq!(a.end_line, Some(25));

        let b = parse_build_log_target("build-log:deadbeef_01:L5-L12").unwrap();
        assert_eq!(b.id, "deadbeef_01");
        assert_eq!(b.handle, "artifact://build/deadbeef_01");
        assert_eq!(b.start_line, Some(5));
        assert_eq!(b.end_line, Some(12));

        assert!(parse_build_log_target("artifact://build/../../etc/passwd").is_none());
        assert!(parse_build_log_target("artifact://build/short").is_none());
        assert!(parse_build_log_target("src/lib.rs:1-10").is_none());
    }

    #[test]
    fn store_toc_read_and_search_cover_full_log_beyond_tail() {
        let mut log = String::new();
        log.push_str("running 2 tests\n");
        log.push_str("test mod_a::first_fail ... FAILED\n");
        log.push_str("---- mod_a::first_fail stdout ----\n");
        log.push_str("thread 'mod_a::first_fail' panicked at src/lib.rs:42:5:\n");
        log.push_str("HIDDEN_ROOT_CAUSE_TOKEN: expected 42, got 0\n");
        for i in 1..=60 {
            log.push_str(&format!("filler noise line {i}\n"));
        }
        log.push_str("failures:\n");
        log.push_str("    mod_a::first_fail\n");
        log.push_str("test result: FAILED. 1 passed; 1 failed; 0 ignored;\n");

        let stored = store_build_log(&log).expect("store_build_log failed");
        // DERIVATION: 5 header/panic lines + 60 filler + 3 footer lines = 68 lines.
        assert_eq!(stored.total_lines, 68);
        assert!(
            stored.toc.iter().any(|e| e.kind == "test_failure" && e.line == 3 && e.end_line == Some(65)),
            "expected closed Rust test_failure section L3-L65, got: {:?}",
            stored.toc
        );
        assert!(stored.toc.iter().any(|e| e.kind == "panic" && e.line == 4));
        assert!(stored.toc.iter().any(|e| e.kind == "summary" && e.line == 68));

        // 1. Outline read returns LOG MAP
        let outline = read_build_log(&stored.handle, None, None, None, 2, None);
        assert_eq!(outline.status, "ok");
        let outline_content = outline.data.as_ref().unwrap()["content"].as_str().unwrap();
        assert!(outline_content.contains("LOG MAP:"));
        assert!(outline_content.contains("L3-L65 [test_failure]"));

        // 2. Range read fetches exact early lines outside any 40-line tail
        let slice = read_build_log(&format!("{}:3-6", stored.handle), None, None, None, 2, None);
        assert_eq!(slice.status, "ok");
        let slice_text = slice.data.as_ref().unwrap()["content"].as_str().unwrap();
        assert!(slice_text.contains("HIDDEN_ROOT_CAUSE_TOKEN"));

        // 3. Regex/keyword search locates exact line + context
        let search = search_build_log(&stored.handle, "HIDDEN_ROOT_CAUSE_TOKEN", false, 1, 10, 0);
        assert_eq!(search.status, "ok");
        let items = search.data.as_ref().unwrap()["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["line"], 5);
        assert!(items[0]["contextBefore"].as_array().unwrap()[0]
            .as_str()
            .unwrap()
            .contains("panicked at"));

        let _ = fs::remove_file(&stored.path);
    }

    #[test]
    fn select_files_to_prune_keeps_all_young_files_regardless_of_count() {
        let now = UNIX_EPOCH + Duration::from_secs(30 * 24 * 3600);
        let files: Vec<(PathBuf, SystemTime, u64)> = (0..500)
            .map(|i| {
                let age = Duration::from_secs((i % 47) as u64 * 3600 + 60);
                (PathBuf::from(format!("young_{i}.log")), now - age, 1024)
            })
            .collect();
        let pruned = select_files_to_prune(&files, now);
        assert!(pruned.is_empty(), "expected 0 young files pruned, got {}", pruned.len());
    }

    #[test]
    fn select_files_to_prune_deletes_older_than_14_days() {
        let now = UNIX_EPOCH + Duration::from_secs(30 * 24 * 3600);
        let files = vec![
            (PathBuf::from("keep_13d.log"), now - Duration::from_secs(13 * 24 * 3600), 1024),
            (PathBuf::from("prune_14d_1s.log"), now - Duration::from_secs(14 * 24 * 3600 + 1), 64),
            (PathBuf::from("prune_30d.log"), now - Duration::from_secs(29 * 24 * 3600), 64),
        ];
        let pruned = select_files_to_prune(&files, now);
        assert_eq!(
            pruned,
            vec![PathBuf::from("prune_14d_1s.log"), PathBuf::from("prune_30d.log")]
        );
    }

    #[test]
    fn select_files_to_prune_trims_middle_band_newest_first_by_512mb_dir_budget() {
        let now = UNIX_EPOCH + Duration::from_secs(30 * 24 * 3600);
        let mb = 1024 * 1024;
        // 100 MB young + 200 MB (3d) + 200 MB (5d) = 500 MB <= 512 MB; 100 MB (7d) pushes to 600 MB.
        let files = vec![
            (PathBuf::from("mid_7d.log"), now - Duration::from_secs(7 * 24 * 3600), 100 * mb),
            (PathBuf::from("young_1h.log"), now - Duration::from_secs(3600), 100 * mb),
            (PathBuf::from("mid_5d.log"), now - Duration::from_secs(5 * 24 * 3600), 200 * mb),
            (PathBuf::from("mid_9d.log"), now - Duration::from_secs(9 * 24 * 3600), 10 * mb),
            (PathBuf::from("mid_3d.log"), now - Duration::from_secs(3 * 24 * 3600), 200 * mb),
        ];
        let pruned = select_files_to_prune(&files, now);
        assert_eq!(
            pruned,
            vec![PathBuf::from("mid_7d.log"), PathBuf::from("mid_9d.log")]
        );

        // If young files (< 48 h) already exceed 512 MB (while staying < 1 GB), all middle files prune.
        let heavy_young = vec![
            (PathBuf::from("young_heavy.log"), now - Duration::from_secs(3600), 600 * mb),
            (PathBuf::from("mid_small.log"), now - Duration::from_secs(3 * 24 * 3600), mb),
        ];
        assert_eq!(
            select_files_to_prune(&heavy_young, now),
            vec![PathBuf::from("mid_small.log")]
        );
    }

    #[test]
    fn select_files_to_prune_enforces_1gb_young_safety_cap_oldest_first() {
        let now = UNIX_EPOCH + Duration::from_secs(30 * 24 * 3600);
        let mb = 1024 * 1024;
        // 400 + 400 + 400 = 1200 MB (> 1 GB): keeps newest two (800 MB), prunes oldest (30h).
        let files = vec![
            (PathBuf::from("young_30h.log"), now - Duration::from_secs(30 * 3600), 400 * mb),
            (PathBuf::from("young_1h.log"), now - Duration::from_secs(3600), 400 * mb),
            (PathBuf::from("young_10h.log"), now - Duration::from_secs(10 * 3600), 400 * mb),
        ];
        let pruned = select_files_to_prune(&files, now);
        assert_eq!(pruned, vec![PathBuf::from("young_30h.log")]);
    }

    #[test]
    fn missing_build_log_error_includes_retention_policy_hint() {
        let res = read_build_log("artifact://build/missing_retention_001", None, None, None, 2, None);
        assert_eq!(res.status, "error");
        assert!(res.summary.contains("Build log not found on disk"), "{}", res.summary);
        assert!(
            res.summary.contains("Build logs are kept 48 h (up to 14 days within 512 MB); re-run the build to get a new handle."),
            "{}",
            res.summary
        );
    }
}
