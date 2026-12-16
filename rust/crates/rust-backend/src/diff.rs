//! Compact Myers unified-hunk line diff for Rust refactoring outputs.
//!
//! Replaces naive index-by-index line comparisons so inserting or deleting lines near the top
//! of a file only reports the genuinely changed hunks instead of every shifted trailing line.

const MAX_MYERS_D: usize = 256;
const CONTEXT_LINES: usize = 1;
const MAX_EMITTED_LINES: usize = 45;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp {
    Equal(usize, usize), // (old_idx, new_idx) 0-based in full document
    Delete(usize),       // old_idx
    Insert(usize),       // new_idx
}

/// Computes `(changed_lines, compact_hunk_lines)` between `before` and `after`.
///
/// `changed_lines` counts genuinely added + deleted lines (never shifted unchanged lines).
/// `compact_hunk_lines` contains unified hunk headers (`@@ -a,b +c,d @@`) with 1 line of context
/// and `-`/`+` lines, bounded so tool output never bloats or spills.
pub fn compute_compact_line_diff(before: &str, after: &str) -> (usize, Vec<String>) {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();

    if old_lines == new_lines {
        return (0, Vec::new());
    }

    // Trim identical prefix & suffix in O(N) before running Myers on the middle slice.
    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mid_ops = if old_mid.is_empty() {
        Some(
            (0..new_mid.len())
                .map(|j| DiffOp::Insert(prefix + j))
                .collect(),
        )
    } else if new_mid.is_empty() {
        Some(
            (0..old_mid.len())
                .map(|i| DiffOp::Delete(prefix + i))
                .collect(),
        )
    } else {
        myers_diff(old_mid, new_mid, prefix)
    };

    let Some(mid_ops) = mid_ops else {
        // Massive whole-file rewrite (>256 edit distance): emit bounded summary hunk.
        let changed = old_mid.len() + new_mid.len();
        let mut out = vec![format!(
            "@@ -{},{} +{},{} @@",
            prefix + 1,
            old_mid.len(),
            prefix + 1,
            new_mid.len()
        )];
        for line in old_mid.iter().take(12) {
            out.push(format!("-{}", line.trim_end()));
        }
        if old_mid.len() > 12 {
            out.push(format!("... ({} more deleted line(s))", old_mid.len() - 12));
        }
        for line in new_mid.iter().take(12) {
            out.push(format!("+{}", line.trim_end()));
        }
        if new_mid.len() > 12 {
            out.push(format!("... ({} more added line(s))", new_mid.len() - 12));
        }
        return (changed, out);
    };

    // Reconstruct full op list only around prefix/suffix edges needed for context.
    let mut ops = Vec::with_capacity(mid_ops.len() + 2 * CONTEXT_LINES);
    let pre_ctx_start = prefix.saturating_sub(CONTEXT_LINES);
    for idx in pre_ctx_start..prefix {
        ops.push(DiffOp::Equal(idx, idx));
    }
    ops.extend(mid_ops);
    let suf_ctx_end = suffix.min(CONTEXT_LINES);
    for k in 0..suf_ctx_end {
        ops.push(DiffOp::Equal(
            old_lines.len() - suffix + k,
            new_lines.len() - suffix + k,
        ));
    }

    let changed_count = ops
        .iter()
        .filter(|op| !matches!(op, DiffOp::Equal(_, _)))
        .count();

    let hunk_lines = render_unified_hunks(&old_lines, &new_lines, &ops);
    (changed_count, hunk_lines)
}

fn myers_diff(a: &[&str], b: &[&str], base_offset: usize) -> Option<Vec<DiffOp>> {
    let n = a.len();
    let m = b.len();
    let max_d = MAX_MYERS_D.min(n + m);
    let offset = max_d as isize;
    let mut v = vec![0isize; 2 * max_d + 1];
    let mut trace: Vec<Vec<isize>> = Vec::with_capacity(max_d + 1);

    let mut found_d: Option<usize> = None;
    'outer: for d in 0..=max_d {
        trace.push(v.clone());
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let k_idx = (k + offset) as usize;
            let mut x = if k == -d_i
                || (k != d_i && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
            {
                v[(k + 1 + offset) as usize]
            } else {
                v[(k - 1 + offset) as usize] + 1
            };
            let mut y = x - k;
            while (x as usize) < n
                && (y as usize) < m
                && a[x as usize] == b[y as usize]
            {
                x += 1;
                y += 1;
            }
            v[k_idx] = x;
            if (x as usize) >= n && (y as usize) >= m {
                found_d = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }

    let final_d = found_d?;
    let mut x = n as isize;
    let mut y = m as isize;
    let mut rev_ops = Vec::with_capacity(n + m);

    for d in (1..=final_d).rev() {
        let prev_v = &trace[d];
        let d_i = d as isize;
        let k = x - y;
        let prev_k = if k == -d_i
            || (k != d_i && prev_v[(k - 1 + offset) as usize] < prev_v[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };
        let prev_x = prev_v[(prev_k + offset) as usize];
        let prev_y = prev_x - prev_k;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(DiffOp::Equal(
                base_offset + x as usize,
                base_offset + y as usize,
            ));
        }
        if x == prev_x {
            y -= 1;
            rev_ops.push(DiffOp::Insert(base_offset + y as usize));
        } else {
            x -= 1;
            rev_ops.push(DiffOp::Delete(base_offset + x as usize));
        }
    }

    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        rev_ops.push(DiffOp::Equal(
            base_offset + x as usize,
            base_offset + y as usize,
        ));
    }

    rev_ops.reverse();
    Some(rev_ops)
}

fn render_unified_hunks(old_lines: &[&str], new_lines: &[&str], ops: &[DiffOp]) -> Vec<String> {
    // Identify contiguous ranges of ops belonging to each hunk (merging hunks whose context overlaps).
    let mut change_indices: Vec<usize> = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if !matches!(op, DiffOp::Equal(_, _)) {
            change_indices.push(idx);
        }
    }
    if change_indices.is_empty() {
        return Vec::new();
    }

    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(CONTEXT_LINES);
        let end = (idx + CONTEXT_LINES + 1).min(ops.len());
        if let Some(last) = ranges.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        ranges.push((start, end));
    }

    let mut out = Vec::new();
    let mut truncated = false;

    for (start, end) in ranges {
        if out.len() >= MAX_EMITTED_LINES {
            truncated = true;
            break;
        }
        let slice = &ops[start..end];
        let mut old_start: Option<usize> = None;
        let mut new_start: Option<usize> = None;
        let mut old_count = 0usize;
        let mut new_count = 0usize;

        for &op in slice {
            match op {
                DiffOp::Equal(oi, ni) => {
                    old_start.get_or_insert(oi + 1);
                    new_start.get_or_insert(ni + 1);
                    old_count += 1;
                    new_count += 1;
                }
                DiffOp::Delete(oi) => {
                    old_start.get_or_insert(oi + 1);
                    old_count += 1;
                }
                DiffOp::Insert(ni) => {
                    new_start.get_or_insert(ni + 1);
                    new_count += 1;
                }
            }
        }

        let os = old_start.unwrap_or(1);
        let ns = new_start.unwrap_or(1);
        out.push(format!("@@ -{os},{old_count} +{ns},{new_count} @@"));

        for &op in slice {
            if out.len() >= MAX_EMITTED_LINES {
                truncated = true;
                break;
            }
            match op {
                DiffOp::Equal(oi, _) => out.push(format!(" {}", old_lines[oi].trim_end())),
                DiffOp::Delete(oi) => out.push(format!("-{}", old_lines[oi].trim_end())),
                DiffOp::Insert(ni) => out.push(format!("+{}", new_lines[ni].trim_end())),
            }
        }
    }

    if truncated {
        out.push("... [diff truncated]".to_string());
    }
    out
}

/// Returns 1-based line numbers of inserted or modified lines in `after` relative to `before`.
pub(crate) fn collect_inserted_line_numbers(before: &str, after: &str) -> Vec<usize> {
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    if old_lines == new_lines {
        return Vec::new();
    }
    if old_lines.is_empty() {
        return (1..=new_lines.len()).collect();
    }

    let mut prefix = 0usize;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];
    if new_mid.is_empty() {
        return Vec::new();
    }
    if old_mid.is_empty() {
        return (prefix + 1..=new_lines.len() - suffix).collect();
    }
    if let Some(ops) = myers_diff(old_mid, new_mid, prefix) {
        return ops
            .into_iter()
            .filter_map(|op| match op {
                DiffOp::Insert(ni) => Some(ni + 1),
                _ => None,
            })
            .collect();
    }
    (prefix + 1..=new_lines.len() - suffix).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserting_lines_near_top_does_not_mark_shifted_tail_as_changed() {
        let mut old = String::new();
        for i in 1..=200 {
            old.push_str(&format!("fn line_{i}() {{}}\n"));
        }
        let mut new = String::new();
        for i in 1..=200 {
            if i == 5 {
                new.push_str("use std::collections::HashMap;\n");
                new.push_str("use std::path::PathBuf;\n");
            }
            new.push_str(&format!("fn line_{i}() {{}}\n"));
        }

        let (changed, hunks) = compute_compact_line_diff(&old, &new);
        assert_eq!(changed, 2, "Only 2 inserted lines should be counted as changed");
        assert!(hunks.len() <= 6, "Expected 1 tiny hunk, got: {hunks:?}");
        assert!(hunks.iter().any(|l| l.starts_with("@@ ")));
        assert!(hunks.iter().any(|l| l == "+use std::collections::HashMap;"));
        assert!(
            !hunks.iter().any(|l| l.contains("line_100")),
            "Shifted tail lines must not appear in diff: {hunks:?}"
        );
    }

    #[test]
    fn two_distant_edits_produce_two_separate_compact_hunks() {
        let mut old_lines: Vec<String> = (1..=120).map(|i| format!("let v{i} = {i};")).collect();
        let mut new_lines = old_lines.clone();
        new_lines.insert(2, "use crate::foo;".to_string());
        new_lines[110] = "let v110 = 999;".to_string();

        let (changed, hunks) = compute_compact_line_diff(&old_lines.join("\n"), &new_lines.join("\n"));
        assert_eq!(changed, 3, "1 insert + 1 delete + 1 insert = 3 changed lines");
        let headers: Vec<&String> = hunks.iter().filter(|l| l.starts_with("@@ ")).collect();
        assert_eq!(headers.len(), 2, "Expected 2 separate hunks, got: {hunks:?}");
        assert!(!hunks.iter().any(|l| l.contains("v50")), "Middle untouched code must be omitted");
        old_lines.clear();
    }
}
