//! Language-agnostic manual-rename detector for `refactor(operation="edit")` requests.

use std::collections::HashMap;

use serde_json::{Map, Value};

use super::edit_shapes::is_refactor_edit_params;

const RENAME_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "base", "bool", "break", "case", "catch", "char",
    "class", "const", "continue", "crate", "def", "default", "delete", "do", "dyn", "elif",
    "else", "enum", "export", "extern", "false", "finally", "fn", "for", "from", "func",
    "function", "if", "impl", "import", "in", "int", "interface", "internal", "is", "let",
    "loop", "match", "mod", "module", "move", "mut", "namespace", "new", "nil", "none", "null",
    "number", "of", "out", "override", "private", "protected", "pub", "public", "readonly",
    "ref", "return", "self", "sizeof", "static", "str", "string", "struct", "super", "switch",
    "this", "throw", "trait", "true", "try", "type", "typeof", "undefined", "unsafe", "use",
    "using", "val", "var", "virtual", "void", "where", "while", "yield", "Self", "None", "Some",
    "Ok", "Err",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum CodeToken {
    Ident(String),
    Keyword(String),
    Punct(char),
    Other(String),
}

/// Inspects a normalized `refactor(operation="edit")` request and returns a `rename` hint
/// when ALL edits are pure identifier substitutions and the same `A -> B` pair occurs >= 2 times
/// (across >= 2 edits or >= 2 token occurrences).
pub fn detect_manual_rename_hint(params: &Value) -> Option<String> {
    if !is_refactor_edit_params(params) {
        return None;
    }
    let pairs = collect_edit_text_pairs(params)?;
    let (old_ident, new_ident) = detect_rename_pair_from_edits(&pairs)?;
    Some(format!(
        "These edits look like renaming `{old_ident}` to `{new_ident}` by hand. \
refactor(operation=\"rename\", target=\"{old_ident}\", arguments={{newName:\"{new_ident}\"}}) \
updates every reference (including other files) in one call."
    ))
}

fn extract_old_new_pair(obj: &Map<String, Value>) -> Option<(String, String)> {
    let old_text = obj
        .get("oldText")
        .or_else(|| obj.get("old_text"))
        .and_then(Value::as_str)?;
    let new_text = obj
        .get("newText")
        .or_else(|| obj.get("new_text"))
        .or_else(|| obj.get("code"))
        .or_else(|| obj.get("content"))
        .and_then(Value::as_str)?;
    Some((old_text.to_string(), new_text.to_string()))
}

fn collect_edit_text_pairs(params: &Value) -> Option<Vec<(String, String)>> {
    let map = params.as_object()?;
    let args_obj = map.get("arguments").and_then(Value::as_object);
    if let Some(edits_arr) = map
        .get("edits")
        .or_else(|| args_obj.and_then(|a| a.get("edits")))
        .and_then(Value::as_array)
    {
        if !edits_arr.is_empty() {
            let mut out = Vec::with_capacity(edits_arr.len());
            for item in edits_arr {
                let obj = item.as_object()?;
                out.push(extract_old_new_pair(obj)?);
            }
            return Some(out);
        }
    }
    if let Some(obj) = args_obj {
        if let Some(pair) = extract_old_new_pair(obj) {
            return Some(vec![pair]);
        }
    }
    extract_old_new_pair(map).map(|pair| vec![pair])
}

/// Pure, language-agnostic detector: returns `Some((A, B))` iff EVERY `(oldText, newText)`
/// pair is a pure identifier substitution (identical non-whitespace token structure, every
/// changed token pair is `Ident -> Ident`) and the same `(A, B)` pair appears in >= 2 edits
/// or >= 2 token occurrences.
pub fn detect_rename_pair_from_edits<S1: AsRef<str>, S2: AsRef<str>>(
    edits: &[(S1, S2)],
) -> Option<(String, String)> {
    if edits.is_empty() {
        return None;
    }

    // Track (total_occurrences, edit_count, first_seen_order) per `(old, new)` identifier pair.
    let mut stats: HashMap<(String, String), (usize, usize, usize)> = HashMap::new();
    let mut seq = 0usize;

    for (old_raw, new_raw) in edits {
        let old_tokens = tokenize_code(old_raw.as_ref());
        let new_tokens = tokenize_code(new_raw.as_ref());
        if old_tokens.len() != new_tokens.len() {
            return None;
        }
        let mut seen_in_edit: HashMap<(String, String), usize> = HashMap::new();
        for (ot, nt) in old_tokens.iter().zip(new_tokens.iter()) {
            if ot == nt {
                continue;
            }
            match (ot, nt) {
                (CodeToken::Ident(a), CodeToken::Ident(b)) => {
                    *seen_in_edit.entry((a.clone(), b.clone())).or_insert(0) += 1;
                }
                _ => return None,
            }
        }
        for (pair, count) in seen_in_edit {
            let entry = stats.entry(pair).or_insert_with(|| {
                let order = seq;
                seq += 1;
                (0, 0, order)
            });
            entry.0 += count;
            entry.1 += 1;
        }
    }

    stats
        .into_iter()
        .filter(|(_, (occ_count, edit_count, _))| *occ_count >= 2 || *edit_count >= 2)
        .max_by(|(_, a), (_, b)| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| b.2.cmp(&a.2))
        })
        .map(|(pair, _)| pair)
}

fn tokenize_code(input: &str) -> Vec<CodeToken> {
    let bytes = input.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment (`// ...`)
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            let start = i;
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            tokens.push(CodeToken::Other(input[start..i].to_string()));
            continue;
        }

        // Block comment (`/* ... */`)
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            tokens.push(CodeToken::Other(input[start..i].to_string()));
            continue;
        }

        // Double-quoted or template string literal
        if b == b'"' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(CodeToken::Other(input[start..i].to_string()));
            continue;
        }

        // Single-quoted char/string literal vs Rust lifetime (`'a`)
        if b == b'\'' {
            let start = i;
            let next = bytes.get(i + 1).copied();
            let lifetime_prefix = i > 0 && matches!(bytes[i - 1], b'&' | b'<');
            if !lifetime_prefix
                && (next == Some(b'\\')
                    || bytes.get(i + 2) == Some(&b'\'')
                    || (next.is_some_and(is_ident_start_byte)
                        && has_closing_single_quote_on_line(bytes, i + 1)))
            {
                i += 1;
                while i < bytes.len() && bytes[i] != b'\n' {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                        continue;
                    }
                    if bytes[i] == b'\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                tokens.push(CodeToken::Other(input[start..i].to_string()));
                continue;
            }
            if next.is_some_and(is_ident_start_byte) {
                i += 2;
                while i < bytes.len() && is_ident_continue_byte(bytes[i]) {
                    i += 1;
                }
                tokens.push(CodeToken::Other(input[start..i].to_string()));
                continue;
            }
            tokens.push(CodeToken::Punct('\''));
            i += 1;
            continue;
        }

        // Numeric literal
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.push(CodeToken::Other(input[start..i].to_string()));
            continue;
        }

        // Identifier or keyword
        if is_ident_start_byte(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue_byte(bytes[i]) {
                i += 1;
            }
            let word = &input[start..i];
            if RENAME_KEYWORDS.contains(&word) {
                tokens.push(CodeToken::Keyword(word.to_string()));
            } else {
                tokens.push(CodeToken::Ident(word.to_string()));
            }
            continue;
        }

        // Non-ASCII UTF-8 char or ASCII punctuation
        let ch = input[i..].chars().next().unwrap_or(' ');
        tokens.push(CodeToken::Punct(ch));
        i += ch.len_utf8();
    }
    tokens
}

fn has_closing_single_quote_on_line(bytes: &[u8], mut idx: usize) -> bool {
    while idx < bytes.len() && bytes[idx] != b'\n' {
        if bytes[idx] == b'\\' {
            idx = (idx + 2).min(bytes.len());
            continue;
        }
        if bytes[idx] == b'\'' {
            return true;
        }
        idx += 1;
    }
    false
}

fn is_ident_start_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
