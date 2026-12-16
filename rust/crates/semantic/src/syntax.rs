use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};
use tree_sitter::{Node, Parser};

use crate::file_cache::read_cached_text_file;
use crate::types::{relative_forward, AgentResult, AgentResultExt};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineEntry {
    pub kind: String,
    pub name: String,
    pub line: usize,
    pub end_line: usize,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
}

/// Safely reads a UTF-8 text file through the disk-mtime-validated RAM LRU cache.
fn read_text_file_safe(path: &Path, anchor_root: &Path) -> Result<Arc<String>, String> {
    read_cached_text_file(path, anchor_root)
}

/// Checks if a missing file like `foo.rs` corresponds to a Rust submodule directory (`foo/mod.rs` or `foo/`),
/// or provides directory listings when available.
pub fn missing_file_error(path: &Path, anchor_root: &Path, requested: &str) -> AgentResult {
    let rel = relative_forward(anchor_root, path);

    if path
        .extension()
        .map(|e| e.eq_ignore_ascii_case("rs"))
        .unwrap_or(false)
    {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("mod.rs"))
        {
            if let Some(dir_parent) = path.parent() {
                let sibling_rs = dir_parent.with_extension("rs");
                if sibling_rs.is_file() {
                    let sib_rel = relative_forward(anchor_root, &sibling_rs);
                    return AgentResult::error_with_data(
                        format!(
                            "File '{requested}' not found, but sibling Rust module file '{sib_rel}' exists."
                        ),
                        json!({
                            "requested": rel,
                            "suggestedFile": sib_rel
                        }),
                        vec![format!("read(\"{sib_rel}\", view=\"outline\")")],
                    );
                }
            }
        }
        let mod_dir = path.with_extension("");
        if mod_dir.is_dir() {
            let mut files = Vec::new();
            let mut has_mod_rs = false;
            if let Ok(rd) = fs::read_dir(&mod_dir) {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                    if name.eq_ignore_ascii_case("mod.rs") {
                        has_mod_rs = true;
                    }
                    let child_rel = relative_forward(anchor_root, &entry.path());
                    files.push(if is_dir {
                        format!("{child_rel}/")
                    } else {
                        child_rel
                    });
                }
            }
            files.sort();
            let mod_dir_rel = relative_forward(anchor_root, &mod_dir);
            let shown: Vec<String> = files.iter().take(30).cloned().collect();
            let mut next = Vec::new();
            if has_mod_rs {
                next.push(format!("read(\"{mod_dir_rel}/mod.rs\", view=\"outline\")"));
            } else if let Some(first) = shown.first() {
                next.push(format!("read(\"{first}\", view=\"outline\")"));
            }
            let summary = format!(
                "File '{requested}' not found, but module directory '{mod_dir_rel}/' exists with {} entry(ies): {}.",
                files.len(),
                shown.join(", ")
            );
            return AgentResult::error_with_data(
                summary,
                json!({
                    "requested": rel,
                    "directory": mod_dir_rel,
                    "hasModRs": has_mod_rs,
                    "files": shown,
                    "totalFiles": files.len()
                }),
                next,
            );
        }
    }

    if path.is_dir() {
        let mut files = Vec::new();
        if let Ok(rd) = fs::read_dir(path) {
            for entry in rd.flatten() {
                let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                let child_rel = relative_forward(anchor_root, &entry.path());
                files.push(if is_dir {
                    format!("{child_rel}/")
                } else {
                    child_rel
                });
            }
        }
        files.sort();
        let shown: Vec<String> = files.iter().take(30).cloned().collect();
        return AgentResult::error_with_data(
            format!(
                "'{requested}' is a directory with {} entry(ies): {}.",
                files.len(),
                shown.join(", ")
            ),
            json!({
                "directory": rel,
                "files": shown,
                "totalFiles": files.len()
            }),
            vec![format!("workspace(action=\"tree\", target=\"{rel}\")")],
        );
    }

    AgentResult::error_with_next(
        format!("File not found: '{requested}'."),
        vec![format!("search(\"{requested}\", kind=\"file\")")],
    )
}

/// Reads an explicit line range (`start..=end`, 1-based inclusive) directly from disk.
pub fn read_file_range(
    path: &Path,
    anchor_root: &Path,
    start_line: usize,
    end_line: Option<usize>,
    budget: Option<usize>,
) -> AgentResult {
    read_file_range_opts(path, anchor_root, start_line, end_line, budget, false)
}

/// Explicit line ranges with span >= this threshold use the 44 KB ceiling so agents
/// requesting `1-700` / `startLine=1, endLine=300` get one clean spill instead of 4-11 paging turns.
const EXPLICIT_LARGE_RANGE_MIN_LINES: usize = 180;

/// Reads an explicit line range directly from disk, optionally omitting Rust `#[cfg(test)]` blocks.
pub fn read_file_range_opts(
    path: &Path,
    anchor_root: &Path,
    start_line: usize,
    end_line: Option<usize>,
    budget: Option<usize>,
    exclude_tests: bool,
) -> AgentResult {
    read_file_range_with_reserve(path, anchor_root, start_line, end_line, budget, exclude_tests, 0)
}

pub(crate) fn read_file_range_with_reserve(
    path: &Path,
    anchor_root: &Path,
    start_line: usize,
    end_line: Option<usize>,
    budget: Option<usize>,
    exclude_tests: bool,
    reserve_tail: usize,
) -> AgentResult {
    let explicit_large_range = budget.is_none()
        && end_line
            .is_some_and(|e| e.saturating_sub(start_line).saturating_add(1) >= EXPLICIT_LARGE_RANGE_MIN_LINES);
    let effective_budget = budget.or_else(|| {
        if explicit_large_range {
            Some(crate::unread_map::EXPLICIT_CONTENT_MAX_CHARS)
        } else {
            Some(crate::client_budget::current_budget().inline_read)
        }
    });
    let text = match read_text_file_safe(path, anchor_root) {
        Ok(t) => t,
        Err(msg) => return AgentResult::error(msg),
    };
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let rel = relative_forward(anchor_root, path);

    if total_lines == 0 {
        return AgentResult::ok(
            format!("{rel} (0 lines)."),
            json!({
                "mode": "disk",
                "path": rel,
                "startLine": 1,
                "endLine": 0,
                "totalLines": 0,
                "content": ""
            }),
        );
    }

    let skip_ranges = if exclude_tests
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
    {
        crate::compact_read::rust_cfg_test_line_ranges(&text)
    } else {
        Vec::new()
    };

    let start = start_line.clamp(1, total_lines);
    let end = end_line
        .unwrap_or_else(|| (start + 59).min(total_lines))
        .clamp(start, total_lines);

    // Pre-estimate whether the requested slice will exceed the inline budget; only reserve space
    // for the AST `UNREAD SYMBOLS` map when truncation will actually occur (so non-truncated reads
    // keep the full inline budget).
    let estimated_slice_bytes: usize = lines[start - 1..end]
        .iter()
        .map(|l| l.len() + 6)
        .sum();
    let available_budget = effective_budget.map(|max_chars| {
        if reserve_tail > 0 && max_chars >= reserve_tail.saturating_add(1_500) {
            max_chars.saturating_sub(reserve_tail)
        } else {
            max_chars
        }
    });
    let code_budget = available_budget.map(|max_chars| {
        if budget.is_none()
            && effective_budget.is_some_and(|m| m >= 6_000)
            && estimated_slice_bytes > max_chars
        {
            max_chars.saturating_sub(crate::unread_map::UNREAD_MAP_RESERVE_CHARS)
        } else {
            max_chars
        }
    });

    let mut content = String::new();
    let mut actual_end = end;
    let mut truncated = false;
    let mut omitted_test_lines = 0usize;
    let mut ln = start;
    while ln <= end {
        if let Some((rs, re)) = crate::compact_read::line_in_ranges(ln, &skip_ranges) {
            let block_end = re.min(end);
            omitted_test_lines += block_end.saturating_sub(ln) + 1;
            let marker = format!("// ... [#[cfg(test)] L{rs}-{re} omitted]\n");
            if let Some(max_chars) = code_budget {
                if max_chars > 0 && !content.is_empty() && content.len() + marker.len() > max_chars {
                    actual_end = ln.saturating_sub(1);
                    truncated = true;
                    break;
                }
            }
            content.push_str(&marker);
            ln = block_end + 1;
            continue;
        }
        let line = lines[ln - 1];
        let formatted = format!("{ln}:{line}\n");
        if let Some(max_chars) = code_budget {
            if max_chars > 0 && !content.is_empty() && content.len() + formatted.len() > max_chars {
                actual_end = ln.saturating_sub(1);
                truncated = true;
                break;
            }
        }
        content.push_str(&formatted);
        ln += 1;
    }
    if content.ends_with('\n') {
        content.pop();
    }

    let mut data = json!({
        "mode": "disk",
        "path": rel,
        "startLine": start,
        "endLine": actual_end,
        "totalLines": total_lines,
        "content": content,
        "truncated": truncated
    });
    if omitted_test_lines > 0 {
        data["omittedTestLines"] = json!(omitted_test_lines);
    }
    if truncated && actual_end < end {
        let next_start = actual_end + 1;
        data["nextStartLine"] = json!(next_start);
        data["requestedEndLine"] = json!(end);
        data["absPath"] = json!(path.to_string_lossy().replace('\\', "/"));
        let (unread_syms, total_unread) = crate::unread_map::build_unread_symbols(
            path,
            &text,
            next_start,
            end,
            exclude_tests,
        );
        if !unread_syms.is_empty() {
            data["unreadSymbols"] = json!(unread_syms);
            data["unreadSymbolsTotal"] = json!(total_unread);
        }
    }

    AgentResult::ok(
        format!("{rel}:{start}-{actual_end} (of {total_lines} lines)."),
        data,
    )
}

/// Reads full file content (paged by `offset`/`limit` lines, default 800 lines) directly from disk.
pub fn read_file_content(
    path: &Path,
    anchor_root: &Path,
    offset: usize,
    limit: Option<usize>,
    budget: Option<usize>,
) -> AgentResult {
    read_file_content_opts(path, anchor_root, offset, limit, budget, false)
}

pub fn read_file_content_opts(
    path: &Path,
    anchor_root: &Path,
    offset: usize,
    limit: Option<usize>,
    budget: Option<usize>,
    exclude_tests: bool,
) -> AgentResult {
    read_file_content_with_reserve(path, anchor_root, offset, limit, budget, exclude_tests, 0)
}

pub(crate) fn read_file_content_with_reserve(
    path: &Path,
    anchor_root: &Path,
    offset: usize,
    limit: Option<usize>,
    budget: Option<usize>,
    exclude_tests: bool,
    reserve_tail: usize,
) -> AgentResult {
    let max_lines = limit
        .unwrap_or(crate::unread_map::EXPLICIT_CONTENT_MAX_LINES)
        .clamp(1, 5000);
    let start = offset + 1;
    let end = start + max_lines - 1;
    // Explicit `view="content"` requests full-file text; allow up to 44 KB (~800 lines) so
    // clients spill once cleanly (1 turn) instead of forcing 4-11 range-paging turns.
    let content_budget = budget.or(Some(crate::unread_map::EXPLICIT_CONTENT_MAX_CHARS));
    let mut res = read_file_range_with_reserve(
        path,
        anchor_root,
        start,
        Some(end),
        content_budget,
        exclude_tests,
        reserve_tail,
    );

    // If `view="content"` stopped at the default line cap (e.g. 800 lines) before EOF, mark as
    // truncated and attach `nextStartLine` + `UNREAD SYMBOLS` covering the remaining lines!
    if let Some(Value::Object(ref mut data)) = res.data {
        let actual_end = data.get("endLine").and_then(Value::as_u64).unwrap_or(0) as usize;
        let total_lines = data.get("totalLines").and_then(Value::as_u64).unwrap_or(0) as usize;
        let already_truncated = data.get("truncated").and_then(Value::as_bool).unwrap_or(false);
        if actual_end > 0 && actual_end < total_lines {
            if !already_truncated {
                data.insert("truncated".to_string(), json!(true));
            }
            let next_start = actual_end + 1;
            data.insert("nextStartLine".to_string(), json!(next_start));
            data.insert("requestedEndLine".to_string(), json!(total_lines));
            data.insert(
                "absPath".to_string(),
                json!(path.to_string_lossy().replace('\\', "/")),
            );
            if data.get("unreadSymbols").is_none() {
                if let Ok(text) = read_text_file_safe(path, anchor_root) {
                    let (unread_syms, total_unread) = crate::unread_map::build_unread_symbols(
                        path,
                        &text,
                        next_start,
                        total_lines,
                        exclude_tests,
                    );
                    if !unread_syms.is_empty() {
                        data.insert("unreadSymbols".to_string(), json!(unread_syms));
                        data.insert("unreadSymbolsTotal".to_string(), json!(total_unread));
                    }
                }
            }
        }
    }
    res
}

/// Extracts tree-sitter declarations for Rust, C#, TypeScript/JS, or Angular HTML files.
pub fn extract_file_declarations(
    path: &Path,
    source: &str,
) -> Option<(&'static str, Vec<OutlineEntry>)> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => Some(("rust", outline_rust(source))),
        "cs" => Some(("csharp", outline_csharp(source))),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => Some((
            "typescript",
            ts_backend::syntax::parse_ts_declarations(source, matches!(ext.as_str(), "tsx" | "jsx"))
                .into_iter()
                .map(|d| OutlineEntry {
                    kind: d.kind,
                    name: d.name,
                    line: d.start_line,
                    end_line: d.end_line,
                    signature: d.signature,
                    visibility: None,
                    parent: d.container,
                })
                .collect(),
        )),
        "html" => Some((
            "html",
            ts_backend::syntax::parse_angular_html_outline(source)
                .into_iter()
                .map(|d| OutlineEntry {
                    kind: d.kind,
                    name: d.name,
                    line: d.start_line,
                    end_line: d.end_line,
                    signature: d.signature,
                    visibility: None,
                    parent: d.container,
                })
                .collect(),
        )),
        _ => None,
    }
}

/// Instant tree-sitter syntax outline (1-3ms, zero compiler wait).
pub fn syntax_outline(
    path: &Path,
    anchor_root: &Path,
    offset: usize,
    limit: Option<usize>,
) -> AgentResult {
    syntax_outline_opts(path, anchor_root, offset, limit, false)
}

pub fn syntax_outline_opts(
    path: &Path,
    anchor_root: &Path,
    offset: usize,
    limit: Option<usize>,
    exclude_tests: bool,
) -> AgentResult {
    let text = match read_text_file_safe(path, anchor_root) {
        Ok(t) => t,
        Err(msg) => return AgentResult::error(msg),
    };
    let rel = relative_forward(anchor_root, path);
    let total_lines = text.lines().count();
    let Some((lang_name, mut entries)) = extract_file_declarations(path, &text) else {
        return read_file_content_opts(path, anchor_root, offset, limit.or(Some(200)), None, exclude_tests);
    };
    if exclude_tests && lang_name == "rust" {
        let skip_ranges = crate::compact_read::rust_cfg_test_line_ranges(&text);
        if !skip_ranges.is_empty() {
            entries.retain(|e| crate::compact_read::line_in_ranges(e.line, &skip_ranges).is_none());
        }
    }

    let total = entries.len();
    let prod_lines = if lang_name == "rust" {
        rust_backend::reads::count_rust_prod_lines(&text)
    } else if lang_name == "typescript" {
        ts_backend::syntax::count_ts_prod_lines(&rel, &text)
    } else {
        total_lines
    };
    let page_limit = limit.unwrap_or(500).clamp(1, 2000);
    let start = offset.min(total);
    let end = (start + page_limit).min(total);
    let slice = &entries[start..end];
    let truncated = end < total;

    let mut data = json!({
        "mode": "syntax",
        "path": rel,
        "language": lang_name,
        "lines": total_lines,
        "prodLines": prod_lines,
        "items": slice,
        "returned": slice.len(),
        "total": total,
        "truncated": truncated
    });
    if truncated {
        data["nextOffset"] = json!(end);
    }

    let mut companion_note = String::new();
    if matches!(lang_name, "typescript" | "html") {
        if let Some(comp) = ts_backend::syntax::resolve_angular_companion(path, Some(&text)) {
            let mut ng_obj = serde_json::Map::new();
            if let Some(sel) = comp.selector {
                ng_obj.insert("selector".to_string(), json!(sel));
            }
            if let Some(tpl) = comp.template_path {
                let tpl_rel = relative_forward(anchor_root, &tpl);
                companion_note = format!(", template='{tpl_rel}'");
                ng_obj.insert("pairedTemplate".to_string(), json!(tpl_rel));
            }
            if let Some(cpath) = comp.component_path {
                let comp_rel = relative_forward(anchor_root, &cpath);
                companion_note = format!(", component='{comp_rel}'");
                ng_obj.insert("pairedComponent".to_string(), json!(comp_rel));
            }
            if let Some(spath) = comp.style_path {
                ng_obj.insert(
                    "pairedStyle".to_string(),
                    json!(relative_forward(anchor_root, &spath)),
                );
            }
            data["angularCompanion"] = serde_json::Value::Object(ng_obj);
        }
    }

    let summary = if matches!(lang_name, "rust" | "typescript") {
        format!(
            "Syntax outline for '{rel}' ({total_lines} lines, {prod_lines} prod, {total} item(s){companion_note})."
        )
    } else {
        format!("Syntax outline for '{rel}' ({total_lines} lines, {total} item(s){companion_note}).")
    };
    AgentResult::ok(summary, data)
}

/// Instant tree-sitter code skeleton (1-3ms, zero compiler wait).
pub fn syntax_skeleton(path: &Path, anchor_root: &Path, budget: Option<usize>) -> AgentResult {
    let text = match read_text_file_safe(path, anchor_root) {
        Ok(t) => t,
        Err(msg) => return AgentResult::error(msg),
    };
    let rel = relative_forward(anchor_root, path);
    let total_lines = text.lines().count();
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let (lang_name, raw_skeleton) = match ext.as_str() {
        "rs" => ("rust", skeleton_rust(&rel, &text)),
        "cs" => ("csharp", skeleton_csharp(&rel, &text)),
        "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" => (
            "typescript",
            ts_backend::syntax::build_ts_skeleton(&rel, &text, matches!(ext.as_str(), "tsx" | "jsx")),
        ),
        _ => return read_file_content(path, anchor_root, 0, Some(200), budget),
    };

    let (skeleton, clipped) = clip_to_budget(&raw_skeleton, budget);

    AgentResult::ok(
        format!("Syntax skeleton for '{rel}' ({total_lines} lines)."),
        json!({
            "mode": "syntax",
            "path": rel,
            "language": lang_name,
            "lines": total_lines,
            "skeleton": skeleton,
            "truncated": clipped
        }),
    )
}

// ---------------- Rust Tree-Sitter Extraction ----------------

fn parse_rust(source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    if let Err(e) = parser.set_language(&tree_sitter_rust::LANGUAGE.into()) {
        eprintln!("[semantic] tree-sitter-rust language init failed: {e}");
        return None;
    }
    parser.parse(source, None)
}

fn outline_rust(source: &str) -> Vec<OutlineEntry> {
    let Some(tree) = parse_rust(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_rust_outline(tree.root_node(), source, None, false, &mut out);
    out
}

fn collect_rust_outline(
    node: Node,
    source: &str,
    parent: Option<&str>,
    parent_is_impl_or_trait: bool,
    out: &mut Vec<OutlineEntry>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "mod_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<mod>".into());
                out.push(make_rust_entry("mod", &name, child, source, parent));
                if let Some(body) = child.child_by_field_name("body") {
                    collect_rust_outline(body, source, Some(&name), false, out);
                }
            }
            "foreign_mod_item" => {
                if let Some(body) = child.child_by_field_name("body") {
                    collect_rust_outline(body, source, parent, false, out);
                }
            }
            "struct_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<struct>".into());
                out.push(make_rust_entry("struct", &name, child, source, parent));
            }
            "enum_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<enum>".into());
                out.push(make_rust_entry("enum", &name, child, source, parent));
            }
            "union_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<union>".into());
                out.push(make_rust_entry("union", &name, child, source, parent));
            }
            "trait_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<trait>".into());
                out.push(make_rust_entry("trait", &name, child, source, parent));
                if let Some(body) = child.child_by_field_name("body") {
                    collect_rust_outline(body, source, Some(&name), true, out);
                }
            }
            "impl_item" => {
                let ty = field_text(child, "type", source).unwrap_or_else(|| "<impl>".into());
                let tr = field_text(child, "trait", source);
                let label = match tr {
                    Some(t) => format!("{t} for {ty}"),
                    None => ty.clone(),
                };
                out.push(make_rust_entry("impl", &label, child, source, parent));
                if let Some(body) = child.child_by_field_name("body") {
                    collect_rust_outline(body, source, Some(&label), true, out);
                }
            }
            "function_item" | "function_signature_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<fn>".into());
                let item_kind = if parent_is_impl_or_trait {
                    "method"
                } else {
                    "fn"
                };
                out.push(make_rust_entry(item_kind, &name, child, source, parent));
            }
            "type_item" | "associated_type" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<type>".into());
                out.push(make_rust_entry("type", &name, child, source, parent));
            }
            "const_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<const>".into());
                out.push(make_rust_entry("const", &name, child, source, parent));
            }
            "static_item" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<static>".into());
                out.push(make_rust_entry("static", &name, child, source, parent));
            }
            "macro_definition" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<macro>".into());
                let sig = format!("macro_rules! {name}");
                out.push(OutlineEntry {
                    kind: "macro".to_string(),
                    name,
                    line: child.start_position().row + 1,
                    end_line: child.end_position().row + 1,
                    signature: sig,
                    visibility: None,
                    parent: parent.map(ToOwned::to_owned),
                });
            }
            "macro_invocation" => {
                let macro_path =
                    field_text(child, "macro", source).unwrap_or_else(|| "macro".into());
                out.push(OutlineEntry {
                    kind: "macro_call".to_string(),
                    name: format!("{macro_path}!"),
                    line: child.start_position().row + 1,
                    end_line: child.end_position().row + 1,
                    signature: format!("{macro_path}!(...)"),
                    visibility: None,
                    parent: parent.map(ToOwned::to_owned),
                });
            }
            _ => {}
        }
    }
}

fn make_rust_entry(
    kind: &str,
    name: &str,
    node: Node,
    source: &str,
    parent: Option<&str>,
) -> OutlineEntry {
    let vis = find_child_text(node, "visibility_modifier", source);
    let sig = header_before_body(
        node,
        source,
        &[
            "block",
            "declaration_list",
            "field_declaration_list",
            "enum_variant_list",
        ],
    );
    OutlineEntry {
        kind: kind.to_string(),
        name: name.to_string(),
        line: node.start_position().row + 1,
        end_line: node.end_position().row + 1,
        signature: sig,
        visibility: vis,
        parent: parent.map(ToOwned::to_owned),
    }
}

fn skeleton_rust(rel: &str, source: &str) -> String {
    let lines_count = source.lines().count();
    let mut sb = String::new();
    sb.push_str(&format!("// {rel} ({lines_count} lines)\n"));
    let Some(tree) = parse_rust(source) else {
        return sb;
    };
    let root = tree.root_node();

    let mut use_count = 0usize;
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "use_declaration" {
            use_count += 1;
        }
    }
    if use_count > 0 {
        sb.push_str(&format!("// use declarations: {use_count}\n\n"));
    }

    append_rust_skeleton_items(root, source, 0, &mut sb);
    sb.trim_end().to_string()
}

fn append_rust_skeleton_items(node: Node, source: &str, indent: usize, sb: &mut String) {
    let pad = "    ".repeat(indent);
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let s_line = child.start_position().row + 1;
        let e_line = child.end_position().row + 1;
        let span_lines = e_line.saturating_sub(s_line) + 1;

        match child.kind() {
            "struct_item" | "union_item" => {
                let header = header_before_body(child, source, &["field_declaration_list"]);
                if let Some(body) = child.child_by_field_name("body") {
                    if body.kind() == "field_declaration_list" {
                        sb.push_str(&format!(
                            "{pad}{header} {{ // lines {s_line}-{e_line} ({span_lines} lines)\n"
                        ));
                        let mut bc = body.walk();
                        for f in body.children(&mut bc) {
                            if f.kind() == "field_declaration" {
                                sb.push_str(&format!(
                                    "{pad}    {},\n",
                                    compact_ws(node_text(f, source))
                                ));
                            }
                        }
                        sb.push_str(&format!("{pad}}}\n\n"));
                        continue;
                    }
                }
                sb.push_str(&format!("{pad}{header}; // line {s_line}\n\n"));
            }
            "enum_item" => {
                let header = header_before_body(child, source, &["enum_variant_list"]);
                sb.push_str(&format!(
                    "{pad}{header} {{ // lines {s_line}-{e_line} ({span_lines} lines)\n"
                ));
                if let Some(body) = child.child_by_field_name("body") {
                    let mut bc = body.walk();
                    for v in body.children(&mut bc) {
                        if v.kind() == "enum_variant" {
                            sb.push_str(&format!(
                                "{pad}    {},\n",
                                compact_ws(node_text(v, source))
                            ));
                        }
                    }
                }
                sb.push_str(&format!("{pad}}}\n\n"));
            }
            "trait_item" | "impl_item" | "mod_item" | "foreign_mod_item" => {
                let header = header_before_body(child, source, &["declaration_list"]);
                if let Some(body) = child.child_by_field_name("body") {
                    sb.push_str(&format!(
                        "{pad}{header} {{ // lines {s_line}-{e_line} ({span_lines} lines)\n"
                    ));
                    append_rust_skeleton_items(body, source, indent + 1, sb);
                    sb.push_str(&format!("{pad}}}\n\n"));
                } else {
                    sb.push_str(&format!("{pad}{header}; // line {s_line}\n"));
                }
            }
            "function_item" => {
                let header = header_before_body(child, source, &["block"]);
                sb.push_str(&format!(
                    "{pad}{header} {{ ... }} // lines {s_line}-{e_line} ({span_lines} lines)\n"
                ));
            }
            "function_signature_item" | "type_item" | "associated_type" | "const_item" | "static_item" => {
                let txt = compact_ws(node_text(child, source));
                let trimmed = truncate_chars(&txt, 140);
                sb.push_str(&format!("{pad}{trimmed} // line {s_line}\n"));
            }
            "macro_definition" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "macro".into());
                sb.push_str(&format!(
                    "{pad}macro_rules! {name} {{ ... }} // lines {s_line}-{e_line} ({span_lines} lines)\n"
                ));
            }
            "macro_invocation" => {
                let macro_path =
                    field_text(child, "macro", source).unwrap_or_else(|| "macro".into());
                sb.push_str(&format!(
                    "{pad}{macro_path}!(...) // lines {s_line}-{e_line} ({span_lines} lines)\n"
                ));
            }
            _ => {}
        }
    }
}

// ---------------- C# Tree-Sitter Extraction ----------------

fn parse_csharp(source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    if let Err(e) = parser.set_language(&tree_sitter_c_sharp::LANGUAGE.into()) {
        eprintln!("[semantic] tree-sitter-c-sharp language init failed: {e}");
        return None;
    }
    parser.parse(source, None)
}

fn outline_csharp(source: &str) -> Vec<OutlineEntry> {
    let Some(tree) = parse_csharp(source) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut global_stmt_span: Option<(usize, usize, usize)> = None;
    collect_csharp_outline(
        tree.root_node(),
        source,
        None,
        &mut out,
        &mut global_stmt_span,
    );
    // Surface top-level Program.cs statements so modern top-level files never produce an empty outline!
    if let Some((first_line, last_line, count)) = global_stmt_span {
        out.insert(
            0,
            OutlineEntry {
                kind: "top_level".to_string(),
                name: "<top-level>".to_string(),
                line: first_line,
                end_line: last_line,
                signature: format!("top-level statements ({count} statement(s))"),
                visibility: None,
                parent: None,
            },
        );
    }
    out
}

fn collect_csharp_outline(
    node: Node,
    source: &str,
    parent: Option<&str>,
    out: &mut Vec<OutlineEntry>,
    global_stmt_span: &mut Option<(usize, usize, usize)>,
) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            // Recurse transparently into C# preprocessor blocks (`#if`, `#elif`, `#else`, `#region`)!
            "preproc_if" | "preproc_elif" | "preproc_else" | "preproc_region" => {
                collect_csharp_outline(child, source, parent, out, global_stmt_span);
            }
            "global_statement" => {
                let s_line = child.start_position().row + 1;
                let e_line = child.end_position().row + 1;
                let mut found_local_fn = false;
                let mut gc = child.walk();
                for gchild in child.children(&mut gc) {
                    if gchild.kind() == "local_function_statement" {
                        found_local_fn = true;
                        let name = field_text(gchild, "name", source)
                            .unwrap_or_else(|| "<function>".into());
                        out.push(make_csharp_entry("function", &name, gchild, source, parent));
                    }
                }
                if !found_local_fn {
                    *global_stmt_span = match *global_stmt_span {
                        Some((first, last, count)) => {
                            Some((first.min(s_line), last.max(e_line), count + 1))
                        }
                        None => Some((s_line, e_line, 1)),
                    };
                }
            }
            "file_scoped_namespace_declaration" | "namespace_declaration" => {
                let name =
                    field_text(child, "name", source).unwrap_or_else(|| "<namespace>".into());
                out.push(make_csharp_entry("namespace", &name, child, source, parent));
                if let Some(body) = child.child_by_field_name("body") {
                    collect_csharp_outline(body, source, Some(&name), out, global_stmt_span);
                } else {
                    collect_csharp_outline(child, source, Some(&name), out, global_stmt_span);
                }
            }
            "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "enum_declaration" => {
                let kind_label = child.kind().strip_suffix("_declaration").unwrap_or("type");
                let name = field_text(child, "name", source).unwrap_or_else(|| "<type>".into());
                out.push(make_csharp_entry(kind_label, &name, child, source, parent));
                if let Some(body) = child.child_by_field_name("body") {
                    collect_csharp_outline(body, source, Some(&name), out, global_stmt_span);
                }
            }
            "delegate_declaration" => {
                let name =
                    field_text(child, "name", source).unwrap_or_else(|| "<delegate>".into());
                out.push(make_csharp_entry("delegate", &name, child, source, parent));
            }
            "method_declaration" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<method>".into());
                out.push(make_csharp_entry("method", &name, child, source, parent));
            }
            "constructor_declaration" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<ctor>".into());
                out.push(make_csharp_entry("constructor", &name, child, source, parent));
            }
            "destructor_declaration" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<dtor>".into());
                out.push(make_csharp_entry("destructor", &name, child, source, parent));
            }
            "operator_declaration" | "conversion_operator_declaration" => {
                let name =
                    field_text(child, "operator", source).unwrap_or_else(|| "operator".into());
                out.push(make_csharp_entry("operator", &name, child, source, parent));
            }
            "property_declaration" => {
                let name =
                    field_text(child, "name", source).unwrap_or_else(|| "<property>".into());
                out.push(make_csharp_entry("property", &name, child, source, parent));
            }
            "indexer_declaration" => {
                out.push(make_csharp_entry("indexer", "this[]", child, source, parent));
            }
            "event_declaration" | "event_field_declaration" => {
                let name = field_text(child, "name", source)
                    .or_else(|| first_csharp_declarator_name(child, source))
                    .unwrap_or_else(|| "<event>".into());
                out.push(make_csharp_entry("event", &name, child, source, parent));
            }
            "field_declaration" => {
                let name = first_csharp_declarator_name(child, source)
                    .unwrap_or_else(|| "<field>".into());
                out.push(make_csharp_entry("field", &name, child, source, parent));
            }
            "enum_member_declaration" => {
                let name = field_text(child, "name", source).unwrap_or_else(|| "<member>".into());
                out.push(make_csharp_entry("enum_member", &name, child, source, parent));
            }
            _ => {}
        }
    }
}

fn make_csharp_entry(
    kind: &str,
    name: &str,
    node: Node,
    source: &str,
    parent: Option<&str>,
) -> OutlineEntry {
    let sig = csharp_header_before_body(node, source);
    let mods = collect_csharp_modifiers(node, source);
    OutlineEntry {
        kind: kind.to_string(),
        name: name.to_string(),
        line: node.start_position().row + 1,
        end_line: node.end_position().row + 1,
        signature: sig,
        visibility: if mods.is_empty() { None } else { Some(mods) },
        parent: parent.map(ToOwned::to_owned),
    }
}

fn skeleton_csharp(rel: &str, source: &str) -> String {
    let lines_count = source.lines().count();
    let mut sb = String::new();
    sb.push_str(&format!("// {rel} ({lines_count} lines)\n"));
    let Some(tree) = parse_csharp(source) else {
        return sb;
    };
    let root = tree.root_node();

    let mut using_count = 0usize;
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        if child.kind() == "using_directive" {
            using_count += 1;
        }
    }
    if using_count > 0 {
        sb.push_str(&format!("// usings: {using_count} directives\n"));
    }

    append_csharp_skeleton_items(root, source, 0, &mut sb);
    sb.trim_end().to_string()
}

fn append_csharp_skeleton_items(node: Node, source: &str, indent: usize, sb: &mut String) {
    let pad = "    ".repeat(indent);
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        let s_line = child.start_position().row + 1;
        let e_line = child.end_position().row + 1;
        let span_lines = e_line.saturating_sub(s_line) + 1;

        match child.kind() {
            "preproc_if" | "preproc_elif" | "preproc_else" | "preproc_region" => {
                append_csharp_skeleton_items(child, source, indent, sb);
            }
            "global_statement" => {
                let mut gc = child.walk();
                for gchild in child.children(&mut gc) {
                    if gchild.kind() == "local_function_statement" {
                        let header = csharp_header_before_body(gchild, source);
                        let ls = gchild.start_position().row + 1;
                        let le = gchild.end_position().row + 1;
                        let lspan = le.saturating_sub(ls) + 1;
                        sb.push_str(&format!(
                            "{pad}{header}; // lines {ls}-{le} ({lspan} lines)\n"
                        ));
                    }
                }
            }
            "file_scoped_namespace_declaration" => {
                if let Some(name) = field_text(child, "name", source) {
                    sb.push_str(&format!("namespace {name};\n\n"));
                }
                append_csharp_skeleton_items(child, source, indent, sb);
            }
            "namespace_declaration" => {
                if let Some(name) = field_text(child, "name", source) {
                    sb.push_str(&format!("{pad}namespace {name}\n{pad}{{\n"));
                    if let Some(body) = child.child_by_field_name("body") {
                        append_csharp_skeleton_items(body, source, indent + 1, sb);
                    }
                    sb.push_str(&format!("{pad}}}\n\n"));
                }
            }
            "class_declaration"
            | "struct_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "enum_declaration" => {
                let header = csharp_header_before_body(child, source);
                if let Some(body) = child.child_by_field_name("body") {
                    sb.push_str(&format!(
                        "{pad}{header} // lines {s_line}-{e_line} ({span_lines} lines)\n{pad}{{\n"
                    ));
                    append_csharp_skeleton_items(body, source, indent + 1, sb);
                    sb.push_str(&format!("{pad}}}\n\n"));
                } else {
                    sb.push_str(&format!("{pad}{header}; // line {s_line}\n\n"));
                }
            }
            "method_declaration"
            | "constructor_declaration"
            | "destructor_declaration"
            | "operator_declaration"
            | "conversion_operator_declaration" => {
                let header = csharp_header_before_body(child, source);
                sb.push_str(&format!(
                    "{pad}{header}; // lines {s_line}-{e_line} ({span_lines} lines)\n"
                ));
            }
            "property_declaration" | "indexer_declaration" => {
                let header = csharp_header_before_body(child, source);
                sb.push_str(&format!("{pad}{header} {{ ... }} // line {s_line}\n"));
            }
            "field_declaration"
            | "event_field_declaration"
            | "event_declaration"
            | "delegate_declaration" => {
                let header = csharp_header_before_body(child, source);
                sb.push_str(&format!("{pad}{header}; // line {s_line}\n"));
            }
            "enum_member_declaration" => {
                sb.push_str(&format!("{pad}{},\n", compact_ws(node_text(child, source))));
            }
            _ => {}
        }
    }
}

// ---------------- AST Utilities ----------------

fn node_text<'a>(node: Node, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

fn field_text(node: Node, field: &str, source: &str) -> Option<String> {
    let child = node.child_by_field_name(field)?;
    let txt = compact_ws(node_text(child, source));
    if txt.is_empty() {
        None
    } else {
        Some(txt)
    }
}

fn find_child_text(node: Node, kind: &str, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == kind {
            return Some(compact_ws(node_text(child, source)));
        }
    }
    None
}

fn collect_csharp_modifiers(node: Node, source: &str) -> String {
    let mut mods = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "modifier" {
            mods.push(node_text(child, source).trim());
        }
    }
    mods.join(" ")
}

fn first_csharp_declarator_name(node: Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if child.kind() == "variable_declaration" {
            let mut vc = child.walk();
            for vchild in child.children(&mut vc) {
                if vchild.kind() == "variable_declarator" {
                    if let Some(name) = field_text(vchild, "name", source) {
                        return Some(name);
                    }
                    let mut dc = vchild.walk();
                    for dchild in vchild.children(&mut dc) {
                        if dchild.kind() == "identifier" {
                            return Some(compact_ws(node_text(dchild, source)));
                        }
                    }
                }
            }
        }
    }
    None
}

fn header_before_body(node: Node, source: &str, body_kinds: &[&str]) -> String {
    let start = node.start_byte();
    let mut end = node.end_byte();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if body_kinds.contains(&child.kind()) {
            end = child.start_byte();
            break;
        }
    }
    let slice = source.get(start..end).unwrap_or("");
    compact_ws(slice.trim_end_matches(';'))
}

fn csharp_header_before_body(node: Node, source: &str) -> String {
    let mut start = node.start_byte();
    let mut end = node.end_byte();
    let mut skipped_attrs = false;
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        if !skipped_attrs && child.kind() == "attribute_list" {
            start = child.end_byte();
            continue;
        }
        skipped_attrs = true;
        if matches!(
            child.kind(),
            "block"
                | "declaration_list"
                | "accessor_list"
                | "arrow_expression_clause"
                | "enum_member_declaration_list"
        ) {
            end = child.start_byte();
            break;
        }
    }
    let slice = source.get(start..end).unwrap_or("");
    compact_ws(slice.trim_end_matches(';'))
}

fn compact_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// UTF-8 safe character-based truncation (never panics on Cyrillic / multi-byte codepoints).
fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn clip_to_budget(s: &str, budget: Option<usize>) -> (String, bool) {
    let Some(max) = budget else {
        return (s.to_string(), false);
    };
    if max == 0 || s.len() <= max {
        return (s.to_string(), false);
    }
    let marker = "\n// ... skeleton clipped to budget";
    if max <= marker.len() {
        return (s.chars().take(max).collect(), true);
    }
    let keep = max - marker.len();
    let mut end = keep.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}{marker}", &s[..end]), true)
}
