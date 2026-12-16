//! TypeScript & Angular `refactor(operation="edit")` spec parsing, `oldText` matching,
//! `occurrence` (`1..=N` / `"all"`) and `lineHint` selection, and indent-tolerant patching.

use serde_json::Value;

use crate::backend::get_arg_str;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OccurrenceSelector {
    Unique,
    Index(usize), // 1-based
    All,
}

pub(crate) struct TsEditSpec {
    pub(crate) target: String,
    pub(crate) explicit_pos: Option<String>,
    pub(crate) code: String,
    pub(crate) old_text: Option<String>,
    pub(crate) new_text: Option<String>,
    pub(crate) create: bool,
    pub(crate) overwrite: bool,
    pub(crate) occurrence: OccurrenceSelector,
    pub(crate) line_hint: Option<usize>,
}

fn obj_or_args_str<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)
        .or_else(|| obj.get("arguments").and_then(|a| a.get(key)))
        .and_then(Value::as_str)
}

fn obj_or_args_bool(obj: &Value, key: &str, default: bool) -> bool {
    let raw = obj
        .get(key)
        .or_else(|| obj.get("arguments").and_then(|a| a.get(key)));
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => true,
            "false" | "0" | "no" => false,
            _ => default,
        },
        _ => default,
    }
}

fn parse_occurrence_selector(obj: &Value) -> Result<OccurrenceSelector, String> {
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

fn parse_line_hint(obj: &Value) -> Option<usize> {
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

pub(crate) fn parse_ts_edit_specs(
    op: &str,
    default_target: &str,
    params: &Value,
) -> Result<Vec<TsEditSpec>, String> {
    let args = params.get("arguments").filter(|v| v.is_object());
    let edits_arr = params
        .get("edits")
        .or_else(|| args.and_then(|a| a.get("edits")))
        .and_then(Value::as_array);
    if let Some(arr) = edits_arr {
        if arr.is_empty() {
            let has_single_payload = get_arg_str(params, "oldText").is_some()
                || get_arg_str(params, "old_text").is_some()
                || get_arg_str(params, "code").is_some()
                || get_arg_str(params, "newText").is_some()
                || get_arg_str(params, "new_text").is_some()
                || get_arg_str(params, "content").is_some();
            if !has_single_payload {
                return Err("arguments.edits must not be empty.".to_string());
            }
        } else {
            let mut specs = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                if !item.is_object() {
                    return Err(format!("arguments.edits[{i}] must be an object."));
                }
                let tgt = item
                    .get("target")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(default_target);
                if tgt.is_empty() {
                    return Err(format!(
                        "arguments.edits[{i}] requires a target (or top-level target)."
                    ));
                }
                let spec = parse_single_spec(op, tgt, item)
                    .map_err(|e| format!("arguments.edits[{i}] ({tgt}): {e}"))?;
                specs.push(spec);
            }
            return Ok(specs);
        }
    }
    if default_target.is_empty() {
        return Err(
            "refactor(operation=\"edit\") requires a target (symbol handle, file::symbol, Type::method, file:start-end, or file path) or arguments.edits."
                .to_string(),
        );
    }
    Ok(vec![parse_single_spec(op, default_target, params)?])
}

fn parse_single_spec(op: &str, target: &str, obj: &Value) -> Result<TsEditSpec, String> {
    let raw_pos = obj_or_args_str(obj, "position")
        .or_else(|| obj_or_args_str(obj, "action"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let explicit_pos = raw_pos.or_else(|| {
        if op == "add_member" {
            Some("add_member".to_string())
        } else {
            None
        }
    });
    let create = obj_or_args_bool(obj, "create", false)
        || explicit_pos
            .as_deref()
            .is_some_and(|p| matches!(p, "create" | "create_file"))
        || op == "create_file";
    let overwrite = obj_or_args_bool(obj, "overwrite", false);
    let old_text = obj_or_args_str(obj, "oldText")
        .or_else(|| obj_or_args_str(obj, "old_text"))
        .map(ToString::to_string);
    let new_text = obj_or_args_str(obj, "newText")
        .or_else(|| obj_or_args_str(obj, "new_text"))
        .or_else(|| obj_or_args_str(obj, "code"))
        .or_else(|| obj_or_args_str(obj, "content"))
        .map(ToString::to_string);
    let code_opt = obj_or_args_str(obj, "code")
        .or_else(|| obj_or_args_str(obj, "newText"))
        .or_else(|| obj_or_args_str(obj, "new_text"))
        .or_else(|| obj_or_args_str(obj, "content"))
        .map(ToString::to_string);

    if old_text.is_none() && code_opt.as_deref().is_none_or(|c| c.trim().is_empty()) {
        return Err(
            "refactor(operation=\"edit\") requires arguments.code (or arguments.oldText + arguments.newText)."
                .to_string(),
        );
    }
    if old_text.is_some() && new_text.is_none() {
        return Err(
            "refactor(operation=\"edit\") with arguments.oldText requires arguments.newText (or arguments.code)."
                .to_string(),
        );
    }

    let occurrence = parse_occurrence_selector(obj)?;
    let line_hint = parse_line_hint(obj);

    Ok(TsEditSpec {
        target: target.to_string(),
        explicit_pos,
        code: code_opt.unwrap_or_default(),
        old_text,
        new_text,
        create,
        overwrite,
        occurrence,
        line_hint,
    })
}

#[derive(Clone, Debug)]
struct TsFoundSpan {
    abs_start: usize,
    abs_end: usize,
    line_1based: usize,
    replacement: String,
}

struct TsSliceLine<'a> {
    start: usize,
    end: usize,
    end_with_break: usize,
    indent_len: usize,
    trimmed: &'a str,
}

pub(crate) fn apply_patch_enhanced(
    full: &str,
    ctx: &crate::refactor_symbol_edit::TsPatchContext<'_>,
    old_text: &str,
    new_text: &str,
    occurrence: OccurrenceSelector,
    line_hint: Option<usize>,
) -> Result<String, String> {
    if old_text.is_empty() {
        return Err("oldText must not be empty.".to_string());
    }
    let (byte_start, byte_end) = match ctx.span_lines {
        Some((s, e)) => ts_line_span_to_bytes(full, s, e)?,
        None => (0, full.len()),
    };
    let slice = &full[byte_start..byte_end];
    let eol = if full.contains("\r\n") { "\r\n" } else { "\n" };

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

    let mut matches = find_ts_exact_matches(full, byte_start, slice, &eff_old, &eff_new);
    if matches.is_empty() {
        matches = find_ts_indent_tolerant_matches(full, byte_start, slice, old_text, new_text, eol);
    }

    if matches.is_empty() {
        let base_line_1based = ctx.span_lines.map_or(1, |(s, _)| s.max(1));
        return Err(crate::refactor_symbol_edit::format_ts_old_text_miss_error(
            full,
            ctx,
            slice,
            base_line_1based,
            old_text,
            line_hint,
        ));
    }

    match occurrence {
        OccurrenceSelector::All => Ok(apply_ts_spans(full, &matches)),
        OccurrenceSelector::Index(idx_1based) => {
            if idx_1based == 0 || idx_1based > matches.len() {
                let listing = format_ts_match_locations(full, &matches);
                return Err(format!(
                    "arguments.occurrence={idx_1based} is out of range (found {} match(es)):{listing}",
                    matches.len()
                ));
            }
            Ok(apply_ts_spans(full, &[matches[idx_1based - 1].clone()]))
        }
        OccurrenceSelector::Unique => {
            if matches.len() == 1 {
                return Ok(apply_ts_spans(full, &[matches[0].clone()]));
            }
            if let Some(hint) = line_hint {
                let mut scored: Vec<(usize, usize)> = matches
                    .iter()
                    .enumerate()
                    .map(|(i, m)| (m.line_1based.abs_diff(hint), i))
                    .collect();
                scored.sort_by_key(|&(dist, _)| dist);
                if scored.len() >= 2 && scored[0].0 < scored[1].0 {
                    return Ok(apply_ts_spans(full, &[matches[scored[0].1].clone()]));
                }
            }
            let listing = format_ts_match_locations(full, &matches);
            Err(format!(
                "arguments.oldText matched multiple locations ({}) inside the target scope; include more surrounding text, or pass occurrence (1..={}) or lineHint:<line>:{listing}",
                matches.len(),
                matches.len()
            ))
        }
    }
}

fn find_ts_exact_matches(
    full: &str,
    byte_start: usize,
    slice: &str,
    eff_old: &str,
    eff_new: &str,
) -> Vec<TsFoundSpan> {
    if eff_old.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = slice[pos..].find(eff_old) {
        let abs_start = byte_start + pos + rel;
        let abs_end = abs_start + eff_old.len();
        out.push(TsFoundSpan {
            abs_start,
            abs_end,
            line_1based: ts_byte_offset_to_line_1based(full, abs_start),
            replacement: eff_new.to_string(),
        });
        pos += rel + eff_old.len().max(1);
    }
    out
}

fn find_ts_indent_tolerant_matches(
    full: &str,
    byte_start: usize,
    scope_slice: &str,
    old_text: &str,
    new_text: &str,
    eol: &str,
) -> Vec<TsFoundSpan> {
    let scope_lines = ts_split_slice_lines(scope_slice);
    let (old_lines, had_trailing_break) = ts_split_pattern_lines(old_text);
    if old_lines.is_empty() || old_lines.len() > scope_lines.len() {
        return Vec::new();
    }

    let old_trimmed: Vec<&str> = old_lines.iter().map(|l| l.trim()).collect();
    let old_indents: Vec<usize> = old_lines.iter().map(|l| ts_count_leading_indent(l)).collect();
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
        let replacement = ts_reindent_relative_patch(
            new_text,
            old_min_indent,
            &target_base_indent,
            eol,
            had_trailing_break,
        );
        out.push(TsFoundSpan {
            abs_start,
            abs_end,
            line_1based: ts_byte_offset_to_line_1based(full, abs_start),
            replacement,
        });
        i += old_lines.len();
    }
    out
}

fn apply_ts_spans(full: &str, spans: &[TsFoundSpan]) -> String {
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

fn ts_byte_offset_to_line_1based(full: &str, byte_offset: usize) -> usize {
    let clamped = byte_offset.min(full.len());
    full[..clamped].bytes().filter(|&b| b == b'\n').count() + 1
}

fn ts_line_span_to_bytes(full: &str, start_line: usize, end_line: usize) -> Result<(usize, usize), String> {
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

fn ts_split_slice_lines(text: &str) -> Vec<TsSliceLine<'_>> {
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
        lines.push(TsSliceLine {
            start,
            end,
            end_with_break: pos,
            indent_len: ts_count_leading_indent(raw),
            trimmed: raw.trim(),
        });
    }
    lines
}

fn ts_split_pattern_lines(text: &str) -> (Vec<String>, bool) {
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

fn ts_count_leading_indent(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count()
}

fn ts_reindent_relative_patch(
    new_text: &str,
    old_base_indent: usize,
    target_base_indent: &str,
    eol: &str,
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
            out.push_str(eol);
        }
        if line.trim().is_empty() {
            continue;
        }
        let own = ts_count_leading_indent(line);
        let strip = old_base_indent.min(own);
        out.push_str(target_base_indent);
        out.push_str(&line[strip..]);
    }
    if keep_trailing_break || new_had_trailing {
        out.push_str(eol);
    }
    out
}

fn format_ts_match_locations(full: &str, matches: &[TsFoundSpan]) -> String {
    let lines: Vec<&str> = full.lines().collect();
    let mut out = String::new();
    for (idx, m) in matches.iter().take(10).enumerate() {
        let preview = lines
            .get(m.line_1based.saturating_sub(1))
            .map(|l| l.trim())
            .unwrap_or("");
        let clipped = if preview.chars().count() <= 90 {
            preview.to_string()
        } else {
            let mut s: String = preview.chars().take(89).collect();
            s.push('…');
            s
        };
        out.push_str(&format!("\n  [{}] L{}: {}", idx + 1, m.line_1based, clipped));
    }
    if matches.len() > 10 {
        out.push_str(&format!("\n  ... (+{} more)", matches.len() - 10));
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::backend::TsWorkspaceBackend;
    use serde_json::json;
    use tempfile::tempdir;

    #[tokio::test]
    async fn ts_edit_supports_occurrence_and_line_hint_in_preview_without_touching_disk() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        tokio::fs::create_dir_all(root.join("src")).await.unwrap();
        let src_path = root.join("src/dup.ts");
        let original = "export function a(): number {\n  return 42;\n}\n\nexport function b(): number {\n  return 42;\n}\n";
        tokio::fs::write(&src_path, original).await.unwrap();

        let backend = TsWorkspaceBackend::new(root.to_path_buf());

        // 0. Without selector -> matches multiple locations and includes occurrence/lineHint advice.
        let amb = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/dup.ts",
                    "mode": "preview",
                    "arguments": { "oldText": "return 42;", "newText": "return 99;" }
                }),
            )
            .await;
        assert_eq!(amb.status, "error");
        assert!(amb.summary.contains("matched multiple locations (2)"), "{}", amb.summary);
        assert!(amb.summary.contains("occurrence") && amb.summary.contains("lineHint"), "{}", amb.summary);

        // 1. occurrence = 1
        let occ1 = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/dup.ts",
                    "mode": "preview",
                    "arguments": { "oldText": "return 42;", "newText": "return 1;", "occurrence": 1 }
                }),
            )
            .await;
        assert_eq!(occ1.status, "ok", "occ1 failed: {}", occ1.summary);
        let diff1 = occ1.data.as_ref().unwrap()["diff"][0]["changes"].to_string();
        assert!(
            diff1.contains("@@ -1,3") && diff1.contains("+  return 1;") && !diff1.contains("@@ -5,3"),
            "diff1={diff1}"
        );

        // 2. occurrence = 2
        let occ2 = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/dup.ts",
                    "mode": "preview",
                    "arguments": { "oldText": "return 42;", "newText": "return 2;", "occurrence": 2 }
                }),
            )
            .await;
        assert_eq!(occ2.status, "ok", "occ2 failed: {}", occ2.summary);
        let diff2 = occ2.data.as_ref().unwrap()["diff"][0]["changes"].to_string();
        assert!(
            diff2.contains("@@ -5,3") && diff2.contains("+  return 2;") && !diff2.contains("@@ -1,3"),
            "diff2={diff2}"
        );

        // 3. occurrence = "all"
        let occ_all = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/dup.ts",
                    "mode": "preview",
                    "arguments": { "oldText": "return 42;", "newText": "return 7;", "occurrence": "all" }
                }),
            )
            .await;
        assert_eq!(occ_all.status, "ok", "occ_all failed: {}", occ_all.summary);
        let diff_all = occ_all.data.as_ref().unwrap()["diff"][0]["changes"].to_string();
        assert!(
            diff_all.contains("@@ -1,3") && diff_all.contains("@@ -5,3") && diff_all.contains("+  return 7;"),
            "diff_all={diff_all}"
        );

        // 4. lineHint = 6 selects second function
        let hinted = backend
            .handle_tool(
                "refactor",
                json!({
                    "operation": "edit",
                    "target": "src/dup.ts",
                    "mode": "preview",
                    "arguments": { "oldText": "return 42;", "newText": "return 66;", "lineHint": 6 }
                }),
            )
            .await;
        assert_eq!(hinted.status, "ok", "lineHint failed: {}", hinted.summary);
        let diff_hint = hinted.data.as_ref().unwrap()["diff"][0]["changes"].to_string();
        assert!(
            diff_hint.contains("@@ -5,3") && diff_hint.contains("+  return 66;") && !diff_hint.contains("@@ -1,3"),
            "diff_hint={diff_hint}"
        );

        // Preview MUST leave file on disk untouched.
        assert_eq!(std::fs::read_to_string(&src_path).unwrap(), original);
    }
}
