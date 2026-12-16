use tree_sitter::Node;

use super::body_summary::{clean_cond_text, format_arm_guard_when};
use super::normalize::compact_ws;
use super::resolve::{first_named_child, node_text};
use super::timeline::EventCollector;
use super::timeline_csharp_calls::{
    find_cs_when_clause, summarize_cs_switch_section, visit_csharp_invocation_chain,
};

pub(super) fn visit_csharp(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "local_function_statement" => return,
        "block" => {
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.is_named() {
                    let sub_stmt = collector.alloc_stmt();
                    visit_csharp(collector, ch, bytes, depth, sub_stmt, parent);
                }
            }
            return;
        }
        "if_statement" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let (cond_id, clean_c) = collector
                .summary
                .push_branch_cond(line, "if ", &cond_txt, true);
            let if_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "IF",
                format!("if ({cond_txt})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_csharp(collector, cond, bytes, depth + 1, stmt_id, Some(if_idx));
            }
            if let Some(cons) = node.child_by_field_name("consequence") {
                let pushed = collector.summary.enter_body(cond_id, Some(&clean_c));
                let cons_stmt = collector.alloc_stmt();
                visit_csharp(collector, cons, bytes, depth + 1, cons_stmt, Some(if_idx));
                collector.summary.leave_body(pushed);
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                let alt_stmt = collector.alloc_stmt();
                visit_csharp_else(collector, alt, bytes, depth, alt_stmt, parent);
            }
            return;
        }
        "switch_statement" => {
            let val_txt = node
                .child_by_field_name("value")
                .map(|v| compact_ws(node_text(v, bytes)))
                .unwrap_or_default();
            if let Some(val) = node.child_by_field_name("value") {
                visit_csharp(collector, val, bytes, depth, stmt_id, parent);
            }
            let sw_cond = collector
                .summary
                .push_switch_cond(line, "switch ", &val_txt, true);
            let sw_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "MATCH",
                format!("switch ({val_txt})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            let pushed_sw = collector.summary.enter_body(sw_cond, None);
            if let Some(body) = node.child_by_field_name("body") {
                let mut sc = body.walk();
                for sec in body.children(&mut sc) {
                    if sec.kind() != "switch_section" {
                        continue;
                    }
                    let arm_line = sec.start_position().row + 1;
                    let pat = summarize_cs_switch_section(sec, bytes);
                    let arm_stmt = collector.alloc_stmt();
                    let arm_idx = collector.push_event(
                        arm_line, arm_stmt, depth + 1, "ARM", pat.clone(), false, false, Vec::new(),
                        Some(sw_idx),
                    );
                    let mut guard_info: Option<(usize, String)> = None;
                    if let Some((wc, g_clean)) = find_cs_when_clause(sec, bytes) {
                        let pat_only = pat.split(" when ").next().unwrap_or(&pat);
                        let g_id = collector.summary.push_cond(
                            arm_line,
                            format_arm_guard_when(pat_only, &g_clean, "when"),
                            false,
                        );
                        visit_csharp(collector, wc, bytes, depth + 2, arm_stmt, Some(arm_idx));
                        guard_info = Some((g_id, g_clean));
                    }
                    let pushed_g = guard_info
                        .as_ref()
                        .map(|(gid, gc)| collector.summary.enter_body(*gid, Some(gc)));
                    let mut sec_c = sec.walk();
                    for ch in sec.children(&mut sec_c) {
                        if ch.kind() == "break_statement"
                            || (!matches!(
                                ch.kind(),
                                "case" | "default" | ":" | "when_clause"
                                    | "case_switch_label" | "case_pattern_switch_label"
                                    | "default_switch_label"
                            ) && ch.is_named())
                        {
                            let body_stmt = collector.alloc_stmt();
                            visit_csharp(collector, ch, bytes, depth + 2, body_stmt, Some(arm_idx));
                        }
                    }
                    if let Some(pg) = pushed_g {
                        collector.summary.leave_body(pg);
                    }
                }
            }
            collector.summary.leave_body(pushed_sw);
            return;
        }
        "switch_expression" => {
            let mut cursor = node.walk();
            let mut named: Vec<Node<'_>> = node.named_children(&mut cursor).collect();
            let val_txt = named
                .first()
                .map(|v| compact_ws(node_text(*v, bytes)))
                .unwrap_or_default();
            if let Some(&val) = named.first() {
                visit_csharp(collector, val, bytes, depth, stmt_id, parent);
                named.remove(0);
            }
            let sw_cond = collector
                .summary
                .push_switch_cond(line, "switch ", &val_txt, true);
            let sw_idx = collector.push_event(
                line, stmt_id, depth, "MATCH", format!("{val_txt} switch"), false, false,
                Vec::new(), parent,
            );
            let pushed_sw = collector.summary.enter_body(sw_cond, None);
            for arm in named {
                if arm.kind() != "switch_expression_arm" {
                    continue;
                }
                let arm_line = arm.start_position().row + 1;
                let arm_stmt = collector.alloc_stmt();
                let mut ac = arm.walk();
                let parts: Vec<Node<'_>> = arm.named_children(&mut ac).collect();
                let pat = parts
                    .first()
                    .map(|p| format!("{} =>", compact_ws(node_text(*p, bytes))))
                    .unwrap_or_else(|| "_ =>".to_string());
                let arm_idx = collector.push_event(
                    arm_line, arm_stmt, depth + 1, "ARM", pat.clone(), false, false, Vec::new(),
                    Some(sw_idx),
                );
                let mut pushed_g = None;
                for part in parts.into_iter().skip(1) {
                    if part.kind() == "when_clause" {
                        if let Some(expr) = first_named_child(part) {
                            let gc = clean_cond_text(node_text(expr, bytes), true);
                            let g_id = collector.summary.push_cond(
                                arm_line,
                                format_arm_guard_when(&pat, &gc, "when"),
                                false,
                            );
                            visit_csharp(collector, part, bytes, depth + 2, arm_stmt, Some(arm_idx));
                            pushed_g = Some(collector.summary.enter_body(g_id, Some(&gc)));
                        }
                        continue;
                    }
                    let p_stmt = collector.alloc_stmt();
                    visit_csharp(collector, part, bytes, depth + 2, p_stmt, Some(arm_idx));
                }
                if let Some(pg) = pushed_g {
                    collector.summary.leave_body(pg);
                }
            }
            collector.summary.leave_body(pushed_sw);
            return;
        }
        "for_statement" => {
            let cond = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("for ({cond})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
            }
            return;
        }
        "foreach_statement" => {
            let left = node
                .child_by_field_name("left")
                .map(|l| compact_ws(node_text(l, bytes)))
                .unwrap_or_default();
            let right_txt = node
                .child_by_field_name("right")
                .map(|r| compact_ws(node_text(r, bytes)))
                .unwrap_or_default();
            if let Some(r) = node.child_by_field_name("right") {
                visit_csharp(collector, r, bytes, depth, stmt_id, parent);
            }
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("foreach ({left} in {right_txt})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
            }
            return;
        }
        "while_statement" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let (cond_id, _) = collector
                .summary
                .push_branch_cond(line, "while ", &cond_txt, true);
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("while ({cond_txt})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_csharp(collector, cond, bytes, depth + 1, stmt_id, Some(loop_idx));
            }
            if let Some(body) = node.child_by_field_name("body") {
                let pushed = collector.summary.enter_body(cond_id, None);
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
                collector.summary.leave_body(pushed);
            }
            return;
        }
        "do_statement" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let (cond_id, _) = collector
                .summary
                .push_branch_cond(line, "while ", &cond_txt, true);
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("do while ({cond_txt})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let pushed = collector.summary.enter_body(cond_id, None);
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
                collector.summary.leave_body(pushed);
            }
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_csharp(collector, cond, bytes, depth + 1, stmt_id, Some(loop_idx));
            }
            return;
        }
        "lambda_expression" => {
            let params_txt = node
                .child_by_field_name("parameters")
                .map(|p| compact_ws(node_text(p, bytes)))
                .unwrap_or_else(|| "()".to_string());
            let is_async = has_cs_modifier(node, bytes, "async");
            let label = if is_async {
                format!("async {params_txt} =>")
            } else {
                format!("{params_txt} =>")
            };
            let cl_stmt = collector.alloc_stmt();
            let cl_idx = collector.push_event(
                line,
                cl_stmt,
                depth,
                "CLOSURE",
                label,
                true,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(cl_idx));
            }
            return;
        }
        "anonymous_method_expression" => {
            let is_async = has_cs_modifier(node, bytes, "async");
            let label = if is_async { "async delegate" } else { "delegate" }.to_string();
            let cl_stmt = collector.alloc_stmt();
            let cl_idx = collector.push_event(
                line,
                cl_stmt,
                depth,
                "CLOSURE",
                label,
                true,
                false,
                Vec::new(),
                parent,
            );
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.kind() == "block" {
                    let body_stmt = collector.alloc_stmt();
                    visit_csharp(collector, ch, bytes, depth + 1, body_stmt, Some(cl_idx));
                }
            }
            return;
        }
        "invocation_expression" => {
            visit_csharp_invocation_chain(collector, node, bytes, depth, stmt_id, parent);
            return;
        }
        "await_expression" => {
            let inner = first_named_child(node);
            let raw = compact_ws(node_text(node, bytes));
            if let Some(inner_node) = inner {
                let multiline = inner_node.end_position().row > inner_node.start_position().row;
                if multiline {
                    collector.push_event(
                        line,
                        stmt_id,
                        depth,
                        "AWAIT",
                        raw,
                        false,
                        false,
                        Vec::new(),
                        parent,
                    );
                    visit_csharp(collector, inner_node, bytes, depth, stmt_id, parent);
                } else {
                    visit_csharp(collector, inner_node, bytes, depth, stmt_id, parent);
                    collector.push_event(
                        line,
                        stmt_id,
                        depth,
                        "AWAIT",
                        raw,
                        false,
                        false,
                        Vec::new(),
                        parent,
                    );
                }
            } else {
                collector.push_event(
                    line,
                    stmt_id,
                    depth,
                    "AWAIT",
                    raw,
                    false,
                    false,
                    Vec::new(),
                    parent,
                );
            }
            return;
        }
        "assignment_expression" => {
            collector.summary.record_cs_set(node, bytes);
            if node
                .parent()
                .is_none_or(|p| p.kind() != "initializer_expression")
            {
                collector.summary.mark_action();
            }
            if let Some(right) = node.child_by_field_name("right") {
                visit_csharp(collector, right, bytes, depth, stmt_id, parent);
            }
            if let Some(left) = node.child_by_field_name("left") {
                if left.kind() == "member_access_expression" {
                    let raw = compact_ws(node_text(node, bytes));
                    collector.push_event(
                        line,
                        stmt_id,
                        depth,
                        "WRITE",
                        raw,
                        false,
                        false,
                        Vec::new(),
                        parent,
                    );
                }
                if let Some(expr) = left.child_by_field_name("expression") {
                    visit_csharp(collector, expr, bytes, depth, stmt_id, parent);
                }
            }
            return;
        }
        "postfix_unary_expression" | "prefix_unary_expression" => {
            let mut pc = node.walk();
            let is_inc_dec = node.children(&mut pc).any(|c| matches!(c.kind(), "++" | "--"));
            if is_inc_dec {
                if let Some(target) = first_named_child(node) {
                    if target.kind() == "member_access_expression" {
                        collector.summary.mark_action();
                        let raw = compact_ws(node_text(node, bytes));
                        collector.push_event(
                            line,
                            stmt_id,
                            depth,
                            "WRITE",
                            raw,
                            false,
                            false,
                            Vec::new(),
                            parent,
                        );
                        return;
                    }
                }
            }
        }
        "return_statement" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_csharp(collector, ch, bytes, depth, stmt_id, parent);
            }
            collector.summary.mark_action();
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(
                line,
                stmt_id,
                depth,
                "RETURN",
                raw,
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        "throw_statement" | "throw_expression" => {
            collector.summary.mark_action();
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(
                line,
                stmt_id,
                depth,
                "THROW",
                raw,
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        "variable_declarator" => {
            collector.summary.record_cs_set(node, bytes);
        }
        "break_statement" => {
            collector.push_event(
                line,
                stmt_id,
                depth,
                "BREAK",
                "break".to_string(),
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        "continue_statement" => {
            collector.push_event(
                line,
                stmt_id,
                depth,
                "CONTINUE",
                "continue".to_string(),
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        visit_csharp(collector, ch, bytes, depth, stmt_id, parent);
    }
}

fn visit_csharp_else(
    collector: &mut EventCollector,
    alt: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let alt_line = alt.start_position().row + 1;
    if alt.kind() == "if_statement" {
        let ac = alt
            .child_by_field_name("condition")
            .map(|c| compact_ws(node_text(c, bytes)))
            .unwrap_or_default();
        let (cond_id, clean_c) = collector
            .summary
            .push_branch_cond(alt_line, "else if ", &ac, true);
        let elif_idx = collector.push_event(
            alt_line,
            stmt_id,
            depth,
            "ELSE",
            format!("else if ({ac})"),
            false,
            false,
            Vec::new(),
            parent,
        );
        if let Some(c) = alt.child_by_field_name("condition") {
            visit_csharp(collector, c, bytes, depth + 1, stmt_id, Some(elif_idx));
        }
        if let Some(cons) = alt.child_by_field_name("consequence") {
            let pushed = collector.summary.enter_body(cond_id, Some(&clean_c));
            let cons_stmt = collector.alloc_stmt();
            visit_csharp(collector, cons, bytes, depth + 1, cons_stmt, Some(elif_idx));
            collector.summary.leave_body(pushed);
        }
        if let Some(next_alt) = alt.child_by_field_name("alternative") {
            let next_stmt = collector.alloc_stmt();
            visit_csharp_else(collector, next_alt, bytes, depth, next_stmt, parent);
        }
    } else {
        let else_idx = collector.push_event(
            alt_line,
            stmt_id,
            depth,
            "ELSE",
            "else".to_string(),
            false,
            false,
            Vec::new(),
            parent,
        );
        let body_stmt = collector.alloc_stmt();
        visit_csharp(collector, alt, bytes, depth + 1, body_stmt, Some(else_idx));
    }
}

fn has_cs_modifier(node: Node<'_>, bytes: &[u8], kw: &str) -> bool {
    let mut c = node.walk();
    let found = node
        .children(&mut c)
        .any(|ch| ch.kind() == "modifier" && compact_ws(node_text(ch, bytes)) == kw);
    found
}
