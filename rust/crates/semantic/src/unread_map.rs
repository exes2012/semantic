//! Compact AST unread-symbol map and large-range escape hatch for truncated `read` calls.
//!
//! When a `read(range)` or `read(content)` response is truncated at the inline budget,
//! appending the unread top-level declarations right in the truncated response steers
//! agents directly to `read(target="file::sym", view="body")` (or a single `read_file`
//! call for verbatim full-file audits) instead of 4-17 sequential range-paging turns.

use std::path::Path;

use serde_json::{json, Value};

use crate::compact_read::{collapse_signature_one_line, line_in_ranges, rust_cfg_test_line_ranges};
use crate::syntax::extract_file_declarations;

/// Reserved character allowance at the bottom of a truncated inline `read` response
/// so the `UNREAD SYMBOLS` map + hint stay comfortably below the client spill ceiling.
pub const UNREAD_MAP_RESERVE_CHARS: usize = 1_400;

/// Ceiling for explicit `view="content"` full-file reads (matches Antigravity's 1-turn
/// `read_file` ceiling of ~46 KB / 800 lines, avoiding 4-11 turn range-paging chains).
pub const EXPLICIT_CONTENT_MAX_CHARS: usize = 44_000;
pub const EXPLICIT_CONTENT_MAX_LINES: usize = 800;

/// Extracts a compact list of unread top-level symbols starting at or after `unread_start_line`
/// (up to `requested_end_line`), skipping `#[cfg(test)]` blocks when `exclude_tests` is set.
pub fn build_unread_symbols(
    path: &Path,
    source: &str,
    unread_start_line: usize,
    requested_end_line: usize,
    exclude_tests: bool,
) -> (Vec<Value>, usize) {
    let Some((_, decls)) = extract_file_declarations(path, source) else {
        return (Vec::new(), 0);
    };
    let skip_ranges = if exclude_tests
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rs"))
    {
        rust_cfg_test_line_ranges(source)
    } else {
        Vec::new()
    };

    let mut all_unread = Vec::new();
    for d in decls {
        // Keep top-level declarations (skip nested methods inside impl/class so map stays dense).
        if d.parent.is_some() {
            continue;
        }
        if d.end_line < unread_start_line || d.line > requested_end_line {
            continue;
        }
        if !skip_ranges.is_empty() && line_in_ranges(d.line, &skip_ranges).is_some() {
            continue;
        }
        all_unread.push(d);
    }

    let total_unread = all_unread.len();
    let max_entries = 12usize;
    let mut items = Vec::with_capacity(total_unread.min(max_entries));
    for d in all_unread.into_iter().take(max_entries) {
        let sig = collapse_signature_one_line(&d.signature, 78);
        items.push(json!({
            "kind": d.kind,
            "name": d.name,
            "line": d.line,
            "endLine": d.end_line,
            "signature": sig,
        }));
    }
    (items, total_unread)
}

/// Renders the truncation footer, unread AST symbol map, and jump/1-call full-read hint
/// inside `render_read` when `data["truncated"] == true`.
pub fn append_truncated_read_footer(data: &Value, out: &mut String) {
    let path = data.get("path").and_then(Value::as_str).unwrap_or("");
    let abs_path = data.get("absPath").and_then(Value::as_str).unwrap_or("");
    let next_start = data.get("nextStartLine").and_then(Value::as_u64);
    let total_lines = data.get("totalLines").and_then(Value::as_u64).unwrap_or(0);
    let requested_end = data
        .get("requestedEndLine")
        .and_then(Value::as_u64)
        .unwrap_or(total_lines);

    if let Some(ns) = next_start {
        let unread_lines = requested_end.saturating_sub(ns).saturating_add(1);
        out.push_str(&format!(
            "\n... [truncated at inline budget; {unread_lines} line(s) unread; continue with startLine={ns}]"
        ));
    } else {
        out.push_str("\n... [truncated at inline budget; pass larger budget or narrow range]");
    }

    let mut first_jump_sym: Option<String> = None;
    if let Some(unread) = data.get("unreadSymbols").and_then(Value::as_array) {
        if !unread.is_empty() {
            let total_unread = data
                .get("unreadSymbolsTotal")
                .and_then(Value::as_u64)
                .unwrap_or(unread.len() as u64) as usize;
            let range_lbl = match next_start {
                Some(ns) if requested_end >= ns => format!("L{ns}-{requested_end}"),
                _ => "remaining".to_string(),
            };
            out.push_str(&format!("\nUNREAD SYMBOLS ({range_lbl}):"));
            let mut used = 0usize;
            let mut shown = 0usize;
            for item in unread {
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let line = item.get("line").and_then(Value::as_u64).unwrap_or(0);
                let end_line = item.get("endLine").and_then(Value::as_u64).unwrap_or(line);
                if first_jump_sym.is_none() && !name.is_empty() && kind != "impl" {
                    first_jump_sym = Some(name.to_string());
                }
                let entry = format!("  L{line}-{end_line} {kind} {name}");
                if used + entry.len() + 1 > 900 && shown > 0 {
                    break;
                }
                out.push('\n');
                out.push_str(&entry);
                used += entry.len() + 1;
                shown += 1;
            }
            if total_unread > shown {
                out.push_str(&format!("\n  ... (+{} more unread symbol(s))", total_unread - shown));
            }
        }
    }

    let mut hints: Vec<String> = Vec::new();
    if let (Some(sym), false) = (first_jump_sym, path.is_empty()) {
        hints.push(format!("jump via read(\"{path}::{sym}\", view=\"body\")"));
    }
    if let Some(ns) = next_start {
        if requested_end.saturating_sub(ns) >= 120 && !abs_path.is_empty() {
            let full_end = requested_end.min(ns.saturating_add(799));
            hints.push(format!(
                "OR 1-shot verbatim read via read_file(\"{abs_path}\", StartLine={ns}, EndLine={full_end})"
            ));
        }
    }
    if !hints.is_empty() {
        out.push_str(&format!("\nTIP: {}", hints.join(" | ")));
    }
}
