//! Self-sufficient `oldText` matching diagnostics, multi-occurrence selectors (`occurrence`,
//! `lineHint`), and nearest-snippet hints for failed patches.

use serde_json::Value;

use super::patch::{
    count_leading_indent, line_span_to_bytes, reindent_relative_patch, split_pattern_lines,
    split_slice_lines,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OccurrenceSelector {
    Unique,
    Index(usize), // 1-based
    All,
}

pub(super) fn parse_occurrence_selector(obj: &Value) -> Result<OccurrenceSelector, String> {
    let raw = obj
        .get("occurrence")
        .or_else(|| obj.get("arguments").and_then(|a| a.get("occurrence")));
    match raw {
        None | Some(Value::Null) => Ok(OccurrenceSelector::Unique),
        Some(Value::Number(n)) => {
            let idx = n
                .as_u64()
                .filter(|&v| v >= 1)
                .ok_or_else(|| "arguments.occurrence must be >= 1 or \"all\".".to_string())?;
            Ok(OccurrenceSelector::Index(idx as usize))
        }
        Some(Value::String(s)) => {
            let t = s.trim().to_ascii_lowercase();
            if t.is_empty() || t == "unique" {
                Ok(OccurrenceSelector::Unique)
            } else if t == "all" || t == "*" {
                Ok(OccurrenceSelector::All)
            } else if let Ok(idx) = t.parse::<usize>() {
                if idx >= 1 {
                    Ok(OccurrenceSelector::Index(idx))
                } else {
                    Err("arguments.occurrence must be >= 1 or \"all\".".to_string())
                }
            } else {
                Err(format!(
                    "Invalid arguments.occurrence '{s}'; pass a 1-based integer or \"all\"."
                ))
            }
        }
        _ => Err("arguments.occurrence must be a 1-based integer or \"all\".".to_string()),
    }
}

pub(super) fn parse_line_hint(obj: &Value) -> Option<usize> {
    obj.get("lineHint")
        .or_else(|| obj.get("line_hint"))
        .or_else(|| {
            obj.get("arguments")
                .and_then(|a| a.get("lineHint").or_else(|| a.get("line_hint")))
        })
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .filter(|&n| n >= 1)
        .map(|n| n as usize)
}

#[derive(Clone, Debug)]
struct FoundSpan {
    abs_start: usize,
    abs_end: usize,
    line_1based: usize,
    replacement: String,
}

/// Applies `old_text -> new_text` inside `span_lines` with support for `occurrence`, `line_hint`,
/// indent-tolerant matching, multi-match line listings, and nearest-snippet hints on miss.
#[cfg(test)]
pub(super) fn apply_scoped_text_patch_enhanced(
    full: &str,
    span_lines: Option<(usize, usize)>,
    old_text: &str,
    new_text: &str,
    occurrence: OccurrenceSelector,
    line_hint: Option<usize>,
) -> Result<String, String> {
    apply_scoped_text_patch_with_context(
        full,
        None,
        span_lines,
        None,
        old_text,
        new_text,
        occurrence,
        line_hint,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_scoped_text_patch_with_context(
    full: &str,
    rel_file: Option<&str>,
    span_lines: Option<(usize, usize)>,
    resolved_symbol: Option<&str>,
    old_text: &str,
    new_text: &str,
    occurrence: OccurrenceSelector,
    line_hint: Option<usize>,
) -> Result<String, String> {
    let (byte_start, byte_end) = match span_lines {
        Some((s, e)) => line_span_to_bytes(full, s, e)?,
        None => (0, full.len()),
    };
    let slice = &full[byte_start..byte_end];
    let line_ending = if full.contains("\r\n") { "\r\n" } else { "\n" };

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

    let mut matches = find_exact_matches(full, byte_start, slice, &eff_old, &eff_new);
    if matches.is_empty() {
        matches = find_indent_tolerant_matches(full, byte_start, slice, old_text, new_text, line_ending);
    }

    if matches.is_empty() {
        let base_line = byte_offset_to_line_1based(full, byte_start);
        let fuzzy = find_best_fuzzy_match(slice, base_line, old_text);
        let hint = fuzzy
            .as_ref()
            .map(|(center, _)| format_nearest_snippet_lines(slice, base_line, *center))
            .unwrap_or_default();
        let tip = format_old_text_miss_tip(
            full,
            rel_file.unwrap_or("<file>"),
            fuzzy.map(|(_, ln)| ln),
            line_hint,
            span_lines,
            resolved_symbol,
        );
        return Err(format!(
            "arguments.oldText was not found inside the target scope.{hint}{tip}"
        ));
    }

    match occurrence {
        OccurrenceSelector::All => Ok(apply_spans(full, &matches)),
        OccurrenceSelector::Index(idx_1based) => {
            if idx_1based == 0 || idx_1based > matches.len() {
                let listing = format_match_locations(full, &matches);
                return Err(format!(
                    "arguments.occurrence={idx_1based} is out of range (found {} match(es)):{listing}",
                    matches.len()
                ));
            }
            Ok(apply_spans(full, &[matches[idx_1based - 1].clone()]))
        }
        OccurrenceSelector::Unique => {
            if matches.len() == 1 {
                return Ok(apply_spans(full, &[matches[0].clone()]));
            }
            if let Some(hint) = line_hint {
                let mut scored: Vec<(usize, usize)> = matches
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (m.line_1based.abs_diff(hint), i))
                    .collect();
                scored.sort_by_key(|&(dist, _)| dist);
                if scored.len() >= 2 && scored[0].0 < scored[1].0 {
                    return Ok(apply_spans(full, &[matches[scored[0].1].clone()]));
                }
            }
            let listing = format_match_locations(full, &matches);
            Err(format!(
                "arguments.oldText matched multiple locations ({}) inside the target scope; include more surrounding text, or pass occurrence (1..={}) or lineHint:<line>:{listing}",
                matches.len(),
                matches.len()
            ))
        }
    }
}

fn find_exact_matches(
    full: &str,
    byte_start: usize,
    slice: &str,
    eff_old: &str,
    eff_new: &str,
) -> Vec<FoundSpan> {
    if eff_old.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = slice[pos..].find(eff_old) {
        let abs_start = byte_start + pos + rel;
        let abs_end = abs_start + eff_old.len();
        out.push(FoundSpan {
            abs_start,
            abs_end,
            line_1based: byte_offset_to_line_1based(full, abs_start),
            replacement: eff_new.to_string(),
        });
        pos += rel + eff_old.len().max(1);
    }
    out
}

fn find_indent_tolerant_matches(
    full: &str,
    byte_start: usize,
    scope_slice: &str,
    old_text: &str,
    new_text: &str,
    line_ending: &str,
) -> Vec<FoundSpan> {
    let scope_lines = split_slice_lines(scope_slice);
    let (old_lines, had_trailing_break) = split_pattern_lines(old_text);
    if old_lines.is_empty() || old_lines.len() > scope_lines.len() {
        return Vec::new();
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
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut i = 0usize;
    while i <= scope_lines.len() - old_lines.len() {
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
            i += 1;
            continue;
        }

        let mut rel_ok = true;
        for k in 0..old_lines.len() {
            if old_trimmed[k].is_empty() {
                continue;
            }
            let expected_rel = old_indents[k] - old_min_indent;
            let actual_rel = scope_lines[i + k].indent_len.saturating_sub(window_min);
            if expected_rel != actual_rel {
                rel_ok = false;
                break;
            }
        }
        if !rel_ok {
            i += 1;
            continue;
        }

        let first_sl = &scope_lines[i];
        let last_sl = &scope_lines[i + old_lines.len() - 1];
        let abs_start = byte_start + first_sl.start;
        let abs_end = byte_start
            + if had_trailing_break {
                last_sl.end_with_break
            } else {
                last_sl.end
            };
        let target_base_indent: String = scope_lines[i..i + old_lines.len()]
            .iter()
            .find(|sl| !sl.trimmed.is_empty() && sl.indent_len == window_min)
            .map(|sl| scope_slice[sl.start..sl.start + sl.indent_len].to_string())
            .unwrap_or_default();
        let replacement = reindent_relative_patch(
            new_text,
            old_min_indent,
            &target_base_indent,
            line_ending,
            had_trailing_break,
        );
        out.push(FoundSpan {
            abs_start,
            abs_end,
            line_1based: byte_offset_to_line_1based(full, abs_start),
            replacement,
        });
        i += old_lines.len();
    }
    out
}

fn apply_spans(full: &str, spans: &[FoundSpan]) -> String {
    let mut sorted = spans.to_vec();
    sorted.sort_by_key(|s| s.abs_start);
    let mut out = String::with_capacity(full.len());
    let mut cursor = 0usize;
    for s in &sorted {
        if s.abs_start < cursor {
            continue;
        }
        out.push_str(&full[cursor..s.abs_start]);
        out.push_str(&s.replacement);
        cursor = s.abs_end;
    }
    out.push_str(&full[cursor..]);
    out
}

fn byte_offset_to_line_1based(full: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(full.len());
    full[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

fn format_match_locations(full: &str, matches: &[FoundSpan]) -> String {
    let lines: Vec<&str> = full.lines().collect();
    let mut out = String::new();
    for (idx, m) in matches.iter().take(10).enumerate() {
        let preview = lines
            .get(m.line_1based.saturating_sub(1))
            .map(|l| l.trim())
            .unwrap_or("");
        let clipped = clip_preview(preview, 90);
        out.push_str(&format!("\n  [{}] L{}: {}", idx + 1, m.line_1based, clipped));
    }
    if matches.len() > 10 {
        out.push_str(&format!("\n  ... (+{} more)", matches.len() - 10));
    }
    out
}

fn find_best_fuzzy_match(
    slice: &str,
    base_line_1based: usize,
    old_text: &str,
) -> Option<(usize, usize)> {
    let anchor = old_text
        .lines()
        .map(str::trim)
        .filter(|l| l.len() >= 4)
        .max_by_key(|l| l.len())
        .or_else(|| old_text.lines().map(str::trim).find(|l| !l.is_empty()))?;
    let anchor_tokens = extract_tokens(anchor);
    if anchor_tokens.is_empty() {
        return None;
    }

    let mut best_idx: Option<usize> = None;
    let mut best_score = 0usize;
    for (idx, line) in slice.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let line_tokens = extract_tokens(trimmed);
        if line_tokens.is_empty() {
            continue;
        }
        let overlap = anchor_tokens
            .iter()
            .filter(|t| line_tokens.iter().any(|lt| lt == *t))
            .count();
        let score = overlap * 100 / anchor_tokens.len().max(1);
        if score > best_score && overlap >= 1 {
            best_score = score;
            best_idx = Some(idx);
        }
    }

    let center = best_idx?;
    (best_score >= 35).then_some((center, base_line_1based + center))
}

fn format_nearest_snippet_lines(slice: &str, base_line_1based: usize, center: usize) -> String {
    let lines: Vec<&str> = slice.lines().collect();
    if center >= lines.len() {
        return String::new();
    }
    let start = center.saturating_sub(2);
    let end = (center + 4).min(lines.len().saturating_sub(1));
    let mut out = format!("\nNearest lines near L{}:", base_line_1based + center);
    for (offset, line) in lines[start..=end].iter().enumerate() {
        let ln = base_line_1based + start + offset;
        out.push_str(&format!("\n  {ln}: {}", clip_preview(line, 110)));
    }
    out
}

fn format_old_text_miss_tip(
    full: &str,
    rel_file: &str,
    fuzzy_line: Option<usize>,
    line_hint: Option<usize>,
    span_lines: Option<(usize, usize)>,
    resolved_symbol: Option<&str>,
) -> String {
    let anchor_line = fuzzy_line
        .or(line_hint)
        .or_else(|| span_lines.map(|(s, _)| s));
    let nearest_sym = anchor_line
        .and_then(|ln| find_enclosing_rust_symbol(full, ln))
        .or_else(|| {
            if span_lines.is_some() {
                resolved_symbol.map(ToString::to_string)
            } else {
                None
            }
        })
        .unwrap_or_else(|| "<symbol>".to_string());
    format!(
        "\nTip: if you are replacing a whole symbol, use target=\"{rel_file}::{nearest_sym}\", position=\"replace\", code=... (no oldText needed)."
    )
}

fn find_enclosing_rust_symbol(full: &str, line_1based: usize) -> Option<String> {
    let decls = crate::syntax::parse_declarations(full);
    let enclosing = decls
        .iter()
        .filter(|d| d.kind != "impl" && d.kind != "mod" && line_1based >= d.start_line && line_1based <= d.end_line)
        .min_by_key(|d| d.end_line.saturating_sub(d.start_line))
        .or_else(|| {
            decls
                .iter()
                .filter(|d| d.kind != "impl" && line_1based >= d.start_line && line_1based <= d.end_line)
                .min_by_key(|d| d.end_line.saturating_sub(d.start_line))
        })?;
    Some(match &enclosing.container {
        Some(c) => format!("{c}::{}", enclosing.name),
        None => enclosing.name.clone(),
    })
}

fn extract_tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            if cur.len() >= 2 {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 2 {
        out.push(cur);
    }
    out.sort();
    out.dedup();
    out
}

fn clip_preview(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
