//! TypeScript & Angular symbol/range edit resolution, position-aware AST/line-range patching,
//! and `oldText`-miss nearest-symbol hints.

use std::collections::HashMap;
use std::path::Path;

use rust_backend::uri::{is_inside_workspace, normalize_path, path_key, resolve_existing_file};

use crate::backend::TsWorkspaceBackend;
use crate::refactor::WorkingTsFile;
use crate::syntax::{is_tsx_or_jsx_file, parse_ts_declarations, TsDeclaration};

pub(crate) struct ResolvedTsEditTarget {
    pub full_path: std::path::PathBuf,
    pub line_range: Option<(usize, usize)>,
    pub span_lines: Option<(usize, usize)>,
    pub symbol_query: Option<String>,
    pub symbol_kind: Option<String>,
}

impl TsWorkspaceBackend {
    pub(crate) async fn resolve_ts_edit_target(
        &self,
        raw: &str,
        working: &HashMap<String, WorkingTsFile>,
    ) -> Result<ResolvedTsEditTarget, String> {
        let trimmed = raw.trim();

        // 1. Line range `file.ts:10-20` or `file.ts:10` (not `ts:...` and not `file::sym`).
        if !trimmed.starts_with("ts:") && !trimmed.contains("::") {
            if let Some((file_part, s, e)) = parse_ts_edit_line_range(trimmed) {
                if let Some(full) = self.resolve_working_or_disk_file(file_part, working) {
                    return Ok(ResolvedTsEditTarget {
                        full_path: full,
                        line_range: Some((s, e)),
                        span_lines: Some((s, e)),
                        symbol_query: None,
                        symbol_kind: None,
                    });
                }
            }
            // 2. Plain file path (disk or created earlier in the same batch).
            if let Some(full) = self.resolve_working_or_disk_file(trimmed, working) {
                return Ok(ResolvedTsEditTarget {
                    full_path: full,
                    line_range: None,
                    span_lines: None,
                    symbol_query: None,
                    symbol_kind: None,
                });
            }
        }

        // 3a. In-memory `<file>::<Symbol>` when `file` was already created/edited in `working`.
        if !trimmed.starts_with("ts:") {
            if let Some((file_part, sym_part)) = trimmed.split_once("::") {
                if let Some(full) = self.resolve_working_or_disk_file(file_part, working) {
                    let key = path_key(&full);
                    if let Some(wf) = working.get(&key) {
                        let decls = parse_ts_declarations(&wf.current, is_tsx_or_jsx_file(&full));
                        let found = find_ts_decl(&decls, sym_part.trim()).ok_or_else(|| {
                            format!("Edit target not found: '{trimmed}'.")
                        })?;
                        let qual = format_ts_decl_name(found);
                        return Ok(ResolvedTsEditTarget {
                            full_path: full,
                            line_range: None,
                            span_lines: Some((found.start_line, found.end_line)),
                            symbol_query: Some(qual),
                            symbol_kind: Some(found.kind.clone()),
                        });
                    }
                }
            }
        }

        // 3b. Disk / LSP symbol resolution (`ts:...`, `file::sym`, `Class.method`, bare symbol).
        let Some(sym) = self.resolve_symbol_target(trimmed).await else {
            return Err(format!("Edit target not found: '{trimmed}'."));
        };
        let key = path_key(&sym.full_path);
        if let Some(wf) = working.get(&key) {
            let decls = parse_ts_declarations(&wf.current, is_tsx_or_jsx_file(&sym.full_path));
            let query = sym
                .decl
                .as_ref()
                .map(format_ts_decl_name)
                .unwrap_or_else(|| sym.name.clone());
            if let Some(d) = find_ts_decl(&decls, &query) {
                return Ok(ResolvedTsEditTarget {
                    full_path: sym.full_path,
                    line_range: None,
                    span_lines: Some((d.start_line, d.end_line)),
                    symbol_query: Some(format_ts_decl_name(d)),
                    symbol_kind: Some(d.kind.clone()),
                });
            }
        }

        let (span_lines, symbol_query, symbol_kind) = match sym.decl {
            Some(ref d) => (
                Some((d.start_line, d.end_line)),
                Some(format_ts_decl_name(d)),
                Some(d.kind.clone()),
            ),
            None => (
                Some((sym.line, sym.line)),
                Some(sym.name.clone()),
                None,
            ),
        };
        Ok(ResolvedTsEditTarget {
            full_path: sym.full_path,
            line_range: None,
            span_lines,
            symbol_query,
            symbol_kind,
        })
    }

    fn resolve_working_or_disk_file(
        &self,
        raw: &str,
        working: &HashMap<String, WorkingTsFile>,
    ) -> Option<std::path::PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let candidate = Path::new(trimmed);
        let full = if candidate.is_absolute() {
            normalize_path(candidate)
        } else {
            normalize_path(&self.inner.workspace_root.join(candidate))
        };
        if is_inside_workspace(&self.inner.workspace_root, &full)
            && working.contains_key(&path_key(&full))
        {
            return Some(full);
        }
        resolve_existing_file(&self.inner.workspace_root, trimmed)
    }
}

pub(crate) fn parse_ts_edit_line_range(target: &str) -> Option<(&str, usize, usize)> {
    let idx = target.rfind(':')?;
    if idx <= 1 {
        return None;
    }
    let file_part = &target[..idx];
    let range_part = &target[idx + 1..];
    if let Some((a, b)) = range_part.split_once('-') {
        let s: usize = a.parse().ok()?;
        let e: usize = b.parse().ok()?;
        if s >= 1 && e >= s {
            return Some((file_part, s, e));
        }
    } else if let Ok(line) = range_part.parse::<usize>() {
        if line >= 1 {
            return Some((file_part, line, line));
        }
    }
    None
}

pub(crate) fn find_ts_decl<'a>(decls: &'a [TsDeclaration], query: &str) -> Option<&'a TsDeclaration> {
    let norm = query.trim().replace("::", ".");
    if let Some((owner, member)) = norm.rsplit_once('.') {
        let owner = owner.trim();
        let member = member.trim();
        if let Some(d) = decls.iter().find(|d| {
            d.name == member
                && d.container
                    .as_deref()
                    .is_some_and(|c| c.eq_ignore_ascii_case(owner))
        }) {
            return Some(d);
        }
    }
    decls.iter().find(|d| {
        d.name == norm
            || d.container
                .as_deref()
                .is_some_and(|c| format!("{c}.{}", d.name) == norm)
    })
}

fn format_ts_decl_name(d: &TsDeclaration) -> String {
    match &d.container {
        Some(c) if !c.is_empty() => format!("{c}.{}", d.name),
        _ => d.name.clone(),
    }
}

pub(crate) fn apply_ts_line_range_edit(
    full: &str,
    start_line: usize,
    end_line: usize,
    position: Option<&str>,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let pos = position.unwrap_or("replace");
    match pos {
        "replace" => apply_ts_line_range_replace(full, start_line, end_line, code, line_ending),
        "insert_after" | "after" => {
            let lines: Vec<&str> = full.lines().collect();
            if start_line == 0 || end_line < start_line || end_line > lines.len() {
                return Err(format!("Target line range {start_line}-{end_line} is out of bounds."));
            }
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            insert_after_lines(full, end_line, &block, line_ending)
        }
        "insert_before" | "before" => {
            let lines: Vec<&str> = full.lines().collect();
            if start_line == 0 || end_line < start_line || start_line > lines.len() {
                return Err(format!("Target line range {start_line}-{end_line} is out of bounds."));
            }
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            let (byte_start, _) = line_span_to_bytes(full, start_line, start_line)?;
            let mut out = String::with_capacity(full.len() + block.len() + 8);
            out.push_str(&full[..byte_start]);
            out.push_str(&block);
            out.push_str(line_ending);
            out.push_str(line_ending);
            out.push_str(&full[byte_start..]);
            Ok(out)
        }
        "add_member" | "append_member" | "append" => {
            insert_inside_ts_braced_block(full, start_line, end_line, code, line_ending)
        }
        other => Err(format!(
            "Unsupported edit position '{other}'. Use: replace, add_member, insert_before, insert_after."
        )),
    }
}

pub(crate) fn apply_ts_symbol_span_edit(
    full: &str,
    start_line: usize,
    end_line: usize,
    kind: &str,
    explicit_pos: Option<&str>,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = full.lines().collect();
    if start_line == 0 || start_line > lines.len() {
        return Err(format!("Target line {start_line} is out of bounds."));
    }
    let position = explicit_pos.unwrap_or(
        if matches!(kind, "class" | "interface" | "enum") {
            "add_member"
        } else {
            "replace"
        },
    );
    match position {
        "add_member" | "append_member" | "append" => {
            insert_inside_ts_braced_block(full, start_line, end_line, code, line_ending)
        }
        "insert_after" | "after" => {
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            insert_after_lines(full, end_line, &block, line_ending)
        }
        "insert_before" | "before" => {
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            let (byte_start, _) = line_span_to_bytes(full, start_line, start_line)?;
            let mut out = String::with_capacity(full.len() + block.len() + 8);
            out.push_str(&full[..byte_start]);
            out.push_str(&block);
            out.push_str(line_ending);
            out.push_str(line_ending);
            out.push_str(&full[byte_start..]);
            Ok(out)
        }
        "replace" => {
            let indent = leading_indent(lines[start_line - 1]);
            let block = reindent_block(code, &indent, line_ending);
            apply_ts_line_range_replace(full, start_line, end_line, &block, line_ending)
        }
        other => Err(format!(
            "Unsupported edit position '{other}'. Use: replace, add_member, insert_before, insert_after."
        )),
    }
}

fn apply_ts_line_range_replace(
    full: &str,
    start_line: usize,
    end_line: usize,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let (byte_start, byte_end) = line_span_to_bytes(full, start_line, end_line)?;
    let had_trailing_nl = full[byte_start..byte_end].ends_with('\n');
    let mut replacement = code
        .replace("\r\n", "\n")
        .replace('\n', line_ending)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if had_trailing_nl {
        replacement.push_str(line_ending);
    }
    let mut out = String::with_capacity(full.len() + replacement.len());
    out.push_str(&full[..byte_start]);
    out.push_str(&replacement);
    out.push_str(&full[byte_end..]);
    Ok(out)
}

fn insert_inside_ts_braced_block(
    full: &str,
    start_line: usize,
    end_line: usize,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = full.lines().collect();
    let end_idx = end_line.min(lines.len());
    if end_idx < start_line || start_line == 0 {
        return Err("Target block has no closing brace for position='add_member'.".to_string());
    }
    let close_line_text = lines[end_idx - 1];
    if !close_line_text.contains('}') {
        return Err(
            "Target declaration does not end with '}' for position='add_member'; use position='replace' or 'insert_after'."
                .to_string(),
        );
    }
    let outer_indent = leading_indent(lines[start_line - 1]);
    let member_indent = format!("{outer_indent}  ");
    let block = reindent_block(code, &member_indent, line_ending);

    if start_line == end_idx {
        // Single-line container such as `export class Empty {}`.
        let (line_start, line_end) = line_span_to_bytes(full, start_line, start_line)?;
        let line_slice = &full[line_start..line_end];
        let close_rel = line_slice.rfind('}').ok_or_else(|| {
            "Target block has no closing brace for position='add_member'.".to_string()
        })?;
        let abs_close = line_start + close_rel;
        let before_brace = full[line_start..abs_close].trim_end();
        let mut out = String::with_capacity(full.len() + block.len() + 16);
        out.push_str(&full[..line_start]);
        out.push_str(before_brace);
        out.push_str(line_ending);
        out.push_str(&block);
        out.push_str(line_ending);
        out.push_str(&outer_indent);
        out.push_str(&full[abs_close..]);
        return Ok(out);
    }

    let (close_byte_start, _) = line_span_to_bytes(full, end_idx, end_idx)?;
    let has_body_lines = (start_line..end_idx.saturating_sub(1))
        .any(|l| !lines[l].trim().is_empty());
    let prev_blank = end_idx >= 2 && lines[end_idx - 2].trim().is_empty();
    let prefix = if has_body_lines && !prev_blank {
        line_ending
    } else {
        ""
    };

    let mut out = String::with_capacity(full.len() + block.len() + 16);
    out.push_str(&full[..close_byte_start]);
    out.push_str(prefix);
    out.push_str(&block);
    out.push_str(line_ending);
    out.push_str(&full[close_byte_start..]);
    Ok(out)
}

fn insert_after_lines(
    full: &str,
    end_line: usize,
    block: &str,
    line_ending: &str,
) -> Result<String, String> {
    let (_, byte_end) = line_span_to_bytes(full, end_line, end_line)?;
    let needs_nl = byte_end == full.len() && !full.ends_with('\n');
    let mut out = String::with_capacity(full.len() + block.len() + 16);
    out.push_str(&full[..byte_end]);
    if needs_nl {
        out.push_str(line_ending);
    }
    out.push_str(line_ending);
    out.push_str(block);
    out.push_str(line_ending);
    out.push_str(&full[byte_end..]);
    Ok(out)
}

pub(crate) fn line_span_to_bytes(
    full: &str,
    start_line: usize,
    end_line: usize,
) -> Result<(usize, usize), String> {
    if start_line == 0 || end_line < start_line {
        return Err(format!("Invalid line span {start_line}-{end_line}."));
    }
    let mut current_line = 1usize;
    let mut start_byte: Option<usize> = None;
    let mut end_byte: Option<usize> = None;
    let mut offset = 0usize;
    for segment in full.split_inclusive('\n') {
        if current_line == start_line {
            start_byte = Some(offset);
        }
        offset += segment.len();
        if current_line == end_line {
            end_byte = Some(offset);
            break;
        }
        current_line += 1;
    }
    if start_byte.is_none() && current_line == start_line && offset == full.len() {
        start_byte = Some(full.len());
    }
    let s = start_byte.ok_or_else(|| format!("Start line {start_line} exceeds file line count."))?;
    let e = end_byte.unwrap_or(full.len());
    Ok((s, e))
}

fn leading_indent(line: &str) -> String {
    line.chars().take_while(|c| *c == ' ' || *c == '\t').collect()
}

fn reindent_block(raw_code: &str, target_indent: &str, line_ending: &str) -> String {
    let normalized = raw_code.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    let (Some(first), Some(last)) = (first, last) else {
        return String::new();
    };
    let slice = &lines[first..=last];
    let min_indent = slice
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.bytes().take_while(|b| *b == b' ' || *b == b'\t').count())
        .min()
        .unwrap_or(0);

    let mut out = String::new();
    for (idx, line) in slice.iter().enumerate() {
        if idx > 0 {
            out.push_str(line_ending);
        }
        if line.trim().is_empty() {
            continue;
        }
        out.push_str(target_indent);
        out.push_str(&line[min_indent.min(line.len())..]);
    }
    out
}

pub(crate) struct TsPatchContext<'a> {
    pub rel_file: &'a str,
    pub is_tsx: bool,
    pub span_lines: Option<(usize, usize)>,
    pub resolved_symbol: Option<&'a str>,
}

pub(crate) fn format_ts_old_text_miss_error(
    full: &str,
    ctx: &TsPatchContext<'_>,
    slice: &str,
    base_line_1based: usize,
    old_text: &str,
    line_hint: Option<usize>,
) -> String {
    let fuzzy_line = find_best_ts_fuzzy_line(slice, base_line_1based, old_text);
    let anchor_line = fuzzy_line
        .or(line_hint)
        .or_else(|| ctx.span_lines.map(|(s, _)| s));
    let nearest_sym = anchor_line
        .and_then(|ln| find_enclosing_ts_symbol(full, ctx.is_tsx, ln))
        .or_else(|| {
            if ctx.span_lines.is_some() {
                ctx.resolved_symbol.map(ToString::to_string)
            } else {
                None
            }
        })
        .unwrap_or_else(|| "<symbol>".to_string());
    let rel_file = ctx.rel_file;
    format!(
        "arguments.oldText was not found inside the target scope.\nTip: if you are replacing a whole symbol, use target=\"{rel_file}::{nearest_sym}\", position=\"replace\", code=... (no oldText needed)."
    )
}

fn find_enclosing_ts_symbol(full: &str, is_tsx: bool, line_1based: usize) -> Option<String> {
    let decls = parse_ts_declarations(full, is_tsx);
    let enclosing = decls
        .iter()
        .filter(|d| line_1based >= d.start_line && line_1based <= d.end_line)
        .min_by_key(|d| d.end_line.saturating_sub(d.start_line))?;
    Some(format_ts_decl_name(enclosing))
}

fn find_best_ts_fuzzy_line(slice: &str, base_line_1based: usize, old_text: &str) -> Option<usize> {
    let anchor = old_text
        .lines()
        .map(str::trim)
        .filter(|l| l.len() >= 4)
        .max_by_key(|l| l.len())
        .or_else(|| old_text.lines().map(str::trim).find(|l| !l.is_empty()))?;
    let anchor_tokens = extract_ts_tokens(anchor);
    if anchor_tokens.is_empty() {
        return None;
    }

    let mut best_idx: Option<usize> = None;
    let mut best_score = 0usize;
    for (idx, line) in slice.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_tokens = extract_ts_tokens(trimmed);
        if line_tokens.is_empty() {
            continue;
        }
        let overlap = anchor_tokens
            .iter()
            .filter(|t| line_tokens.iter().any(|lt| lt == *t))
            .count();
        let score = overlap * 100 / anchor_tokens.len().max(1);
        if score > best_score && overlap >= 1 {
            best_score = score;
            best_idx = Some(idx);
        }
    }
    let center = best_idx?;
    (best_score >= 35).then_some(base_line_1based + center)
}

fn extract_ts_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            if cur.len() >= 2 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 2 {
        out.push(cur);
    }
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tempfile::tempdir;

    use crate::backend::TsWorkspaceBackend;

    #[tokio::test]
    async fn ts_batch_edit_updates_component_ts_and_html_atomically_and_undoes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        tokio::fs::create_dir_all(root.join("src")).await.unwrap();
        tokio::fs::write(
            root.join("src/card.component.ts"),
            "export class CardComponent {\n  title = 'hi';\n}\n",
        )
        .await
        .unwrap();
        tokio::fs::write(
            root.join("src/card.component.html"),
            "<h1>{{ title }}</h1>\n",
        )
        .await
        .unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());
        let res = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "apply",
                    "arguments": {
                        "verify": false,
                        "autoImport": false,
                        "edits": [
                            {
                                "target": "src/card.component.ts::CardComponent",
                                "position": "add_member",
                                "code": "subtitle = 'world';"
                            },
                            {
                                "target": "src/card.component.html",
                                "oldText": "<h1>{{ title }}</h1>",
                                "newText": "<h1>{{ title }}</h1>\n<p>{{ subtitle }}</p>"
                            },
                            {
                                "target": "src/helper.ts",
                                "create": true,
                                "code": "export const VERSION = 1;"
                            }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(res.status, "ok", "batch edit failed: {}", res.summary);
        let ts_after = std::fs::read_to_string(root.join("src/card.component.ts")).unwrap();
        let html_after = std::fs::read_to_string(root.join("src/card.component.html")).unwrap();
        assert!(ts_after.contains("subtitle = 'world';"));
        assert!(html_after.contains("<p>{{ subtitle }}</p>"));
        assert!(root.join("src/helper.ts").exists());

        let undo = backend
            .handle_tool("refactor", json!({ "operation": "undo", "target": "" }))
            .await;
        assert_eq!(undo.status, "ok", "undo failed: {}", undo.summary);
        assert!(!root.join("src/helper.ts").exists());
        assert!(!std::fs::read_to_string(root.join("src/card.component.ts"))
            .unwrap()
            .contains("subtitle"));
    }

    #[tokio::test]
    async fn ts_mixed_batch_symbol_and_range_positions_and_old_text_miss_tip() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        tokio::fs::create_dir_all(root.join("src")).await.unwrap();
        let app_orig = "export class Greeter {\n  greet(name: string): string {\n    return `hi ${name}`;\n  }\n}\n\nexport function helper(x: number): number {\n  return x + 1;\n}\n";
        let range_orig = "export function ranged(v: number): number {\n  return v * 2;\n}\n";
        let other_orig = "export const FLAG = 'old';\n";
        tokio::fs::write(root.join("src/app.ts"), app_orig).await.unwrap();
        tokio::fs::write(root.join("src/range.ts"), range_orig).await.unwrap();
        tokio::fs::write(root.join("src/other.ts"), other_orig).await.unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());

        // 1. Mixed batch with NO top-level target: Class.method replace, add_member,
        //    function insert_before + insert_after, range replace + insert_after, and oldText/newText.
        let mixed_preview = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "preview",
                    "arguments": {
                        "verify": false,
                        "autoImport": false,
                        "edits": [
                            { "target": "src/app.ts::Greeter.greet", "position": "replace", "code": "greet(name: string): string {\n  return `hello ${name}`;\n}" },
                            { "target": "src/app.ts::Greeter", "position": "add_member", "code": "bye(): string {\n  return 'bye';\n}" },
                            { "target": "src/app.ts::helper", "position": "insert_before", "code": "export function beforeHelper(): number { return 0; }" },
                            { "target": "src/app.ts::helper", "position": "insert_after", "code": "export function afterHelper(): number { return 2; }" },
                            { "target": "src/range.ts:1-3", "position": "replace", "code": "export function ranged(v: number): number {\n  return v * 3;\n}" },
                            { "target": "src/range.ts:1-3", "position": "insert_after", "code": "export function extraRange(): number { return 9; }" },
                            { "target": "src/other.ts", "oldText": "'old'", "newText": "'new'" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(mixed_preview.status, "ok", "preview failed: {}", mixed_preview.summary);
        assert_eq!(std::fs::read_to_string(root.join("src/app.ts")).unwrap(), app_orig);
        assert_eq!(std::fs::read_to_string(root.join("src/range.ts")).unwrap(), range_orig);
        assert_eq!(std::fs::read_to_string(root.join("src/other.ts")).unwrap(), other_orig);

        let mixed_apply = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "apply",
                    "arguments": {
                        "verify": false,
                        "autoImport": false,
                        "edits": [
                            { "target": "src/app.ts::Greeter.greet", "position": "replace", "code": "greet(name: string): string {\n  return `hello ${name}`;\n}" },
                            { "target": "src/app.ts::Greeter", "position": "add_member", "code": "bye(): string {\n  return 'bye';\n}" },
                            { "target": "src/app.ts::helper", "position": "insert_before", "code": "export function beforeHelper(): number { return 0; }" },
                            { "target": "src/app.ts::helper", "position": "insert_after", "code": "export function afterHelper(): number { return 2; }" },
                            { "target": "src/range.ts:1-3", "position": "replace", "code": "export function ranged(v: number): number {\n  return v * 3;\n}" },
                            { "target": "src/range.ts:1-3", "position": "insert_after", "code": "export function extraRange(): number { return 9; }" },
                            { "target": "src/other.ts", "oldText": "'old'", "newText": "'new'" }
                        ]
                    }
                }),
            )
            .await;
        assert_eq!(mixed_apply.status, "ok", "apply failed: {}", mixed_apply.summary);

        let app_after = std::fs::read_to_string(root.join("src/app.ts")).unwrap();
        let range_after = std::fs::read_to_string(root.join("src/range.ts")).unwrap();
        let other_after = std::fs::read_to_string(root.join("src/other.ts")).unwrap();
        assert!(app_after.contains("  greet(name: string): string {\n    return `hello ${name}`;\n  }"), "{app_after}");
        assert!(app_after.contains("  bye(): string {"), "{app_after}");
        assert!(app_after.contains("beforeHelper") && app_after.contains("afterHelper"), "{app_after}");
        assert!(range_after.contains("v * 3") && range_after.contains("extraRange"), "{range_after}");
        assert!(other_after.contains("'new'"), "{other_after}");

        // 2. Range insert_before works
        let range_before = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "mode": "preview",
                    "arguments": {
                        "edits": [{ "target": "src/range.ts:1-3", "position": "insert_before", "code": "export function topRange(): number { return 1; }" }]
                    }
                }),
            )
            .await;
        assert_eq!(range_before.status, "ok", "range insert_before failed: {}", range_before.summary);

        // 3. oldText-miss tips: fuzzy match -> Greeter.greet, lineHint -> helper, unmatched -> <symbol>.
        let miss_fuzzy = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/app.ts",
                    "mode": "apply",
                    "arguments": { "oldText": "greet(name: number): string {\n  return `hi ${name}`;", "newText": "x" }
                }),
            )
            .await;
        assert_eq!(miss_fuzzy.status, "error");
        assert!(
            miss_fuzzy.summary.contains("Tip: if you are replacing a whole symbol, use target=\"src/app.ts::Greeter.greet\", position=\"replace\", code=... (no oldText needed)."),
            "expected fuzzy enclosing Greeter.greet tip:\n{}",
            miss_fuzzy.summary
        );

        let helper_line = app_after
            .lines()
            .position(|l| l.contains("export function helper"))
            .expect("helper line")
            + 1;
        let miss_hint = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/app.ts",
                    "mode": "apply",
                    "arguments": { "oldText": "COMPLETELY_UNMATCHED_XYZ", "newText": "x", "lineHint": helper_line }
                }),
            )
            .await;
        assert_eq!(miss_hint.status, "error");
        assert!(
            miss_hint.summary.contains("Tip: if you are replacing a whole symbol, use target=\"src/app.ts::helper\", position=\"replace\", code=... (no oldText needed)."),
            "expected lineHint enclosing helper tip:\n{}",
            miss_hint.summary
        );

        let miss_generic = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/other.ts",
                    "mode": "apply",
                    "arguments": { "oldText": "NO_MATCH_AT_ALL_999", "newText": "x" }
                }),
            )
            .await;
        assert_eq!(miss_generic.status, "error");
        assert!(
            miss_generic.summary.contains("Tip: if you are replacing a whole symbol, use target=\"src/other.ts::<symbol>\", position=\"replace\", code=... (no oldText needed)."),
            "expected generic tip:\n{}",
            miss_generic.summary
        );
    }
}
