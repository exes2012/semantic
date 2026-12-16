use crate::syntax::parse_declarations;

#[cfg(test)]
pub(super) fn apply_scoped_text_patch(
    full: &str,
    span_lines: Option<(usize, usize)>,
    old_text: &str,
    new_text: &str,
) -> Result<String, String> {
    super::patch_diag::apply_scoped_text_patch_enhanced(
        full,
        span_lines,
        old_text,
        new_text,
        super::patch_diag::OccurrenceSelector::Unique,
        None,
    )
}

pub(super) struct SliceLine<'a> {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) end_with_break: usize,
    pub(super) indent_len: usize,
    pub(super) trimmed: &'a str,
}
pub(super) fn split_slice_lines(text: &str) -> Vec<SliceLine<'_>> {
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

pub(super) fn split_pattern_lines(text: &str) -> (Vec<String>, bool) {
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

pub(super) fn count_leading_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count()
}

pub(super) fn reindent_relative_patch(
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

pub(super) fn apply_line_range_edit(
    full: &str,
    start_line: usize,
    end_line: usize,
    position: Option<&str>,
    code: &str,
    line_ending: &str,
) -> Result<String, String> {
    let pos = position.unwrap_or("replace");
    match pos {
        "replace" => apply_line_range_replace(full, start_line, end_line, code, line_ending),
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
            insert_inside_braced_block(full, start_line, end_line, code, line_ending)
        }
        other => Err(format!(
            "Unsupported edit position '{other}'. Use: replace, add_member, insert_before, insert_after."
        )),
    }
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

pub(super) fn line_span_to_bytes(full: &str, start_line: usize, end_line: usize) -> Result<(usize, usize), String> {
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
