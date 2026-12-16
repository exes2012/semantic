/// Maximum character length for identifier-like string literals and config scalar tokens.
pub(super) const MAX_IDENT_LITERAL_CHARS: usize = 64;

/// Normalizes an identifier (`HasWallDemo`, `hasWallDemo`, `has-wall-demo`, `HAS_WALL_DEMO`,
/// `HTTPServer`) into lower snake_case (`has_wall_demo`, `http_server`) for cross-language and
/// config-token matching.
pub fn normalize_ident(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev_alnum: Option<char> = None;

    for (i, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            prev_alnum = None;
            continue;
        }

        if ch.is_ascii_uppercase() {
            let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());
            let need_sep = match prev_alnum {
                Some(p) if p.is_ascii_lowercase() || p.is_ascii_digit() => true,
                Some(p) if p.is_ascii_uppercase() && next_is_lower => true,
                _ => false,
            };
            if need_sep && !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
        prev_alnum = Some(ch);
    }

    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Returns `true` when `s` is a non-empty, <= 64 char, identifier-like string
/// (`[A-Za-z_][A-Za-z0-9_-]*`) suitable for `Literal` / config token indexing.
pub(super) fn is_identifier_like_literal(s: &str) -> bool {
    if s.is_empty() || s.chars().count() > MAX_IDENT_LITERAL_CHARS {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Compacts consecutive whitespace into single ASCII spaces and trims ends.
pub(super) fn compact_ws(s: &str) -> String {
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

/// Clips a qualifier string at a char boundary so pathological multiline expressions stay compact.
pub(super) fn clip_qualifier(s: String, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s;
    }
    let mut out: String = s.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// Returns `true` when `s` is a non-trivial SCREAMING_CASE identifier (`[A-Z][A-Z0-9_]*` with >= 2 uppercase letters).
pub(super) fn is_screaming_case(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    let mut alpha = 1usize;
    for ch in chars {
        if ch.is_ascii_uppercase() {
            alpha += 1;
        } else if !ch.is_ascii_digit() && ch != '_' {
            return false;
        }
    }
    alpha >= 2
}

/// Returns `true` for ubiquitous/wrapper calls that should be elided in timeline, compare diff, and connect summaries.
pub(super) fn is_trivial_call(callee_display: &str, tail_name: &str) -> bool {
    if super::is_stop_name(tail_name) {
        return true;
    }
    if matches!(
        tail_name,
        "as_deref"
            | "as_deref_mut"
            | "as_ref"
            | "and_then"
            | "unwrap_or"
            | "unwrap_or_default"
            | "unwrap_or_else"
            | "map_err"
            | "ok_or"
            | "ok_or_else"
            | "or"
            | "copied"
            | "cloned"
            | "flatten"
            | "to_owned"
            | "to_string"
            | "toString"
            | "forEach"
            | "then"
            | "catch"
            | "format!"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
    ) {
        return true;
    }
    matches!(
        callee_display,
        "PathBuf::from"
            | "std::path::PathBuf::from"
            | "console.log"
            | "JSON.stringify"
            | "String"
            | "Number"
    )
}

/// Shortens a receiver expression to `<= 28` chars by keeping its trailing `.member` when long.
pub(super) fn shorten_receiver_text(raw: &str) -> String {
    if raw.chars().count() <= 28 {
        raw.to_string()
    } else if let Some((_, tail)) = raw.rsplit_once('.') {
        format!("…{tail}")
    } else {
        super::resolve::clip_chars(raw, 28)
    }
}
