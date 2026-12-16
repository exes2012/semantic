use std::sync::atomic::{AtomicBool, Ordering};

use super::model::{ConfigTok, ConfigTokKind};
use super::normalize::is_identifier_like_literal;

static JSON_FALLBACK_LOGGED: AtomicBool = AtomicBool::new(false);

enum JsonFrame {
    Object {
        current_key: Option<String>,
        expecting_key: bool,
    },
    Array,
}

pub(super) fn scan_json(file: &str, source: &str) -> (Vec<ConfigTok>, bool) {
    let cleaned = strip_jsonc(source);
    let had_error = match serde_json::from_str::<serde_json::Value>(&cleaned) {
        Ok(_) => false,
        Err(err) => {
            if !JSON_FALLBACK_LOGGED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[investigate] [debug] JSON parse error in '{file}': {err}; falling back to token scan"
                );
            }
            true
        }
    };

    let mut out = Vec::new();
    let mut stack: Vec<JsonFrame> = Vec::new();
    let bytes = cleaned.as_bytes();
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
                let (parsed, next_i, newlines) = read_json_string(&cleaned, i);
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

    (out, had_error)
}

fn strip_jsonc(source: &str) -> String {
    let src = source.strip_prefix('\u{feff}').unwrap_or(source);
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut seg_start = 0usize;
    let mut i = 0usize;
    let mut in_string = false;

    while i < bytes.len() {
        if in_string {
            match bytes[i] {
                b'\\' => {
                    i += 1;
                    if let Some(ch) = src[i..].chars().next() {
                        i += ch.len_utf8();
                    }
                }
                b'"' => {
                    in_string = false;
                    i += 1;
                }
                _ => i += src[i..].chars().next().map_or(1, char::len_utf8),
            }
            continue;
        }
        match bytes[i] {
            b'"' => {
                in_string = true;
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                out.push_str(&src[seg_start..i]);
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                seg_start = i;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                out.push_str(&src[seg_start..i]);
                out.push(' ');
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    if bytes[i] == b'\n' {
                        out.push('\n');
                    }
                    i += 1;
                }
                if i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i = bytes.len();
                }
                seg_start = i;
            }
            b',' if is_jsonc_trailing_comma(bytes, i + 1) => {
                out.push_str(&src[seg_start..i]);
                i += 1;
                seg_start = i;
            }
            _ => i += src[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    out.push_str(&src[seg_start..]);
    out
}

fn is_jsonc_trailing_comma(bytes: &[u8], mut j: usize) -> bool {
    while j < bytes.len() {
        match bytes[j] {
            b' ' | b'\t' | b'\r' | b'\n' => j += 1,
            b'/' if j + 1 < bytes.len() && bytes[j + 1] == b'/' => {
                j += 2;
                while j < bytes.len() && bytes[j] != b'\n' {
                    j += 1;
                }
            }
            b'/' if j + 1 < bytes.len() && bytes[j + 1] == b'*' => {
                j += 2;
                while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                    j += 1;
                }
                j = (j + 2).min(bytes.len());
            }
            b'}' | b']' => return true,
            _ => return false,
        }
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_tolerates_bom_jsonc_and_falls_back_on_error() {
        let bom_jsonc = "\u{feff}// header comment\n{\n  /* multi-line\n     comment */\n  \"catalog\": {\n    \"url\": \"https://example.com/a\",\n    \"targetFlag\": \"has_wall_demo\",\n  },\n}\n";
        let (btoks, berr) = scan_json("static/data/catalog.json", bom_jsonc);
        assert!(!berr, "BOM + JSONC must parse cleanly without error");
        assert!(btoks.iter().any(|t| {
            t.kind == ConfigTokKind::Key
                && t.key_path == "catalog.targetFlag"
                && t.token == "targetFlag"
                && t.line == 7
        }));
        assert!(btoks.iter().any(|t| {
            t.kind == ConfigTokKind::Value
                && t.key_path == "catalog.targetFlag"
                && t.token == "has_wall_demo"
                && t.line == 7
        }));

        let (ftoks, ferr) = scan_json(
            "fallback.json",
            "\u{feff}{\n  \"fallback_key\": \"fallback_val\",\n  broken\n}",
        );
        assert!(ferr);
        assert!(ftoks.iter().any(|t| t.token == "fallback_key" && t.line == 2));
        assert!(ftoks.iter().any(|t| t.token == "fallback_val" && t.line == 2));
    }
}
