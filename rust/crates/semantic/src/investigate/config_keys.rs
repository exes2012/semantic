use super::model::{ConfigTok, ConfigTokKind, FileLang};
use super::normalize::is_identifier_like_literal;

/// Extracts config keys (with dotted `key_path`) and identifier-like scalar value tokens
/// from `.yaml`/`.yml`, `.toml`, or `.json` files. Returns `(tokens, had_parse_error)`.
pub(super) fn extract_config_tokens(
    file: &str,
    lang: FileLang,
    source: &str,
) -> (Vec<ConfigTok>, bool) {
    match lang {
        FileLang::Yaml => (scan_yaml(file, source), false),
        FileLang::Toml => (scan_toml(file, source), false),
        FileLang::Json => scan_json(file, source),
        FileLang::Rust | FileLang::CSharp | FileLang::Ts | FileLang::Tsx => (Vec::new(), false),
    }
}

fn scan_yaml(file: &str, source: &str) -> Vec<ConfigTok> {
    let mut out = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut block_scalar_indent: Option<usize> = None;

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let line_no_cr = raw_line.trim_end_matches('\r');
        let indent = line_no_cr.bytes().take_while(|b| *b == b' ').count();
        let trimmed = line_no_cr[indent..].trim_end();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(min_indent) = block_scalar_indent {
            if indent > min_indent {
                continue;
            }
            block_scalar_indent = None;
        }
        if trimmed == "---" || trimmed == "..." {
            stack.clear();
            continue;
        }

        let clean = strip_yaml_comment(trimmed).trim_end();
        if clean.is_empty() {
            continue;
        }

        // Handle list items (`- ...`).
        if let Some(after_dash) = strip_yaml_list_marker(clean) {
            while stack.last().is_some_and(|(ind, _)| *ind > indent) {
                stack.pop();
            }
            let rest = after_dash.trim_start();
            if rest.is_empty() {
                continue;
            }
            if let Some((key, val)) = split_yaml_mapping(rest) {
                let key_col = indent + (clean.len() - rest.len());
                while stack.last().is_some_and(|(ind, _)| *ind >= key_col) {
                    stack.pop();
                }
                push_yaml_mapping(file, line_no, key_col, key, val, &mut stack, &mut out, &mut block_scalar_indent);
            } else {
                let key_path = join_yaml_stack(&stack);
                emit_yaml_value_tokens(file, line_no, &key_path, rest, &mut out);
            }
            continue;
        }

        while stack.last().is_some_and(|(ind, _)| *ind >= indent) {
            stack.pop();
        }

        if let Some((key, val)) = split_yaml_mapping(clean) {
            push_yaml_mapping(file, line_no, indent, key, val, &mut stack, &mut out, &mut block_scalar_indent);
        } else if !stack.is_empty() {
            let key_path = join_yaml_stack(&stack);
            emit_yaml_value_tokens(file, line_no, &key_path, clean, &mut out);
        }
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn push_yaml_mapping(
    file: &str,
    line_no: usize,
    indent: usize,
    raw_key: &str,
    raw_val: &str,
    stack: &mut Vec<(usize, String)>,
    out: &mut Vec<ConfigTok>,
    block_scalar_indent: &mut Option<usize>,
) {
    let key = unquote_scalar(raw_key.trim());
    if key.is_empty() {
        return;
    }
    stack.push((indent, key.clone()));
    let key_path = join_yaml_stack(stack);
    out.push(ConfigTok {
        file: file.to_string(),
        line: line_no,
        key_path: key_path.clone(),
        token: key,
        kind: ConfigTokKind::Key,
    });

    let val = raw_val.trim();
    if val.is_empty() {
        return;
    }
    if val.starts_with('|') || val.starts_with('>') {
        *block_scalar_indent = Some(indent);
        return;
    }
    emit_yaml_value_tokens(file, line_no, &key_path, val, out);
}

fn emit_yaml_value_tokens(
    file: &str,
    line_no: usize,
    key_path: &str,
    val: &str,
    out: &mut Vec<ConfigTok>,
) {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return;
    }
    if trimmed.starts_with('[') {
        let inner = trimmed
            .trim_start_matches('[')
            .trim_end_matches(']')
            .trim();
        for part in split_top_level_commas(inner) {
            let tok = unquote_scalar(part.trim());
            if is_yaml_ident_token(&tok) {
                out.push(ConfigTok {
                    file: file.to_string(),
                    line: line_no,
                    key_path: key_path.to_string(),
                    token: tok,
                    kind: ConfigTokKind::Value,
                });
            }
        }
        return;
    }
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        let inner = &trimmed[1..trimmed.len() - 1];
        for part in split_top_level_commas(inner) {
            if let Some((k, v)) = split_yaml_mapping(part.trim()) {
                let k_clean = unquote_scalar(k.trim());
                if !k_clean.is_empty() {
                    let sub_path = if key_path.is_empty() {
                        k_clean.clone()
                    } else {
                        format!("{key_path}.{k_clean}")
                    };
                    out.push(ConfigTok {
                        file: file.to_string(),
                        line: line_no,
                        key_path: sub_path.clone(),
                        token: k_clean,
                        kind: ConfigTokKind::Key,
                    });
                    emit_yaml_value_tokens(file, line_no, &sub_path, v, out);
                }
            }
        }
        return;
    }

    let scalar = unquote_scalar(trimmed);
    if is_yaml_ident_token(&scalar) {
        out.push(ConfigTok {
            file: file.to_string(),
            line: line_no,
            key_path: key_path.to_string(),
            token: scalar,
            kind: ConfigTokKind::Value,
        });
    }
}

fn is_yaml_ident_token(tok: &str) -> bool {
    is_identifier_like_literal(tok)
        && !matches!(
            tok.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off"
        )
}

fn strip_yaml_list_marker(s: &str) -> Option<&str> {
    if s == "-" {
        Some("")
    } else {
        s.strip_prefix("- ").or_else(|| s.strip_prefix("-\t"))
    }
}

fn split_yaml_mapping(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut bracket_depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'[' | b'{' if !in_single && !in_double => bracket_depth += 1,
            b']' | b'}' if !in_single && !in_double => {
                bracket_depth = bracket_depth.saturating_sub(1);
            }
            b':' if !in_single && !in_double && bracket_depth == 0 => {
                let next_ok = i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace();
                if next_ok {
                    return Some((&s[..i], &s[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn strip_yaml_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'#' if !in_single && !in_double && (i == 0 || bytes[i - 1].is_ascii_whitespace()) => {
                return &s[..i];
            }
            _ => {}
        }
        i += 1;
    }
    s
}

fn join_yaml_stack(stack: &[(usize, String)]) -> String {
    let mut out = String::new();
    for (_, seg) in stack {
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(seg);
    }
    out
}

fn scan_toml(file: &str, source: &str) -> Vec<ConfigTok> {
    let mut out = Vec::new();
    let mut current_table: Vec<String> = Vec::new();
    let mut pending_array: Option<(String, i32)> = None;

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let clean = strip_toml_comment(raw_line).trim();
        if clean.is_empty() {
            continue;
        }

        if let Some((ref key_path, ref mut depth)) = pending_array {
            for s in extract_toml_string_literals(clean) {
                if is_identifier_like_literal(&s) {
                    out.push(ConfigTok {
                        file: file.to_string(),
                        line: line_no,
                        key_path: key_path.clone(),
                        token: s,
                        kind: ConfigTokKind::Value,
                    });
                }
            }
            *depth += bracket_balance_delta(clean);
            if *depth <= 0 {
                pending_array = None;
            }
            continue;
        }

        if clean.starts_with('[') && clean.ends_with(']') {
            let inner = if clean.starts_with("[[") && clean.ends_with("]]") {
                clean[2..clean.len() - 2].trim()
            } else {
                clean[1..clean.len() - 1].trim()
            };
            let segs = split_dotted_toml_key(inner);
            if !segs.is_empty() {
                current_table = segs;
                let key_path = current_table.join(".");
                let leaf = current_table.last().cloned().unwrap_or_default();
                out.push(ConfigTok {
                    file: file.to_string(),
                    line: line_no,
                    key_path,
                    token: leaf,
                    kind: ConfigTokKind::Key,
                });
            }
            continue;
        }

        if let Some((lhs, rhs)) = split_toml_kv(clean) {
            let lhs_segs = split_dotted_toml_key(lhs.trim());
            if lhs_segs.is_empty() {
                continue;
            }
            let mut full_segs = current_table.clone();
            full_segs.extend(lhs_segs);
            let key_path = full_segs.join(".");
            let leaf = full_segs.last().cloned().unwrap_or_default();
            out.push(ConfigTok {
                file: file.to_string(),
                line: line_no,
                key_path: key_path.clone(),
                token: leaf,
                kind: ConfigTokKind::Key,
            });

            let rhs_t = rhs.trim();
            for s in extract_toml_string_literals(rhs_t) {
                if is_identifier_like_literal(&s) {
                    out.push(ConfigTok {
                        file: file.to_string(),
                        line: line_no,
                        key_path: key_path.clone(),
                        token: s,
                        kind: ConfigTokKind::Value,
                    });
                }
            }
            let delta = bracket_balance_delta(rhs_t);
            if delta > 0 {
                pending_array = Some((key_path, delta));
            }
        }
    }

    out
}

fn strip_toml_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'#' if !in_double && !in_single => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn split_toml_kv(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'=' if !in_double && !in_single => return Some((&line[..i], &line[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    None
}

fn split_dotted_toml_key(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'.' if !in_double && !in_single => {
                let seg = unquote_scalar(raw[start..i].trim());
                if !seg.is_empty() {
                    out.push(seg);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = unquote_scalar(raw[start..].trim());
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn extract_toml_string_literals(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            i += 1;
            let start = i;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(s[start..i].to_string());
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else if bytes[i] == b'\'' {
            i += 1;
            let start = i;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    out.push(s[start..i].to_string());
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

fn bracket_balance_delta(s: &str) -> i32 {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'[' if !in_double && !in_single => depth += 1,
            b']' if !in_double && !in_single => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    depth
}

enum JsonFrame {
    Object {
        current_key: Option<String>,
        expecting_key: bool,
    },
    Array,
}

fn scan_json(file: &str, source: &str) -> (Vec<ConfigTok>, bool) {
    if let Err(err) = serde_json::from_str::<serde_json::Value>(source) {
        eprintln!("[investigate] JSON parse error in '{file}': {err}");
        return (Vec::new(), true);
    }

    let mut out = Vec::new();
    let mut stack: Vec<JsonFrame> = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'{' => {
                stack.push(JsonFrame::Object {
                    current_key: None,
                    expecting_key: true,
                });
                i += 1;
            }
            b'}' | b']' => {
                stack.pop();
                i += 1;
            }
            b'[' => {
                stack.push(JsonFrame::Array);
                i += 1;
            }
            b',' => {
                if let Some(JsonFrame::Object {
                    current_key,
                    expecting_key,
                }) = stack.last_mut()
                {
                    *current_key = None;
                    *expecting_key = true;
                }
                i += 1;
            }
            b'"' => {
                let tok_line = line;
                let (parsed, next_i, newlines) = read_json_string(source, i);
                line += newlines;
                i = next_i;

                let is_key = matches!(
                    stack.last(),
                    Some(JsonFrame::Object {
                        expecting_key: true,
                        ..
                    })
                );
                if is_key {
                    if let Some(JsonFrame::Object {
                        current_key,
                        expecting_key,
                    }) = stack.last_mut()
                    {
                        *current_key = Some(parsed.clone());
                        *expecting_key = false;
                    }
                    let key_path = join_json_stack(&stack);
                    out.push(ConfigTok {
                        file: file.to_string(),
                        line: tok_line,
                        key_path,
                        token: parsed,
                        kind: ConfigTokKind::Key,
                    });
                } else if is_identifier_like_literal(&parsed) {
                    let key_path = join_json_stack(&stack);
                    out.push(ConfigTok {
                        file: file.to_string(),
                        line: tok_line,
                        key_path,
                        token: parsed,
                        kind: ConfigTokKind::Value,
                    });
                }
            }
            _ => i += 1,
        }
    }

    (out, false)
}

fn read_json_string(source: &str, open_quote: usize) -> (String, usize, usize) {
    let bytes = source.as_bytes();
    let mut i = open_quote + 1;
    let mut raw = String::new();
    let mut newlines = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return (raw, i + 1, newlines);
        }
        if b == b'\\' && i + 1 < bytes.len() {
            let esc = bytes[i + 1];
            let decoded = match esc {
                b'"' => '"',
                b'\\' => '\\',
                b'/' => '/',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                other => other as char,
            };
            raw.push(decoded);
            i += 2;
            continue;
        }
        if b == b'\n' {
            newlines += 1;
        }
        if let Some(ch) = source[i..].chars().next() {
            raw.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    (raw, bytes.len(), newlines)
}

fn join_json_stack(stack: &[JsonFrame]) -> String {
    let mut out = String::new();
    for frame in stack {
        if let JsonFrame::Object {
            current_key: Some(k),
            ..
        } = frame
        {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(k);
        }
    }
    out
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'[' | b'{' | b'(' if !in_single && !in_double => depth += 1,
            b']' | b'}' | b')' if !in_single && !in_double => depth = depth.saturating_sub(1),
            b',' if !in_single && !in_double && depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start <= s.len() {
        out.push(&s[start..]);
    }
    out
}

fn unquote_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}
