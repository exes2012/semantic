use crate::syntax::parse_declarations;

pub(super) fn apply_scoped_text_patch(
    full: &str,
    span_lines: Option<(usize, usize)>,
    old_text: &str,
    new_text: &str,
) -> Result<String, String> {
    let (byte_start, byte_end) = match span_lines {
        Some((s, e)) => line_span_to_bytes(full, s, e)?,
        None => (0, full.len()),
    };
    let slice = &full[byte_start..byte_end];

    let (eff_old, eff_new) = if slice.contains(old_text) {
        (old_text.to_string(), new_text.to_string())
    } else if full.contains("\r\n") && !old_text.contains("\r\n") {
        (
            old_text.replace('\n', "\r\n"),
            new_text.replace("\r\n", "\n").replace('\n', "\r\n"),
        )
    } else {
        (old_text.to_string(), new_text.to_string())
    };

    let Some(first) = slice.find(&eff_old) else {
        let line_ending = if full.contains("\r\n") { "\r\n" } else { "\n" };
        return try_apply_indent_tolerant_patch(
            full,
            byte_start,
            slice,
            old_text,
            new_text,
            line_ending,
        );
    };
    let search_after = first + eff_old.len().max(1);
    if slice[search_after..].contains(&eff_old) {
        return Err(
            "arguments.oldText matched multiple locations inside the target scope; include more surrounding text or narrow the target."
                .to_string(),
        );
    }

    let abs_start = byte_start + first;
    let abs_end = abs_start + eff_old.len();
    let mut out = String::with_capacity(full.len() + eff_new.len());
    out.push_str(&full[..abs_start]);
    out.push_str(&eff_new);
    out.push_str(&full[abs_end..]);
    Ok(out)
}

struct SliceLine<'a> {
    start: usize,
    end: usize,
    end_with_break: usize,
    indent_len: usize,
    trimmed: &'a str,
}

/// Fallback matcher when exact `oldText` fails solely due to uniform base-indentation shift
/// (e.g., patching code right after `add_member` auto-indented it). Requires exact line text,
/// exact relative inner indentation, and a strictly unique match inside the target scope.
fn try_apply_indent_tolerant_patch(
    full: &str,
    byte_start: usize,
    scope_slice: &str,
    old_text: &str,
    new_text: &str,
    line_ending: &str,
) -> Result<String, String> {
    let scope_lines = split_slice_lines(scope_slice);
    let (old_lines, had_trailing_break) = split_pattern_lines(old_text);
    if old_lines.is_empty() || old_lines.len() > scope_lines.len() {
        return Err("arguments.oldText was not found inside the target scope.".to_string());
    }

    let old_trimmed: Vec<&str> = old_lines.iter().map(|l| l.trim()).collect();
    let old_indents: Vec<usize> = old_lines.iter().map(|l| count_leading_indent(l)).collect();
    let Some(old_min_indent) = old_lines
        .iter()
        .enumerate()
        .filter(|(k, _)| !old_trimmed[*k].is_empty())
        .map(|(k, _)| old_indents[k])
        .min()
    else {
        return Err("arguments.oldText was not found inside the target scope.".to_string());
    };

    let mut match_start: Option<usize> = None;
    let mut matched_window_min = 0usize;
    let mut match_count = 0usize;

    for i in 0..=(scope_lines.len() - old_lines.len()) {
        let mut window_min = usize::MAX;
        let mut text_ok = true;
        for k in 0..old_lines.len() {
            let sl = &scope_lines[i + k];
            if old_trimmed[k].is_empty() {
                if !sl.trimmed.is_empty() {
                    text_ok = false;
                    break;
                }
            } else {
                if sl.trimmed != old_trimmed[k] {
                    text_ok = false;
                    break;
                }
                window_min = window_min.min(sl.indent_len);
            }
        }
        if !text_ok || window_min == usize::MAX {
            continue;
        }

        let mut rel_ok = true;
        for k in 0..old_lines.len() {
            if old_trimmed[k].is_empty() {
                continue;
            }
            if scope_lines[i + k].indent_len.saturating_sub(window_min)
                != old_indents[k].saturating_sub(old_min_indent)
            {
                rel_ok = false;
                break;
            }
        }
        if !rel_ok {
            continue;
        }

        match_count += 1;
        match_start = Some(i);
        matched_window_min = window_min;
        if match_count > 1 {
            return Err(
                "arguments.oldText matched multiple locations inside the target scope (after indentation normalization); include more surrounding text or narrow the target."
                    .to_string(),
            );
        }
    }

    let Some(start_idx) = match_start.filter(|_| match_count == 1) else {
        return Err("arguments.oldText was not found inside the target scope.".to_string());
    };

    let mut matched_base_indent = "";
    for k in 0..old_lines.len() {
        if !old_trimmed[k].is_empty() {
            let sl = &scope_lines[start_idx + k];
            matched_base_indent = &scope_slice[sl.start..sl.start + matched_window_min];
            break;
        }
    }

    let replacement = reindent_relative_patch(
        new_text,
        old_min_indent,
        matched_base_indent,
        line_ending,
        had_trailing_break,
    );
    let rel_start = scope_lines[start_idx].start;
    let last_line = &scope_lines[start_idx + old_lines.len() - 1];
    let rel_end = if had_trailing_break {
        last_line.end_with_break
    } else {
        last_line.end
    };

    let abs_start = byte_start + rel_start;
    let abs_end = byte_start + rel_end;
    let mut out = String::with_capacity(full.len() + replacement.len());
    out.push_str(&full[..abs_start]);
    out.push_str(&replacement);
    out.push_str(&full[abs_end..]);
    Ok(out)
}

fn split_slice_lines(text: &str) -> Vec<SliceLine<'_>> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let start = pos;
        while pos < bytes.len() && bytes[pos] != b'\n' && bytes[pos] != b'\r' {
            pos += 1;
        }
        let end = pos;
        if pos < bytes.len() {
            if bytes[pos] == b'\r' && pos + 1 < bytes.len() && bytes[pos + 1] == b'\n' {
                pos += 2;
            } else {
                pos += 1;
            }
        }
        let raw = &text[start..end];
        lines.push(SliceLine {
            start,
            end,
            end_with_break: pos,
            indent_len: count_leading_indent(raw),
            trimmed: raw.trim(),
        });
    }
    lines
}

fn split_pattern_lines(text: &str) -> (Vec<String>, bool) {
    let norm = text.replace("\r\n", "\n");
    let (body, trailing) = match norm.strip_suffix('\n') {
        Some(stripped) => (stripped, true),
        None => (norm.as_str(), false),
    };
    if body.is_empty() {
        return (Vec::new(), trailing);
    }
    (body.split('\n').map(ToString::to_string).collect(), trailing)
}

fn count_leading_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count()
}

fn reindent_relative_patch(
    new_text: &str,
    old_base_indent: usize,
    target_base_indent: &str,
    line_ending: &str,
    keep_trailing_break: bool,
) -> String {
    if new_text.is_empty() {
        return String::new();
    }
    let norm = new_text.replace("\r\n", "\n");
    let (body, new_had_trailing) = match norm.strip_suffix('\n') {
        Some(stripped) => (stripped, true),
        None => (norm.as_str(), false),
    };
    let mut out = String::with_capacity(new_text.len() + 32);
    for (idx, line) in body.split('\n').enumerate() {
        if idx > 0 {
            out.push_str(line_ending);
        }
        if line.trim().is_empty() {
            continue;
        }
        let own = count_leading_indent(line);
        let strip = old_base_indent.min(own);
        out.push_str(target_base_indent);
        out.push_str(&line[strip..]);
    }
    if keep_trailing_break || new_had_trailing {
        out.push_str(line_ending);
    }
    out
}

pub(super) fn apply_line_range_replace(
    full: &str,
    start_line: usize,
    end_line: usize,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let (byte_start, byte_end) = line_span_to_bytes(full, start_line, end_line)?;
    let had_trailing_nl = full[byte_start..byte_end].ends_with('\n');
    let mut replacement = normalize_line_endings(code, line_ending)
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

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_rust_node_edit(
    full: &str,
    start_line: usize,
    end_line: usize,
    kind: &str,
    symbol_name: &str,
    position: &str,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = full.lines().collect();
    if start_line == 0 || start_line > lines.len() {
        return Err(format!("Target line {start_line} is out of bounds."));
    }

    match position {
        "add_member" | "append_member" | "append" => {
            // In Rust, methods/associated constants on a `struct` or `enum` belong in `impl <Name>`, NOT inside `struct <Name> { ... }`!
            if matches!(kind, "struct" | "enum") && looks_like_rust_impl_item(code) && !symbol_name.is_empty() {
                if let Some((impl_start, impl_end)) = find_inherent_impl_block(full, symbol_name) {
                    return insert_inside_braced_block(full, impl_start, impl_end, code, line_ending);
                }
                // No inherent impl yet -> create a new `impl <Name> { ... }` block right after the type!
                let outer_indent = leading_indent(lines[start_line - 1]);
                let member_indent = format!("{outer_indent}    ");
                let body = reindent_block(code, &member_indent, line_ending);
                let impl_block = format!(
                    "{outer_indent}impl {symbol_name} {{{line_ending}{body}{line_ending}{outer_indent}}}"
                );
                return insert_after_lines(full, end_line, &impl_block, line_ending);
            }
            insert_inside_braced_block(full, start_line, end_line, code, line_ending)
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
            apply_line_range_replace(full, start_line, end_line, &block, line_ending)
        }
        other => Err(format!(
            "Unsupported edit position '{other}'. Use: replace, add_member, insert_before, insert_after."
        )),
    }
}

fn looks_like_rust_impl_item(code: &str) -> bool {
    for line in code.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("#[") {
            continue;
        }
        return t.starts_with("fn ")
            || t.starts_with("async fn ")
            || t.starts_with("unsafe fn ")
            || t.starts_with("const fn ")
            || t.starts_with("pub fn ")
            || t.starts_with("pub async fn ")
            || t.starts_with("pub const ")
            || t.starts_with("pub(")
            || t.starts_with("const ")
            || t.starts_with("type ");
    }
    false
}

fn find_inherent_impl_block(content: &str, type_name: &str) -> Option<(usize, usize)> {
    let decls = parse_declarations(content);
    let lines: Vec<&str> = content.lines().collect();
    for d in decls {
        if d.kind != "impl" {
            continue;
        }
        let header = lines.get(d.start_line.saturating_sub(1)).copied().unwrap_or("").trim();
        if header.contains(" for ") {
            continue; // Skip trait impls; only insert methods into inherent `impl Type` blocks.
        }
        if d.name == type_name || d.name.starts_with(&format!("{type_name}<")) {
            return Some((d.start_line, d.end_line));
        }
    }
    None
}

fn insert_inside_braced_block(
    full: &str,
    start_line: usize,
    end_line: usize,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let lines: Vec<&str> = full.lines().collect();
    let end_idx = end_line.min(lines.len());
    if end_idx < start_line {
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
    let member_indent = format!("{outer_indent}    ");
    let block = reindent_block(code, &member_indent, line_ending);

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

pub(super) fn append_to_file(full: &str, code: &str, line_ending: &str) -> String {
    let block = normalize_line_endings(code, line_ending)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    let mut out = full.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(line_ending);
    }
    if !out.trim().is_empty() {
        out.push_str(line_ending);
    }
    out.push_str(&block);
    out.push_str(line_ending);
    out
}

fn line_span_to_bytes(full: &str, start_line: usize, end_line: usize) -> Result<(usize, usize), String> {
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
    line.chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn normalize_line_endings(text: &str, line_ending: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', line_ending)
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
