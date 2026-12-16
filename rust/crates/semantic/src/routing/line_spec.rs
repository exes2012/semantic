use super::{is_dotnet_symbol_handle, split_known_alias};
use crate::types::WorkspaceUnit;

/// Result of inspecting a `:start` or `:start-end` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineSpecParse {
    None,
    Valid(usize, Option<usize>),
    Invalid(String),
}

/// Result of inspecting a trailing `:line`, `:start-end`, or `:line:col` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetLineColSpec<'a> {
    pub path: &'a str,
    pub line_spec: LineSpecParse,
    pub column: Option<u32>,
}

/// Parses trailing `:line:col`, `:line`, or `:start-end` without stripping Windows drive colons (`C:`).
pub fn parse_target_line_col_spec(target: &str) -> TargetLineColSpec<'_> {
    let trimmed = target.trim();
    if trimmed.is_empty()
        || trimmed.contains("::")
        || trimmed.starts_with("rs:")
        || trimmed.starts_with("ts:")
        || is_dotnet_symbol_handle(trimmed)
        || crate::types::starts_with_ascii_ci(trimmed, "artifact://")
        || trimmed.starts_with("build-log:")
    {
        return TargetLineColSpec {
            path: trimmed,
            line_spec: LineSpecParse::None,
            column: None,
        };
    }

    if let Some((path_part, line_spec, column)) = try_split_trailing_line_col(trimmed) {
        return TargetLineColSpec {
            path: path_part,
            line_spec,
            column,
        };
    }

    if let Some(colon) = trimmed.rfind(':') {
        if colon > 1 {
            let suffix = &trimmed[colon + 1..];
            match parse_line_range_checked(suffix) {
                LineSpecParse::Valid(s, e) => {
                    return TargetLineColSpec {
                        path: &trimmed[..colon],
                        line_spec: LineSpecParse::Valid(s, e),
                        column: None,
                    };
                }
                LineSpecParse::Invalid(msg) => {
                    return TargetLineColSpec {
                        path: &trimmed[..colon],
                        line_spec: LineSpecParse::Invalid(msg),
                        column: None,
                    };
                }
                LineSpecParse::None => {}
            }
        }
    }

    TargetLineColSpec {
        path: trimmed,
        line_spec: LineSpecParse::None,
        column: None,
    }
}

fn try_split_trailing_line_col(trimmed: &str) -> Option<(&str, LineSpecParse, Option<u32>)> {
    let col_colon = trimmed.rfind(':')?;
    if col_colon <= 2 {
        return None;
    }
    let col_raw = trimmed[col_colon + 1..].trim();
    if col_raw.is_empty() || !col_raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let before_col = &trimmed[..col_colon];
    let line_colon = before_col.rfind(':')?;
    // Protect Windows drive-letter prefix (`C:...`) at index 1.
    if line_colon <= 1 {
        return None;
    }
    let line_raw = before_col[line_colon + 1..].trim();
    if line_raw.is_empty() || !line_raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let path_part = &before_col[..line_colon];
    if path_part.is_empty() || path_part.ends_with(':') {
        return None;
    }

    let Ok(line) = line_raw.parse::<usize>() else {
        return Some((
            path_part,
            LineSpecParse::Invalid(format!("Invalid line number '{line_raw}'.")),
            None,
        ));
    };
    if line == 0 {
        return Some((
            path_part,
            LineSpecParse::Invalid(
                "Invalid line number '0': line numbers are 1-based (>= 1).".to_string(),
            ),
            None,
        ));
    }
    let Ok(col) = col_raw.parse::<u32>() else {
        return Some((
            path_part,
            LineSpecParse::Invalid(format!("Invalid column number '{col_raw}'.")),
            None,
        ));
    };
    Some((
        path_part,
        LineSpecParse::Valid(line, None),
        Some(col.max(1)),
    ))
}

/// Strips trailing `:line`, `:line:col`, or `:start-end` suffix from a path-like target without
/// stripping Windows drive colons (`C:`). Rejects malformed numeric ranges such as `:0-5` or `:50-10`.
pub fn parse_target_line_spec(target: &str) -> (&str, LineSpecParse) {
    let parsed = parse_target_line_col_spec(target);
    (parsed.path, parsed.line_spec)
}

/// Convenience helper returning `(path_part, Option<(start, end)>)` (ignoring invalid ranges).
pub fn strip_line_spec(target: &str) -> (&str, Option<(usize, Option<usize>)>) {
    match parse_target_line_spec(target) {
        (p, LineSpecParse::Valid(s, e)) => (p, Some((s, e))),
        (p, _) => (p, None),
    }
}

/// Degrades `<alias>::<path>:<line>:<col>` or `<path>:<line>:<col>` to `<alias>::<path>:<line>` / `<path>:<line>`.
pub fn degrade_target_line_col(units: &[WorkspaceUnit], target: &str) -> Option<String> {
    let trimmed = target.trim();
    let (alias_prefix, unaliased) = match split_known_alias(units, trimmed) {
        Some((u, rest)) => (Some(u.alias.as_str()), rest),
        None => (None, trimmed),
    };
    let parsed = parse_target_line_col_spec(unaliased);
    let LineSpecParse::Valid(line, None) = parsed.line_spec else {
        return None;
    };
    parsed.column?;
    Some(match alias_prefix {
        Some(alias) => format!("{alias}::{}:{line}", parsed.path),
        None => format!("{}:{line}", parsed.path),
    })
}

/// Appends `:line`, `:line:col`, or `:start-end` back onto a rebased file path.
pub fn append_line_col_suffix(
    out: &mut String,
    line_spec: &LineSpecParse,
    column: Option<u32>,
) {
    if let LineSpecParse::Valid(start, end) = line_spec {
        match (end, column) {
            (Some(e), _) => out.push_str(&format!(":{start}-{e}")),
            (None, Some(c)) => out.push_str(&format!(":{start}:{c}")),
            (None, None) => out.push_str(&format!(":{start}")),
        }
    }
}

/// Parses `"40-80"` or `"40"` strictly, distinguishing non-range text (`None`) from invalid numeric ranges (`Invalid`).
pub fn parse_line_range_checked(spec: &str) -> LineSpecParse {
    let s = spec.trim();
    if s.is_empty() {
        return LineSpecParse::None;
    }
    if let Some((a, b)) = s.split_once('-') {
        let a = a.trim();
        let b = b.trim();
        if !a.is_empty()
            && !b.is_empty()
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
        {
            let Ok(start) = a.parse::<usize>() else {
                return LineSpecParse::Invalid(format!("Invalid line range '{s}'."));
            };
            let Ok(end) = b.parse::<usize>() else {
                return LineSpecParse::Invalid(format!("Invalid line range '{s}'."));
            };
            if start == 0 || end == 0 {
                return LineSpecParse::Invalid(format!(
                    "Invalid line range '{s}': line numbers are 1-based (>= 1)."
                ));
            }
            if end < start {
                return LineSpecParse::Invalid(format!(
                    "Invalid line range '{s}': end line ({end}) must be >= start line ({start})."
                ));
            }
            return LineSpecParse::Valid(start, Some(end));
        }
        return LineSpecParse::None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        let Ok(line) = s.parse::<usize>() else {
            return LineSpecParse::Invalid(format!("Invalid line number '{s}'."));
        };
        if line == 0 {
            return LineSpecParse::Invalid(
                "Invalid line number '0': line numbers are 1-based (>= 1).".to_string(),
            );
        }
        return LineSpecParse::Valid(line, None);
    }
    LineSpecParse::None
}

/// Parses `"40-80"` or `"40"` into `Option<(start, end)>`.
pub fn parse_line_range(spec: &str) -> Option<(usize, Option<usize>)> {
    match parse_line_range_checked(spec) {
        LineSpecParse::Valid(s, e) => Some((s, e)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_relative_and_windows_drive_line_col_targets() {
        let rel = parse_target_line_col_spec("crates/x/src/a.rs:14:11");
        assert_eq!(rel.path, "crates/x/src/a.rs");
        assert_eq!(rel.line_spec, LineSpecParse::Valid(14, None));
        assert_eq!(rel.column, Some(11));

        let win = parse_target_line_col_spec(r"C:\abs\path.rs:14:11");
        assert_eq!(win.path, r"C:\abs\path.rs");
        assert_eq!(win.line_spec, LineSpecParse::Valid(14, None));
        assert_eq!(win.column, Some(11));

        let win_line_only = parse_target_line_col_spec(r"C:\abs\path.rs:14");
        assert_eq!(win_line_only.path, r"C:\abs\path.rs");
        assert_eq!(win_line_only.line_spec, LineSpecParse::Valid(14, None));
        assert_eq!(win_line_only.column, None);

        let drive_rel = parse_target_line_col_spec("C:14:11");
        assert_eq!(drive_rel.path, "C:14");
        assert_eq!(drive_rel.line_spec, LineSpecParse::Valid(11, None));
        assert_eq!(drive_rel.column, None);

        assert_eq!(
            degrade_target_line_col(&[], r"C:\abs\path.rs:14:11").as_deref(),
            Some(r"C:\abs\path.rs:14")
        );
        assert_eq!(degrade_target_line_col(&[], "src/a.rs:14"), None);
    }
}
