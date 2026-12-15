//! Compact read helpers: `excludeTests` parsing, Rust `#[cfg(test)]` block detection
//! via `tree-sitter-rust`, and one-line signature compaction for dense outlines.

use serde_json::Value;

/// Extracts `excludeTests` (or `exclude_tests`) boolean flag from top-level or `arguments`.
pub fn parse_exclude_tests_flag(params: &Value) -> bool {
    let raw = params
        .get("excludeTests")
        .or_else(|| params.get("exclude_tests"))
        .or_else(|| {
            params
                .get("arguments")
                .and_then(|a| a.get("excludeTests").or_else(|| a.get("exclude_tests")))
        });
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        _ => false,
    }
}

/// Returns sorted 1-based inclusive `(start_line, end_line)` spans of `#[cfg(test)]` items
/// (typically `#[cfg(test)] mod tests { ... }`) in a Rust source file.
pub fn rust_cfg_test_line_ranges(source: &str) -> Vec<(usize, usize)> {
    let mut parser = tree_sitter::Parser::new();
    if parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .is_err()
    {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let root = tree.root_node();
    let bytes = source.as_bytes();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    collect_cfg_test_spans(root, bytes, &mut ranges);
    ranges.sort_by_key(|&(s, _)| s);
    // Merge overlapping/nested ranges.
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 + 1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

fn collect_cfg_test_spans(
    node: tree_sitter::Node<'_>,
    bytes: &[u8],
    out: &mut Vec<(usize, usize)>,
) {
    let mut cursor = node.walk();
    let children: Vec<tree_sitter::Node<'_>> = node.children(&mut cursor).collect();
    let mut pending_cfg_test_start: Option<usize> = None;

    for child in &children {
        match child.kind() {
            "attribute_item" => {
                let txt = child.utf8_text(bytes).unwrap_or("");
                let compact: String = txt.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.contains("cfg(test)")
                    || compact.contains("cfg(all(test,")
                    || compact.contains(",test))")
                {
                    let start = child.start_position().row + 1;
                    pending_cfg_test_start = Some(
                        pending_cfg_test_start
                            .map_or(start, |prev| prev.min(start)),
                    );
                }
            }
            "line_comment" | "block_comment" => {
                // Keep pending attribute across interleaved comments.
            }
            _ => {
                if let Some(attr_start) = pending_cfg_test_start.take() {
                    let end = child.end_position().row + 1;
                    out.push((attr_start, end));
                    continue;
                }
                if matches!(
                    child.kind(),
                    "mod_item" | "declaration_list" | "impl_item" | "source_file"
                ) {
                    collect_cfg_test_spans(*child, bytes, out);
                }
            }
        }
    }
}

/// Returns true if 1-based line `ln` falls inside any `(start, end)` span.
pub fn line_in_ranges(ln: usize, ranges: &[(usize, usize)]) -> Option<(usize, usize)> {
    ranges
        .iter()
        .copied()
        .find(|&(s, e)| ln >= s && ln <= e)
}

/// Collapses multi-line whitespace in a declaration signature to one clean line,
/// trimming padding inside parens/brackets and capping at `max_chars`.
pub fn collapse_signature_one_line(sig: &str, max_chars: usize) -> String {
    let mut collapsed = String::with_capacity(sig.len().min(max_chars + 4));
    let mut prev_ws = false;
    for ch in sig.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    let tidy = collapsed
        .replace("( ", "(")
        .replace(", )", ")")
        .replace(" )", ")")
        .replace(",)", ")");
    if tidy.chars().count() <= max_chars {
        tidy
    } else {
        let mut out: String = tidy.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_rust_cfg_test_module_and_collapses_multiline_signatures() {
        let src = r#"pub fn prod_fn() -> i32 {
    42
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_works() {
        assert_eq!(prod_fn(), 42);
    }
}
"#;
        let ranges = rust_cfg_test_line_ranges(src);
        assert_eq!(ranges, vec![(5, 13)]);
        assert!(line_in_ranges(2, &ranges).is_none());
        assert_eq!(line_in_ranges(8, &ranges), Some((5, 13)));

        let multi = "pub(super) fn compute(\n    a: &Project,\n    b: usize,\n) -> Result<Plan, Error>";
        assert_eq!(
            collapse_signature_one_line(multi, 160),
            "pub(super) fn compute(a: &Project, b: usize) -> Result<Plan, Error>"
        );
    }
}
