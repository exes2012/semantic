use std::collections::BTreeMap;

use serde_json::Value;

use crate::types::AgentResult;

/// Renders an `AgentResult` into a dense, human/LLM-friendly plain-text format (~2.5-4x smaller
/// than JSON) while preserving all handles, file paths, lines, signatures, bodies, hints, and paging.
pub fn render_compact(tool: &str, res: &AgentResult) -> String {
    let mut out = String::new();
    let tag = res.status.to_ascii_uppercase();
    out.push_str(&format!("{tag}: {}", res.summary));
    append_degraded_tag(tool, res, &mut out);
    if let Some(ws) = res
        .data
        .as_ref()
        .and_then(|d| d.get("workspaceRoot"))
        .and_then(Value::as_str)
    {
        out.push_str(&format!(" [ws: {ws}]"));
    }
    if let Some(ver) = res.version.as_ref() {
        if let Some(doc_v) = ver.get("document").and_then(Value::as_str) {
            out.push_str(&format!(" [ver: {doc_v}]"));
        } else if let Some(sym_v) = ver.get("symbol").and_then(Value::as_str) {
            out.push_str(&format!(" [ver: {sym_v}]"));
        }
    }

    if let Some(data) = res.data.as_ref() {
        match tool {
            "search" => render_search(data, &mut out),
            "read" => render_read(data, &mut out),
            "verify" => render_verify(data, &mut out),
            "refactor" | "cleanup" => render_refactor(data, &mut out),
            "build" => render_build(data, res.artifact.as_deref(), &mut out),
            "workspace" => render_workspace(data, &mut out),
            "context" => render_context(data, &mut out),
            _ => render_fallback_json(data, &mut out),
        }
        append_degraded_notice(res.degraded, data, &mut out);
        crate::bg_verify_hook::append_bg_verify_notice(data, &mut out);
    } else if let Some(artifact) = res.artifact.as_deref() {
        out.push_str(&format!("\nLOG: {artifact}"));
    }

    if let Some(next) = res.next.as_ref() {
        if !next.is_empty() {
            out.push_str("\nNEXT:");
            for step in next {
                out.push_str(&format!("\n  - {step}"));
            }
        }
    }
    out
}

fn render_search(data: &Value, out: &mut String) {
    // 0. Batch search (`queries: [...]`)
    if data.get("batch").and_then(Value::as_bool) == Some(true) {
        if let Some(items) = data.get("items").and_then(Value::as_array) {
            for (idx, entry) in items.iter().enumerate() {
                let query = entry.get("query").and_then(Value::as_str).unwrap_or("?");
                let kind = entry.get("kind").and_then(Value::as_str).filter(|k| !k.is_empty());
                let status = entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
                    .to_ascii_uppercase();
                let summary = entry.get("summary").and_then(Value::as_str).unwrap_or("");
                match kind {
                    Some(k) if !summary.starts_with("auto:") => {
                        out.push_str(&format!("\n=== [{}] {query} [{k}] ({status}: {summary}) ===", idx + 1));
                    }
                    _ => {
                        out.push_str(&format!("\n=== [{}] {query} ({status}: {summary}) ===", idx + 1));
                    }
                }
                if let Some(inner) = entry.get("data") {
                    if !inner.is_null() && inner.get("budgetSkipped").and_then(Value::as_bool) != Some(true) {
                        render_search(inner, out);
                    }
                }
            }
        }
        if data.get("truncated").and_then(Value::as_bool) == Some(true) {
            out.push_str("\n... [batch search budget truncated]");
        }
        return;
    }

    let Some(items) = data.get("items").and_then(Value::as_array) else {
        render_fallback_json(data, out);
        return;
    };
    if items.is_empty() {
        if let Some(macro_hits) = data.get("macroTextHits").and_then(Value::as_array) {
            if !macro_hits.is_empty() {
                out.push_str("\nMACRO / TEXT CANDIDATES (cold syntax index cannot expand macros):");
                for h in macro_hits.iter().take(10) {
                    let f = h.get("file").and_then(Value::as_str).unwrap_or("");
                    let l = h.get("line").and_then(Value::as_u64).unwrap_or(0);
                    let snip = h.get("snippet").and_then(Value::as_str).unwrap_or("");
                    let tag = if h.get("inMacro").and_then(Value::as_bool) == Some(true) {
                        " [macro]"
                    } else {
                        ""
                    };
                    out.push_str(&format!("\n  {f}:{l}{tag}: {snip}"));
                }
            }
        }
        append_paging_footer(data, out);
        return;
    }

    // 1. File search: array of path strings or `{ "file": "..." }`
    if items[0].is_string()
        || (items[0].get("file").is_some()
            && items[0].get("line").is_none()
            && items[0].get("name").is_none())
    {
        for item in items {
            if let Some(s) = item.as_str().or_else(|| item.get("file").and_then(Value::as_str)) {
                out.push('\n');
                out.push_str(s);
            }
        }
        append_paging_footer(data, out);
        return;
    }

    // 2. Text / regex search: `{ file, line, text, contextBefore?, contextAfter? }` -> group by file!
    if items[0].get("text").is_some() && items[0].get("name").is_none() {
        let mut by_file: Vec<(String, Vec<&Value>)> = Vec::new();
        let mut index_map: BTreeMap<String, usize> = BTreeMap::new();
        for item in items {
            let file = item
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if let Some(&idx) = index_map.get(&file) {
                by_file[idx].1.push(item);
            } else {
                let idx = by_file.len();
                index_map.insert(file.clone(), idx);
                by_file.push((file, vec![item]));
            }
        }
        let mut shown = 0usize;
        let mut capped = false;
        let max_search_chars = crate::client_budget::current_budget().search;
        'outer: for (file, hits) in by_file {
            if out.len() > max_search_chars && shown > 0 {
                capped = true;
                break;
            }
            out.push('\n');
            out.push_str(&file);
            for h in hits {
                if out.len() > max_search_chars && shown > 0 {
                    capped = true;
                    break 'outer;
                }
                if let Some(before) = h.get("contextBefore").and_then(Value::as_array) {
                    for b in before {
                        if let Some(s) = b.as_str() {
                            out.push_str(&format!("\n  | {s}"));
                        }
                    }
                }
                let line = h.get("line").and_then(Value::as_u64).unwrap_or(0);
                let text = h.get("text").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("\n  {line}: {text}"));
                if let Some(after) = h.get("contextAfter").and_then(Value::as_array) {
                    for a in after {
                        if let Some(s) = a.as_str() {
                            out.push_str(&format!("\n  | {s}"));
                        }
                    }
                }
                shown += 1;
            }
        }
        if capped {
            let total = data.get("total").and_then(Value::as_u64).unwrap_or(items.len() as u64);
            let offset = data.get("offset").and_then(Value::as_u64).unwrap_or(0);
            out.push_str(&format!(
                "\n... [inline cap reached at {shown}/{total}; narrow path or page with offset={}]",
                offset + shown as u64
            ));
        } else {
            append_paging_footer(data, out);
        }
        return;
    }

    // 3. Symbol search: preserve relevance rank, collapse consecutive identical file headers.
    let mut last_file: Option<&str> = None;
    for item in items {
        let file = item.get("file").and_then(Value::as_str).unwrap_or("");
        if !file.is_empty() && last_file != Some(file) {
            out.push('\n');
            out.push_str(file);
            last_file = Some(file);
        }
        let line = item.get("line").and_then(Value::as_u64).unwrap_or(0);
        let handle = item
            .get("handle")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let sig = item
            .get("signature")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        let display = sig.unwrap_or(name);

        out.push_str(&format!("\n  :{line}"));
        if !handle.is_empty() {
            out.push_str(&format!(" [{handle}]"));
        }
        if !kind.is_empty() {
            out.push_str(&format!(" {kind} |"));
        }
        out.push(' ');
        out.push_str(display);

        if let Some(parts) = item.get("parts").and_then(Value::as_array) {
            let pstrs: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            if pstrs.len() > 1 {
                out.push_str(&format!("\n    parts: {}", pstrs.join(", ")));
            }
        }
        if let Some(members) = item.get("members").and_then(Value::as_array) {
            let mstrs: Vec<&str> = members.iter().filter_map(Value::as_str).collect();
            if !mstrs.is_empty() {
                out.push_str(&format!("\n    members: {}", mstrs.join("; ")));
            }
        }
        if let Some(snippet) = item
            .get("snippet")
            .or_else(|| item.get("body"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            for sline in snippet.lines() {
                out.push_str(&format!("\n    | {sline}"));
            }
        }
    }
    append_paging_footer(data, out);
}

fn render_read(data: &Value, out: &mut String) {
    // 0. Session working-set dedup receipt or dropped-payload error (summary already explains everything cleanly).
    if data.get("dedup").and_then(Value::as_bool) == Some(true)
        || data.get("clientPayloadDropped").and_then(Value::as_bool) == Some(true)
    {
        return;
    }

    // 1. Batch read (`targets: [...]`)
    if data.get("batch").and_then(Value::as_bool) == Some(true) {
        if let Some(items) = data.get("items").and_then(Value::as_array) {
            for (idx, entry) in items.iter().enumerate() {
                let target = entry.get("target").and_then(Value::as_str).unwrap_or("?");
                let status = entry
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("ok")
                    .to_ascii_uppercase();
                let summary = entry.get("summary").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("\n=== [{}] {target} ({status}: {summary}) ===", idx + 1));
                if let Some(inner) = entry.get("data") {
                    if !inner.is_null() {
                        render_read(inner, out);
                    }
                }
            }
        }
        if data.get("truncated").and_then(Value::as_bool) == Some(true) {
            out.push_str("\n... [batch budget truncated]");
        }
        return;
    }

    // 1b. Pre-rendered investigation view / artifact pass-through
    if data.get("investigation").and_then(Value::as_bool) == Some(true) {
        if let Some(content) = data.get("content").and_then(Value::as_str) {
            out.push('\n');
            out.push_str(content.trim_end());
            return;
        }
    }

    // 2. Direct code / range / body / skeleton string
    if let Some(skel) = data.get("skeleton").and_then(Value::as_str) {
        out.push('\n');
        out.push_str(skel.trim_end());
        return;
    }
    if let Some(content) = data.get("content").and_then(Value::as_str) {
        if let Some(passport) = data.get("_readGuidancePassport").and_then(Value::as_str) {
            out.push('\n');
            out.push_str(passport);
        }
        out.push('\n');
        out.push_str(content.trim_end());
        if data.get("truncated").and_then(Value::as_bool) == Some(true) {
            crate::unread_map::append_truncated_read_footer(data, out);
        }
        if let Some(paging) = data.get("_readGuidancePaging").and_then(Value::as_str) {
            out.push('\n');
            out.push_str(paging);
        }
        return;
    }
    if let Some(body) = data.get("body").and_then(Value::as_str) {
        if let Some(sig) = data.get("signature").and_then(Value::as_str) {
            let file = data.get("filePath").or_else(|| data.get("file")).and_then(Value::as_str).unwrap_or("");
            let s = data.get("startLine").and_then(Value::as_u64).unwrap_or(0);
            let e = data.get("endLine").and_then(Value::as_u64).unwrap_or(0);
            if !file.is_empty() && s > 0 {
                out.push_str(&format!("\n{file}:{s}-{e} | {sig}"));
            } else {
                out.push_str(&format!("\n{sig}"));
            }
        }
        out.push('\n');
        out.push_str(body.trim_end());
        return;
    }

    // 3. Single symbol signature view
    if data.get("signature").is_some()
        && data.get("items").is_none()
        && data.get("declarations").is_none()
    {
        let file = data
            .get("file")
            .or_else(|| data.get("filePath"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let line = data
            .get("line")
            .or_else(|| data.get("startLine"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let end_line = data.get("endLine").and_then(Value::as_u64);
        let handle = data
            .get("handle")
            .or_else(|| data.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let sig = data.get("signature").and_then(Value::as_str).unwrap_or("");
        if !file.is_empty() {
            match end_line {
                Some(e) if e > line => out.push_str(&format!("\n{file}:{line}-{e}")),
                _ => out.push_str(&format!("\n{file}:{line}")),
            }
        }
        if !handle.is_empty() {
            out.push_str(&format!(" [{handle}]"));
        }
        if !sig.is_empty() {
            out.push_str(&format!("\n{sig}"));
        }
        if let Some(hover) = data.get("hover").and_then(Value::as_str) {
            if !hover.is_empty() && !hover.contains(sig) {
                out.push_str(&format!("\nhover: {}", compact_one_line(hover, 240)));
            }
        }
        if let Some(members) = data.get("members").and_then(Value::as_array) {
            if !members.is_empty() {
                out.push_str("\nmembers:");
                for m in members {
                    if let Some(s) = m.as_str() {
                        out.push_str(&format!("\n  {s}"));
                    }
                }
            }
        }
        return;
    }

    // 4. File outline (`declarations` or array of outline entries or `{ items: [...] }` with `mode`)
    if let Some(decls) = data
        .get("declarations")
        .and_then(Value::as_array)
        .or_else(|| data.as_array())
    {
        if let Some(passport) = data.get("_readGuidancePassport").and_then(Value::as_str) {
            out.push('\n');
            out.push_str(passport);
        }
        render_outline_entries(decls, out);
        append_paging_footer(data, out);
        return;
    }
    if data.get("mode").is_some() {
        if let Some(items) = data.get("items").and_then(Value::as_array) {
            if let Some(passport) = data.get("_readGuidancePassport").and_then(Value::as_str) {
                out.push('\n');
                out.push_str(passport);
            }
            render_outline_entries(items, out);
            append_paging_footer(data, out);
            return;
        }
    }

    // 5. Diagnostics view inside `read(view="diagnostics")`
    if data.get("diagnostics").is_some() {
        render_verify(data, out);
        return;
    }

    // 6. Graph / list views (`references`, `implementations`, `callers`, `callees`, `members`, `hierarchy`, C# type `outline`)
    if let Some(items) = data.get("items").and_then(Value::as_array) {
        if let Some(passport) = data.get("_readGuidancePassport").and_then(Value::as_str) {
            out.push('\n');
            out.push_str(passport);
        }
        if let Some(parts) = data.get("parts").and_then(Value::as_array) {
            let pstrs: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            if pstrs.len() > 1 {
                out.push_str(&format!("\nparts: {}", pstrs.join(", ")));
            }
        }
        if items.is_empty() {
            append_paging_footer(data, out);
            return;
        }
        render_graph_items(items, out);
        append_paging_footer(data, out);
        if data.get("bodyTruncated").and_then(Value::as_bool) == Some(true)
            || data
                .get("truncationReason")
                .and_then(Value::as_str)
                .is_some_and(|r| r.contains("budget"))
        {
            out.push_str("\n... [bodies capped by budget; pass larger budget or read specific target]");
        }
        return;
    }

    render_fallback_json(data, out);
}

fn render_outline_entries(entries: &[Value], out: &mut String) {
    let max_outline_chars = crate::client_budget::current_budget().outline;
    let total = entries.len();
    for (idx, d) in entries.iter().enumerate() {
        if idx > 0 && out.len() >= max_outline_chars {
            out.push_str(&format!(
                "\n... [outline capped at inline budget ({idx}/{total}); pass offset={idx} or limit to continue]"
            ));
            break;
        }
        let lines = d
            .get("lines")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                let s = d
                    .get("startLine")
                    .or_else(|| d.get("line"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let e = d.get("endLine").and_then(Value::as_u64).unwrap_or(s);
                if e > s {
                    format!("{s}-{e}")
                } else {
                    format!("{s}")
                }
            });
        let handle = d
            .get("handle")
            .or_else(|| d.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        // Omit verbose path-bearing handles (`rs:path:line:col:name`, `ts:path:line:col:name`) inside
        // file-level outline lines because the file path is already in the header (saves ~70-100 bytes/line).
        let show_handle = !handle.is_empty()
            && !handle.starts_with("rs:")
            && !handle.starts_with("ts:")
            && !handle.contains("::rs:")
            && !handle.contains("::ts:");
        let kind = d.get("kind").and_then(Value::as_str).unwrap_or("");
        let sig_raw = d
            .get("signature")
            .or_else(|| d.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let sig = crate::compact_read::collapse_signature_one_line(sig_raw, 160);
        out.push_str(&format!("\nL{lines}"));
        if show_handle {
            out.push_str(&format!(" [{handle}]"));
        }
        if !kind.is_empty() {
            out.push_str(&format!(" {kind} |"));
        }
        out.push(' ');
        out.push_str(&sig);
        if let Some(members) = d.get("members").and_then(Value::as_array) {
            let mstrs: Vec<&str> = members.iter().filter_map(Value::as_str).take(15).collect();
            if !mstrs.is_empty() {
                let extra = if members.len() > mstrs.len() {
                    format!(" (+{} more)", members.len() - mstrs.len())
                } else {
                    String::new()
                };
                out.push_str(&format!("\n  fields: {}{extra}", mstrs.join(", ")));
            }
        }
    }
}

fn render_graph_items(items: &[Value], out: &mut String) {
    // Partition production hits ahead of test hits while keeping relative order intact,
    // so test spam never pushes production callers/references past the inline cap.
    let mut prod: Vec<&Value> = Vec::new();
    let mut tests: Vec<&Value> = Vec::new();
    for item in items {
        let file = item.get("file").and_then(Value::as_str).unwrap_or("");
        if !file.is_empty() && crate::fast_search::is_strict_test_path(file) {
            tests.push(item);
        } else {
            prod.push(item);
        }
    }

    let collapse_repeats = items.len() > 12;
    let start_len = out.len();
    let mut capped = false;
    let mut shown = 0usize;

    render_graph_slice(&prod, collapse_repeats, start_len, &mut shown, &mut capped, out);
    if !tests.is_empty() && !capped {
        if !prod.is_empty() {
            out.push_str(&format!("\n--- tests ({}) ---", tests.len()));
        }
        render_graph_slice(&tests, collapse_repeats, start_len, &mut shown, &mut capped, out);
    }
    if capped {
        out.push_str(&format!(
            "\n... [graph output capped at {shown}/{} item(s) to stay inline; narrow limit/offset]",
            items.len()
        ));
    }
}

fn render_graph_slice(
    items: &[&Value],
    collapse_repeats: bool,
    start_len: usize,
    shown: &mut usize,
    capped: &mut bool,
    out: &mut String,
) {
    // Group items by file while preserving first-seen file order.
    let mut by_file: Vec<(&str, Vec<&Value>)> = Vec::new();
    let mut file_idx: BTreeMap<&str, usize> = BTreeMap::new();
    for &item in items {
        let file = item.get("file").and_then(Value::as_str).unwrap_or("");
        if let Some(&idx) = file_idx.get(file) {
            by_file[idx].1.push(item);
        } else {
            let idx = by_file.len();
            file_idx.insert(file, idx);
            by_file.push((file, vec![item]));
        }
    }

    let max_graph_chars = crate::client_budget::current_budget().graph;
    for (file, group) in by_file {
        if *shown > 0 && out.len().saturating_sub(start_len) > max_graph_chars {
            *capped = true;
            return;
        }
        if !file.is_empty() {
            out.push('\n');
            out.push_str(file);
        }

        // Collapse noisy per-file floods (>5 hits in one file when total items > 12) to 3 examples + line summary.
        let show_limit = if collapse_repeats && !file.is_empty() && group.len() > 5 {
            3
        } else {
            group.len()
        };

        for item in group.iter().take(show_limit) {
            if *shown > 0 && out.len().saturating_sub(start_len) > max_graph_chars {
                *capped = true;
                return;
            }
            render_single_graph_item(item, out);
            *shown += 1;
        }
        if group.len() > show_limit {
            let extra_lines: Vec<String> = group[show_limit..]
                .iter()
                .filter_map(|it| it.get("line").and_then(Value::as_u64))
                .take(10)
                .map(|l| format!(":{l}"))
                .collect();
            let hidden = group.len() - show_limit;
            let suffix = if extra_lines.is_empty() {
                String::new()
            } else {
                let dots = if hidden > extra_lines.len() { ", …" } else { "" };
                format!(" ({}{dots})", extra_lines.join(", "))
            };
            out.push_str(&format!("\n  ... (+{hidden} more hit(s) in this file{suffix})"));
            *shown += hidden;
        }
    }
}

fn render_single_graph_item(item: &Value, out: &mut String) {
    let line = item.get("line").and_then(Value::as_u64);
    let end_line = item.get("endLine").and_then(Value::as_u64);
    let handle = item
        .get("handle")
        .or_else(|| item.get("containingHandle"))
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = item
        .get("name")
        .or_else(|| item.get("containingSymbol"))
        .or_else(|| item.get("enclosing"))
        .and_then(Value::as_str)
        .map(shorten_symbol_display);
    let text = item
        .get("text")
        .or_else(|| item.get("snippet"))
        .or_else(|| item.get("signature"))
        .and_then(Value::as_str)
        .unwrap_or("");

    out.push_str("\n  ");
    if let Some(l) = line {
        match end_line {
            Some(e) if e > l => out.push_str(&format!(":{l}-{e}")),
            _ => out.push_str(&format!(":{l}")),
        }
    }
    if !handle.is_empty() {
        out.push_str(&format!(" [{handle}]"));
    }
    if let Some(ref n) = name {
        if !n.is_empty() && (text.is_empty() || !text.contains(n.as_str())) {
            out.push_str(&format!(" {n}"));
        }
    }
    if item.get("external").and_then(Value::as_bool) == Some(true) {
        out.push_str(" [ext]");
    }
    if !text.is_empty() {
        out.push_str(" | ");
        if let Some(acc) = item.get("accessibility").and_then(Value::as_str) {
            let acc_lower = acc.to_ascii_lowercase();
            if matches!(acc_lower.as_str(), "public" | "internal" | "private" | "protected")
                && !text.starts_with(&acc_lower)
            {
                out.push_str(&acc_lower);
                out.push(' ');
            }
        }
        out.push_str(text);
    }

    // C# `calls`: ["43: code..."]
    if let Some(calls) = item.get("calls").and_then(Value::as_array) {
        for c in calls {
            if let Some(s) = c.as_str() {
                out.push_str(&format!("\n    call {s}"));
            }
        }
    }
    // Rust `callSites`: [{ line, col, snippet }]
    if let Some(sites) = item.get("callSites").and_then(Value::as_array) {
        for s in sites {
            let cl = s.get("line").and_then(Value::as_u64).unwrap_or(0);
            let sn = s.get("snippet").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("\n    call :{cl}: {sn}"));
        }
    }
    if let Some(same_line) = item.get("sameBodyAsLine").and_then(Value::as_u64) {
        out.push_str(&format!("\n    (same enclosing body as :{same_line})"));
    }
    if let Some(body) = item.get("body").and_then(Value::as_str) {
        for bline in body.lines() {
            out.push_str(&format!("\n    {bline}"));
        }
    }
    if let Some(ctx) = item.get("context").and_then(Value::as_str) {
        for cline in ctx.lines() {
            out.push_str(&format!("\n    {cline}"));
        }
    }
}

fn render_verify(data: &Value, out: &mut String) {
    // Multi-unit verify fanout: `{ items: [{ alias, status, summary, result }] }`
    if let Some(items) = data.get("items").and_then(Value::as_array) {
        if items.first().is_some_and(|i| i.get("alias").is_some()) {
            for entry in items {
                let alias = entry.get("alias").and_then(Value::as_str).unwrap_or("?");
                let summary = entry.get("summary").and_then(Value::as_str).unwrap_or("");
                out.push_str(&format!("\n[{alias}] {summary}"));
                if let Some(inner) = entry.get("result") {
                    render_verify(inner, out);
                }
            }
            return;
        }
    }

    // C# shape: `{ diagnostics: { items: ["E CS1061 ..."], returned, total, truncated, nextOffset }, hints?: [...] }`
    if let Some(diags_obj) = data.get("diagnostics") {
        if let Some(items) = diags_obj.get("items").and_then(Value::as_array) {
            let is_clean = items.is_empty()
                || (items.len() == 1 && items[0].as_str() == Some("No errors or warnings."));
            if is_clean {
                out.push_str("\nNo errors or warnings.");
            } else {
                for item in items {
                    if let Some(s) = item.as_str() {
                        out.push('\n');
                        out.push_str(s);
                    }
                }
            }
            append_paging_footer(diags_obj, out);
        }
        append_hints(data, out);
        return;
    }

    // Rust shape: `{ items: [{ file, line, col, severity, code, message }], errors, warnings, hints?: [...] }`
    if let Some(items) = data.get("items").and_then(Value::as_array) {
        for d in items {
            let sev = d
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("Error");
            let sev_tag = sev.chars().next().unwrap_or('E');
            let code = d.get("code").and_then(Value::as_str).unwrap_or("");
            let file = d.get("file").and_then(Value::as_str).unwrap_or("");
            let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
            let col = d.get("col").and_then(Value::as_u64).unwrap_or(0);
            let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("\n{sev_tag}"));
            if !code.is_empty() {
                out.push_str(&format!(" {code}"));
            }
            out.push_str(&format!(" {file}:{line}:{col}: {msg}"));
        }
        append_paging_footer(data, out);
        append_hints(data, out);
        return;
    }

    render_fallback_json(data, out);
}

fn render_refactor(data: &Value, out: &mut String) {
    if let Some(tx) = data.get("transaction").and_then(Value::as_str) {
        out.push_str(&format!("\ntransaction: {tx}"));
    }
    if let Some(undo) = data.get("undoId").and_then(Value::as_str) {
        out.push_str(&format!("\nundoId: {undo}"));
    }

    let files_arr = data
        .get("files")
        .and_then(Value::as_array)
        .or_else(|| {
            data.get("receipt")
                .and_then(|r| r.get("files"))
                .and_then(Value::as_array)
        });
    if let Some(files) = files_arr {
        let names: Vec<&str> = files.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            out.push_str(&format!("\nfiles: {}", names.join(", ")));
        }
    }

    if let Some(added) = data.get("addedImports").and_then(Value::as_array) {
        let names: Vec<&str> = added.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            out.push_str(&format!("\naddedImports: {}", names.join(", ")));
        }
    }
    if let Some(ambig) = data.get("ambiguousImports").and_then(Value::as_array) {
        let names: Vec<&str> = ambig.iter().filter_map(Value::as_str).collect();
        if !names.is_empty() {
            out.push_str(&format!("\nambiguousImports: {}", names.join(", ")));
        }
    }
    if let Some(promoted) = data.get("promotedVisibility").and_then(Value::as_array) {
        let names: Vec<String> = promoted
            .iter()
            .filter_map(|v| {
                if let Some(s) = v.as_str() {
                    Some(s.to_string())
                } else {
                    let item = v.get("item").and_then(Value::as_str)?;
                    let vis = v.get("visibility").and_then(Value::as_str)?;
                    Some(format!("{item} -> {vis}"))
                }
            })
            .collect();
        if !names.is_empty() {
            out.push_str(&format!("\npromotedVisibility: {}", names.join(", ")));
        }
    }
    if let Some(warnings) = data.get("warnings").and_then(Value::as_array) {
        let items: Vec<&str> = warnings.iter().filter_map(Value::as_str).collect();
        if !items.is_empty() {
            out.push_str("\nwarnings:");
            for w in items {
                out.push_str(&format!("\n  - {w}"));
            }
        }
    }

    if let Some(diags) = data
        .get("receipt")
        .and_then(|r| r.get("diagnostics"))
        .and_then(Value::as_array)
    {
        let non_clean: Vec<&str> = diags
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| *s != "No errors or warnings.")
            .collect();
        if !non_clean.is_empty() {
            out.push_str("\ndiagnostics:");
            for d in non_clean {
                out.push_str(&format!("\n  {d}"));
            }
        }
    } else if let Some(diags) = data.get("diagnostics").and_then(Value::as_array) {
        if !diags.is_empty() {
            out.push_str("\ndiagnostics:");
            for d in diags.iter().take(25) {
                if let Some(s) = d.as_str() {
                    out.push_str(&format!("\n  {s}"));
                } else {
                    let sev = d.get("severity").and_then(Value::as_str).unwrap_or("Error");
                    let code = d.get("code").and_then(Value::as_str).unwrap_or("");
                    let file = d.get("file").and_then(Value::as_str).unwrap_or("");
                    let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
                    let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!(
                        "\n  {} {code} {file}:{line}: {msg}",
                        sev.chars().next().unwrap_or('E')
                    ));
                }
            }
        }
    }

    append_hints(data, out);

    if let Some(res_scan) = data.get("residualTextMatches") {
        let old = res_scan
            .get("oldName")
            .and_then(Value::as_str)
            .unwrap_or("?");
        let total = res_scan.get("total").and_then(Value::as_u64).unwrap_or(0);
        out.push_str(&format!("\nresidualTextMatches({old}): {total}"));
        if total > 0 {
            if let Some(items) = res_scan.get("items").and_then(Value::as_array) {
                for h in items.iter().take(15) {
                    let f = h.get("file").and_then(Value::as_str).unwrap_or("");
                    let l = h.get("line").and_then(Value::as_u64).unwrap_or(0);
                    let t = h.get("text").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!("\n  {f}:{l}: {t}"));
                }
            }
        }
    }

    if let Some(diff) = data
        .get("diff")
        .or_else(|| data.get("diffs"))
        .and_then(Value::as_array)
    {
        let mut emitted_lines = 0usize;
        for entry in diff {
            if emitted_lines >= 45 {
                out.push_str("\n... [diff truncated]");
                break;
            }
            if let Some(s) = entry.as_str() {
                out.push('\n');
                out.push_str(s);
                emitted_lines += 1;
            } else if let Some(file) = entry.get("file").and_then(Value::as_str) {
                let new_tag = if entry.get("newFile").and_then(Value::as_bool) == Some(true) {
                    " (new file)"
                } else {
                    ""
                };
                out.push_str(&format!("\ndiff {file}{new_tag}:"));
                emitted_lines += 1;
                if let Some(changes) = entry.get("changes").and_then(Value::as_array) {
                    for ch in changes {
                        if emitted_lines >= 45 {
                            out.push_str("\n  ... [diff truncated]");
                            break;
                        }
                        if let Some(s) = ch.as_str() {
                            out.push_str(&format!("\n  {s}"));
                            emitted_lines += 1;
                        }
                    }
                }
            }
        }
    }

    if let Some(actions) = data.get("actions").and_then(Value::as_array) {
        for a in actions {
            let title = a.get("title").and_then(Value::as_str).unwrap_or("");
            let kind = a.get("kind").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!("\n  [{kind}] {title}"));
        }
    }
}

fn render_build(data: &Value, artifact: Option<&str>, out: &mut String) {
    if data.get("stillRunning").and_then(Value::as_bool) == Some(true) {
        out.push_str(
            "\nSTATUS: STILL RUNNING IN BACKGROUND (partial output below; full result updates artifact and attaches to next tool call)",
        );
    }
    if let Some(profile) = data.get("lintProfile").and_then(Value::as_str) {
        out.push_str(&format!("\nLINT PROFILE: {profile}"));
    }
    if data.get("pipeForceClosed").and_then(Value::as_bool) == Some(true) {
        out.push_str("\nNOTE: Background child process held output pipe open after exit; pipe force-closed cleanly.");
    }
    if let Some(lines) = data.get("lines").and_then(Value::as_array) {
        for l in lines {
            if let Some(s) = l.as_str() {
                out.push('\n');
                out.push_str(s);
            }
        }
    }
    if let Some(items) = data.get("items").and_then(Value::as_array) {
        for d in items {
            let sev = d
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("Error");
            let code = d.get("code").and_then(Value::as_str).unwrap_or("");
            let file = d.get("file").and_then(Value::as_str).unwrap_or("");
            let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
            let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
            out.push_str(&format!(
                "\n{} {code} {file}:{line}: {msg}",
                sev.chars().next().unwrap_or('E')
            ));
        }
        append_paging_footer(data, out);
    }
    if let Some(failed) = data.get("failedTests").and_then(Value::as_array) {
        for f in failed {
            if let Some(s) = f.as_str() {
                out.push_str(&format!("\nFAILED: {s}"));
            }
        }
    }
    if let Some(toc) = data.get("logToc").and_then(Value::as_array) {
        if !toc.is_empty() {
            out.push_str("\nLOG MAP:");
            for entry in toc {
                let line = entry.get("line").and_then(Value::as_u64).unwrap_or(0);
                let end_line = entry.get("endLine").and_then(Value::as_u64);
                let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("info");
                let label = entry.get("label").and_then(Value::as_str).unwrap_or("");
                match end_line {
                    Some(e) if e > line => {
                        out.push_str(&format!("\n  L{line}-L{e} [{kind}] {label}"));
                    }
                    _ => {
                        out.push_str(&format!("\n  L{line} [{kind}] {label}"));
                    }
                }
            }
        }
    }
    if let Some(output) = data.get("output").and_then(Value::as_str) {
        if !output.trim().is_empty() {
            out.push('\n');
            out.push_str(output.trim_end());
        }
    }
    if let Some(tail) = data.get("stderrTail").and_then(Value::as_str) {
        if !tail.trim().is_empty() {
            out.push('\n');
            out.push_str(tail.trim_end());
        }
    }
    if let Some(handle) = artifact {
        let total_lines = data.get("totalLines").and_then(Value::as_u64);
        match total_lines {
            Some(n) => out.push_str(&format!(
                "\nLOG: {handle} ({n} lines; read(\"{handle}:L1-L2\") or search(scope=\"{handle}\"))"
            )),
            None => out.push_str(&format!(
                "\nLOG: {handle} (read(\"{handle}:L1-L2\") or search(scope=\"{handle}\"))"
            )),
        }
    }
}

fn append_degraded_tag(tool: &str, res: &AgentResult, out: &mut String) {
    if !res.degraded {
        return;
    }
    if let Some(notice) = syntax_warmup_notice(tool, res) {
        if let Some(stripped) = out.strip_suffix(" (syntax index; rust-analyzer warming).") {
            *out = format!("{stripped}. [{notice}]");
        } else if let Some(stripped) = out.strip_suffix(" (syntax index; rust-analyzer warming)") {
            *out = format!("{stripped} [{notice}]");
        } else {
            out.push_str(&format!(" [{notice}]"));
        }
    } else {
        out.push_str(" [degraded]");
    }
}

fn syntax_warmup_notice(tool: &str, res: &AgentResult) -> Option<String> {
    if res.status.eq_ignore_ascii_case("partial") || res.status.eq_ignore_ascii_case("error") {
        return None;
    }
    let data = res.data.as_ref()?;
    if data
        .get("failures")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
        || data.get("macroBlind").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    let is_non_empty_syntax = match tool {
        "search" => {
            if data.get("batch").and_then(Value::as_bool) == Some(true) {
                let items = data.get("items").and_then(Value::as_array)?;
                let any_err = items.iter().any(|it| {
                    it.get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.eq_ignore_ascii_case("error"))
                });
                !any_err
                    && items.iter().any(|it| {
                        it.get("degraded").and_then(Value::as_bool) == Some(true)
                            && it
                                .get("data")
                                .and_then(|d| d.get("items"))
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty())
                    })
            } else {
                let has_items = data
                    .get("items")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                let is_syntax = res.summary.contains("syntax index")
                    || res.summary.contains("rust-analyzer warming")
                    || data.get("mode").and_then(Value::as_str) == Some("syntax");
                has_items && is_syntax
            }
        }
        "read" => {
            if data.get("batch").and_then(Value::as_bool) == Some(true) {
                let items = data.get("items").and_then(Value::as_array)?;
                let any_err = items.iter().any(|it| {
                    it.get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.eq_ignore_ascii_case("error"))
                });
                !any_err
                    && items.iter().any(|it| {
                        it.get("degraded").and_then(Value::as_bool) == Some(true)
                            && it.get("data").is_some_and(read_data_has_syntax_items)
                    })
            } else {
                read_data_has_syntax_items(data)
                    || ((res.summary.contains("syntax index")
                        || res.summary.contains("rust-analyzer warming"))
                        && data
                            .get("items")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty()))
            }
        }
        _ => false,
    };
    if !is_non_empty_syntax {
        return None;
    }
    let eta = data
        .get("warmingEtaSecs")
        .and_then(Value::as_u64)
        .filter(|&s| s > 0)
        .unwrap_or(15);
    Some(format!(
        "syntax index (rust-analyzer warming, compiler-exact results in ~{eta}s)"
    ))
}

fn read_data_has_syntax_items(data: &Value) -> bool {
    let is_syntax_outline = data.get("mode").and_then(Value::as_str) == Some("syntax")
        && (data
            .get("declarations")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
            || data
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty()));
    let is_cold_sig = data
        .get("signature")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
        && data.get("hover").is_none_or(Value::is_null);
    is_syntax_outline || is_cold_sig
}

fn append_degraded_notice(degraded: bool, data: &Value, out: &mut String) {
    let reasons: Vec<&str> = data
        .get("degradedReasons")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let skipped: Vec<&str> = data
        .get("checksSkipped")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if !degraded && reasons.is_empty() && skipped.is_empty() {
        return;
    }
    if !reasons.is_empty() {
        out.push_str(&format!("\nDEGRADED: {}", reasons.join("; ")));
    }
    if !skipped.is_empty() {
        out.push_str(&format!("\nCHECKS SKIPPED: {}", skipped.join(", ")));
    }
}

fn render_workspace(data: &Value, out: &mut String) {
    if data.get("telemetry").and_then(Value::as_bool) == Some(true) {
        if let Some(by_reason) = data.get("byReason").and_then(Value::as_object) {
            if !by_reason.is_empty() {
                let mut parts: Vec<String> = by_reason
                    .iter()
                    .map(|(k, v)| format!("{k}={}", v.as_u64().unwrap_or(0)))
                    .collect();
                parts.sort();
                out.push_str(&format!("\nbyReason: {}", parts.join(", ")));
            }
        }
        if let Some(errs) = data.get("topErrors").and_then(Value::as_array) {
            if !errs.is_empty() {
                out.push_str("\ntopErrors:");
                for e in errs {
                    let call = e.get("call").and_then(Value::as_str).unwrap_or("?");
                    let cnt = e.get("count").and_then(Value::as_u64).unwrap_or(0);
                    let ws = e.get("workspace").and_then(Value::as_str).unwrap_or("");
                    let sum = e.get("summary").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!("\n  [{cnt}x] {call} ({ws}): {sum}"));
                }
            }
        }
        if let Some(slows) = data.get("slowestCalls").and_then(Value::as_array) {
            if !slows.is_empty() {
                out.push_str("\nslowestCalls:");
                for s in slows {
                    let call = s.get("call").and_then(Value::as_str).unwrap_or("?");
                    let ms = s.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
                    let ws = s.get("workspace").and_then(Value::as_str).unwrap_or("");
                    let tgt = s.get("target").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!("\n  {ms}ms {call} ({ws}) {tgt}"));
                }
            }
        }
        if let Some(fbs) = data.get("recentFeedback").and_then(Value::as_array) {
            if !fbs.is_empty() {
                out.push_str("\nrecentFeedback:");
                for fb in fbs {
                    let cat = fb.get("category").and_then(Value::as_str).unwrap_or("other");
                    let ws = fb.get("workspace").and_then(Value::as_str).unwrap_or("");
                    let tool = fb.get("tool").and_then(Value::as_str).unwrap_or("");
                    let msg = fb.get("message").and_then(Value::as_str).unwrap_or("");
                    let sug = fb.get("suggestion").and_then(Value::as_str);
                    out.push_str(&format!("\n  [{cat}]"));
                    if !tool.is_empty() {
                        out.push_str(&format!(" {tool}"));
                    }
                    if !ws.is_empty() {
                        out.push_str(&format!(" ({ws})"));
                    }
                    out.push_str(&format!(": {msg}"));
                    if let Some(s) = sug {
                        out.push_str(&format!(" -> {s}"));
                    }
                }
            }
        }
        if let Some(audits) = data.get("transcriptAudit").and_then(Value::as_array) {
            if !audits.is_empty() {
                out.push_str("\ntranscriptAudit:");
                for a in audits {
                    let ts = a.get("ts").and_then(Value::as_str).unwrap_or("");
                    let sess = a.get("sessions").and_then(Value::as_u64).unwrap_or(0);
                    let mcp = a.get("mcpCalls").and_then(Value::as_u64).unwrap_or(0);
                    let errs = a.get("mcpErrors").and_then(Value::as_u64).unwrap_or(0);
                    let trunc = a.get("mcpTruncated").and_then(Value::as_u64).unwrap_or(0);
                    let spills = a.get("spills").and_then(Value::as_u64).unwrap_or(0);
                    let chains = a.get("pagingChains").and_then(Value::as_u64).unwrap_or(0);
                    let rf = a.get("codeReadFile").and_then(Value::as_u64).unwrap_or(0);
                    let wf = a.get("codeWriteFile").and_then(Value::as_u64).unwrap_or(0);
                    let wf_new = a.get("codeWriteNew").and_then(Value::as_u64);
                    let wf_ovr = a.get("codeWriteOverwrite").and_then(Value::as_u64);
                    let ef = a.get("codeEditFile").and_then(Value::as_u64).unwrap_or(0);
                    let sh = a.get("shellBuildBypasses").and_then(Value::as_u64).unwrap_or(0);
                    let wf_desc = match (wf_new, wf_ovr) {
                        (Some(n), Some(o)) => format!("{wf}(new={n},ovr={o})"),
                        _ => format!("{wf}"),
                    };
                    out.push_str(&format!(
                        "\n  [{ts}] sessions={sess} mcp={mcp} (err={errs}, trunc={trunc}, spills={spills}, paging={chains}) | workarounds: read_file={rf}, write_file={wf_desc}, edit_file={ef}, shellBypass={sh}"
                    ));
                }
            }
        }
        return;
    }
    if let Some(tree) = data.as_str() {
        out.push('\n');
        out.push_str(tree.trim_end());
        return;
    }
    if let Some(tree) = data.get("tree").and_then(Value::as_str) {
        out.push('\n');
        out.push_str(tree.trim_end());
        return;
    }
    if let Some(units) = data.get("units").and_then(Value::as_array) {
        for u in units {
            let alias = u.get("alias").and_then(Value::as_str).unwrap_or("?");
            let kind = u.get("kind").and_then(Value::as_str).unwrap_or("?");
            let entry = u.get("entryPoint").and_then(Value::as_str).unwrap_or("");
            let warm = u.get("warm").and_then(Value::as_bool).unwrap_or(false);
            let deg = u.get("degraded").and_then(Value::as_bool).unwrap_or(false);
            let cfg = u.get("configuration").and_then(Value::as_str);
            out.push_str(&format!(
                "\n  {alias} ({kind}, {}{}) -> {entry}",
                if warm { "warm" } else { "cold" },
                if deg { ", degraded" } else { "" }
            ));
            if let Some(c) = cfg {
                out.push_str(&format!(" [{c}]"));
            }
            if let Some(ar) = u.get("autoRestore").and_then(Value::as_object) {
                if ar.get("attempted").and_then(Value::as_bool) == Some(true) {
                    let ok = ar.get("succeeded").and_then(Value::as_bool).unwrap_or(false);
                    let dur = ar.get("durationSeconds").and_then(Value::as_f64).unwrap_or(0.0);
                    let sum = ar.get("summary").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!(
                        "\n    autoRestore: {} ({dur:.1}s){}",
                        if ok { "ok" } else { "failed" },
                        if sum.is_empty() { String::new() } else { format!(" — {sum}") }
                    ));
                }
            }
        }
        return;
    }
    render_fallback_json(data, out);
}

fn render_context(data: &Value, out: &mut String) {
    // 0a. Semantic git-changed diff context: `context(target="changed")`
    if data.get("changedContext").and_then(Value::as_bool) == Some(true) {
        if let Some(files) = data.get("files").and_then(Value::as_array) {
            for f in files {
                let file = f.get("file").and_then(Value::as_str).unwrap_or("?");
                let added = f.get("added").and_then(Value::as_u64).unwrap_or(0);
                let deleted = f.get("deleted").and_then(Value::as_u64).unwrap_or(0);
                let tag = if f.get("untracked").and_then(Value::as_bool) == Some(true) {
                    " [new]"
                } else {
                    ""
                };
                out.push_str(&format!("\n{file} (+{added}/-{deleted}){tag}"));
                let syms = f.get("symbols").and_then(Value::as_array);
                if let Some(syms) = syms.filter(|s| !s.is_empty()) {
                    for s in syms {
                        let kind = s.get("kind").and_then(Value::as_str).unwrap_or("sym");
                        let name = s.get("name").and_then(Value::as_str).unwrap_or("?");
                        let line = s.get("line").and_then(Value::as_u64).unwrap_or(0);
                        let end_line = s.get("endLine").and_then(Value::as_u64).unwrap_or(line);
                        let sa = s.get("added").and_then(Value::as_u64).unwrap_or(0);
                        let sd = s.get("deleted").and_then(Value::as_u64).unwrap_or(0);
                        out.push_str(&format!(
                            "\n  {kind} {name} :{line}-{end_line} (+{sa}/-{sd})"
                        ));
                        if let Some(callers) = s.get("callers") {
                            let total = callers.get("total").and_then(Value::as_u64).unwrap_or(0);
                            let top: Vec<&str> = callers
                                .get("top")
                                .and_then(Value::as_array)
                                .map(|a| a.iter().filter_map(Value::as_str).collect())
                                .unwrap_or_default();
                            if total > 0 {
                                out.push_str(&format!(
                                    "\n    callers({total}): {}",
                                    top.join(", ")
                                ));
                            }
                        }
                    }
                } else if let Some(hunks) = f.get("hunks").and_then(Value::as_array) {
                    let hs: Vec<&str> = hunks.iter().filter_map(Value::as_str).collect();
                    if !hs.is_empty() {
                        out.push_str(&format!("\n  lines: {}", hs.join(", ")));
                    }
                }
            }
        }
        if let Some(tests) = data.get("affectedTests").and_then(Value::as_array) {
            if !tests.is_empty() {
                out.push_str("\nAFFECTED TESTS:");
                for t in tests {
                    if let Some(s) = t.as_str() {
                        out.push_str(&format!("\n  - {s}"));
                    }
                }
            }
        }
        if data.get("truncated").and_then(Value::as_bool) == Some(true) {
            out.push_str("\n... [changed files capped at 30]");
        }
        return;
    }

    // 0b. Hybrid BM25 intent-ranked context map: `context(task="...")`
    if data.get("intentContext").and_then(Value::as_bool) == Some(true) {
        if let Some(terms) = data.get("terms").and_then(Value::as_array) {
            let ts: Vec<&str> = terms.iter().filter_map(Value::as_str).collect();
            if !ts.is_empty() {
                out.push_str(&format!("\nTERMS: {}", ts.join(", ")));
            }
        }
        if let Some(syms) = data.get("symbols").and_then(Value::as_array) {
            if !syms.is_empty() {
                out.push_str("\nRANKED SYMBOLS:");
                for (idx, s) in syms.iter().enumerate() {
                    let file = s.get("file").and_then(Value::as_str).unwrap_or("");
                    let line = s.get("line").and_then(Value::as_u64).unwrap_or(0);
                    let end_line = s.get("endLine").and_then(Value::as_u64).unwrap_or(line);
                    let kind = s.get("kind").and_then(Value::as_str).unwrap_or("sym");
                    let name = s.get("name").and_then(Value::as_str).unwrap_or("?");
                    let role = s.get("role").and_then(Value::as_str).unwrap_or("prod");
                    let score = s.get("score").and_then(Value::as_f64).unwrap_or(0.0);
                    let matched: Vec<&str> = s
                        .get("matchedTerms")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "\n  [{}] {file}:{line}-{end_line} [{role}] {kind} {name} (score={score:.1}; hits={})",
                        idx + 1,
                        matched.join(",")
                    ));
                    if let Some(sig) = s.get("signature").and_then(Value::as_str).filter(|v| !v.is_empty()) {
                        out.push_str(&format!("\n      sig: {}", compact_one_line(sig, 140)));
                    }
                    if let Some(callers) = s.get("callers") {
                        let total = callers.get("total").and_then(Value::as_u64).unwrap_or(0);
                        let top: Vec<&str> = callers
                            .get("top")
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        if !top.is_empty() {
                            out.push_str(&format!("\n      callers({total}): {}", top.join(", ")));
                        }
                    }
                    if let Some(callees) = s.get("callees") {
                        let total = callees.get("total").and_then(Value::as_u64).unwrap_or(0);
                        let top: Vec<&str> = callees
                            .get("top")
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(Value::as_str).collect())
                            .unwrap_or_default();
                        if !top.is_empty() {
                            out.push_str(&format!("\n      callees({total}): {}", top.join(", ")));
                        }
                    }
                    if let Some(snip) = s.get("snippet").and_then(Value::as_str).filter(|v| !v.is_empty()) {
                        for l in snip.lines() {
                            out.push_str(&format!("\n      {l}"));
                        }
                    }
                }
            }
        }
        if let Some(files) = data.get("files").and_then(Value::as_array) {
            if !files.is_empty() {
                out.push_str("\nTOP FILES:");
                for f in files {
                    let file = f.get("file").and_then(Value::as_str).unwrap_or("?");
                    let role = f.get("role").and_then(Value::as_str).unwrap_or("prod");
                    let score = f.get("score").and_then(Value::as_f64).unwrap_or(0.0);
                    let matched: Vec<&str> = f
                        .get("matchedTerms")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    out.push_str(&format!(
                        "\n  {file} [{role}] (score={score:.1}; hits={})",
                        matched.join(",")
                    ));
                }
            }
        }
        if data.get("truncated").and_then(Value::as_bool) == Some(true) {
            out.push_str("\n... [intent context budget truncated; narrow scope or read top symbol]");
        }
        return;
    }

    // 1. Semantic program slicer: `context(targets=[...])`
    if data.get("slice").and_then(Value::as_bool) == Some(true) {
        if let Some(targets) = data.get("targets").and_then(Value::as_array) {
            for (idx, entry) in targets.iter().enumerate() {
                let target = entry.get("target").and_then(Value::as_str).unwrap_or("?");
                if entry.get("budgetSkipped").and_then(Value::as_bool) == Some(true) {
                    out.push_str(&format!("\n=== [{}] {target} [budget skipped] ===", idx + 1));
                    continue;
                }
                let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("symbol");
                out.push_str(&format!("\n=== [{}] {target} ({kind}) ===", idx + 1));
                if let Some(def) = entry.get("definition") {
                    if let Some(d) = def.get("data").filter(|v| !v.is_null()) {
                        render_read(d, out);
                    } else if let Some(s) = def.get("summary").and_then(Value::as_str) {
                        out.push_str(&format!("\n  {s}"));
                    }
                }
                if let Some(tpl) = entry.get("pairedTemplate") {
                    let summary = tpl.get("summary").and_then(Value::as_str).unwrap_or("template");
                    out.push_str(&format!("\n-- pairedTemplate: {summary} --"));
                    if let Some(d) = tpl.get("data").filter(|v| !v.is_null()) {
                        render_read(d, out);
                    }
                }
                for section in ["implementations", "callers", "callees", "references"] {
                    if let Some(sec) = entry.get(section) {
                        let summary = sec.get("summary").and_then(Value::as_str).unwrap_or("");
                        let status = sec.get("status").and_then(Value::as_str).unwrap_or("ok");
                        out.push_str(&format!("\n-- {section}: {summary} --"));
                        if !status.eq_ignore_ascii_case("error") {
                            if let Some(d) = sec.get("data").filter(|v| !v.is_null()) {
                                render_read(d, out);
                            }
                        }
                    }
                }
            }
        }
        if data.get("truncated").and_then(Value::as_bool) == Some(true) {
            out.push_str("\n... [slice budget truncated; pass larger budget or read specific target]");
        }
        return;
    }

    // 2. Multi-unit context fanout: `{ items: [{ alias, result }] }`
    if let Some(items) = data.get("items").and_then(Value::as_array) {
        if items.first().is_some_and(|i| i.get("alias").is_some()) {
            for entry in items {
                let alias = entry.get("alias").and_then(Value::as_str).unwrap_or("?");
                out.push_str(&format!("\n[{alias}]"));
                if let Some(inner) = entry.get("result") {
                    render_context(inner, out);
                }
            }
            return;
        }
    }

    // 3. Task context package: `{ symbols: [...], diagnostics?: [...] }`
    if let Some(symbols) = data.get("symbols").and_then(Value::as_array) {
        for sym in symbols {
            let file = sym.get("file").and_then(Value::as_str).unwrap_or("");
            let line = sym.get("line").and_then(Value::as_u64).unwrap_or(0);
            let handle = sym
                .get("handle")
                .or_else(|| sym.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let sig = sym
                .get("signature")
                .or_else(|| sym.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            out.push_str(&format!("\n  {file}:{line}"));
            if !handle.is_empty() {
                out.push_str(&format!(" [{handle}]"));
            }
            out.push_str(&format!(" | {sig}"));
        }
        if let Some(diags) = data.get("diagnostics").and_then(Value::as_array) {
            if !diags.is_empty() {
                out.push_str("\ndiagnostics:");
                for d in diags.iter().take(15) {
                    let file = d.get("file").and_then(Value::as_str).unwrap_or("");
                    let line = d.get("line").and_then(Value::as_u64).unwrap_or(0);
                    let msg = d.get("message").and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!("\n  {file}:{line}: {msg}"));
                }
            }
        }
        return;
    }

    render_fallback_json(data, out);
}

fn append_hints(data: &Value, out: &mut String) {
    if let Some(hints) = data.get("hints").and_then(Value::as_array) {
        if !hints.is_empty() {
            out.push_str("\nHINTS:");
            for h in hints {
                if let Some(s) = h.as_str() {
                    out.push_str(&format!("\n  {s}"));
                }
            }
        }
    }
}

fn append_paging_footer(obj: &Value, out: &mut String) {
    if obj.get("truncated").and_then(Value::as_bool) == Some(true) {
        let returned = obj.get("returned").and_then(Value::as_u64).unwrap_or(0);
        let total = obj.get("total").and_then(Value::as_u64).unwrap_or(0);
        if let Some(next_off) = obj.get("nextOffset").and_then(Value::as_u64) {
            out.push_str(&format!(
                "\n... ({returned}/{total} shown, nextOffset={next_off})"
            ));
        } else {
            out.push_str(&format!("\n... ({returned}/{total} shown, truncated)"));
        }
    }
}

fn render_fallback_json(data: &Value, out: &mut String) {
    if let Ok(s) = serde_json::to_string(data) {
        out.push('\n');
        out.push_str(&s);
    }
}

fn compact_one_line(text: &str, max_chars: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() <= max_chars {
        single
    } else {
        let mut s: String = single.chars().take(max_chars.saturating_sub(3)).collect();
        s.push_str("...");
        s
    }
}

/// Shortens verbose qualified C# symbol names like `A.B.C.MyType.MyMethod(A.B.Arg)` to `MyType.MyMethod(Arg)`.
fn shorten_symbol_display(raw: &str) -> String {
    let (head, params) = match raw.find('(') {
        Some(idx) => (&raw[..idx], Some(&raw[idx..])),
        None => (raw, None),
    };
    let segs: Vec<&str> = head.split('.').collect();
    let short_head = if segs.len() <= 2 {
        head.to_string()
    } else {
        format!("{}.{}", segs[segs.len() - 2], segs[segs.len() - 1])
    };
    match params {
        Some(p) if p.len() > 2 => {
            let inner = &p[1..p.len().saturating_sub(1)];
            let short_args: Vec<String> = inner
                .split(',')
                .map(|arg| {
                    let a = arg.trim();
                    match a.rfind('.') {
                        Some(dot) if dot + 1 < a.len() => a[dot + 1..].to_string(),
                        _ => a.to_string(),
                    }
                })
                .collect();
            format!("{short_head}({})", short_args.join(", "))
        }
        Some(p) => format!("{short_head}{p}"),
        None => short_head,
    }
}
