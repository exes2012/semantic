use tree_sitter::Node;

use super::normalize::compact_ws;
use super::resolve::{extract_cs_simple_ident, first_named_child, node_text};
use super::timeline::{format_call_text, shorten_receiver_text, EventCollector};

pub(super) fn visit_csharp(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    parent: Option<usize>,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "local_function_statement" => return,
        "if_statement" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let if_idx = collector.push_event(
                line,
                depth,
                "IF",
                format!("if ({cond_txt})"),
                false,
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_csharp(collector, cond, bytes, depth + 1, Some(if_idx));
            }
            if let Some(cons) = node.child_by_field_name("consequence") {
                visit_csharp(collector, cons, bytes, depth + 1, Some(if_idx));
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                visit_csharp_else(collector, alt, bytes, depth, parent);
            }
            return;
        }
        "switch_statement" => {
            let val_txt = node
                .child_by_field_name("value")
                .map(|v| compact_ws(node_text(v, bytes)))
                .unwrap_or_default();
            if let Some(val) = node.child_by_field_name("value") {
                visit_csharp(collector, val, bytes, depth, parent);
            }
            let sw_idx = collector.push_event(
                line,
                depth,
                "MATCH",
                format!("switch ({val_txt})"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let mut sc = body.walk();
                for sec in body.children(&mut sc) {
                    if sec.kind() != "switch_section" {
                        continue;
                    }
                    let arm_line = sec.start_position().row + 1;
                    let pat = summarize_cs_switch_section(sec, bytes);
                    let arm_idx =
                        collector.push_event(arm_line, depth + 1, "ARM", pat, false, Some(sw_idx));
                    let mut sec_c = sec.walk();
                    for ch in sec.children(&mut sec_c) {
                        if ch.kind() == "break_statement"
                            || (!matches!(
                                ch.kind(),
                                "case"
                                    | "default"
                                    | ":"
                                    | "when_clause"
                                    | "case_switch_label"
                                    | "case_pattern_switch_label"
                                    | "default_switch_label"
                            ) && ch.is_named())
                        {
                            visit_csharp(collector, ch, bytes, depth + 2, Some(arm_idx));
                        }
                    }
                }
            }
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
                visit_csharp(collector, val, bytes, depth, parent);
                named.remove(0);
            }
            let sw_idx = collector.push_event(
                line,
                depth,
                "MATCH",
                format!("{val_txt} switch"),
                false,
                parent,
            );
            for arm in named {
                if arm.kind() != "switch_expression_arm" {
                    continue;
                }
                let arm_line = arm.start_position().row + 1;
                let mut ac = arm.walk();
                let parts: Vec<Node<'_>> = arm.named_children(&mut ac).collect();
                let pat = parts
                    .first()
                    .map(|p| format!("{} =>", compact_ws(node_text(*p, bytes))))
                    .unwrap_or_else(|| "_ =>".to_string());
                let arm_idx =
                    collector.push_event(arm_line, depth + 1, "ARM", pat, false, Some(sw_idx));
                for part in parts.into_iter().skip(1) {
                    visit_csharp(collector, part, bytes, depth + 2, Some(arm_idx));
                }
            }
            return;
        }
        "for_statement" => {
            let cond = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let loop_idx = collector.push_event(
                line,
                depth,
                "LOOP",
                format!("for ({cond})"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                visit_csharp(collector, body, bytes, depth + 1, Some(loop_idx));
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
                visit_csharp(collector, r, bytes, depth, parent);
            }
            let loop_idx = collector.push_event(
                line,
                depth,
                "LOOP",
                format!("foreach ({left} in {right_txt})"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                visit_csharp(collector, body, bytes, depth + 1, Some(loop_idx));
            }
            return;
        }
        "while_statement" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let loop_idx = collector.push_event(
                line,
                depth,
                "LOOP",
                format!("while ({cond_txt})"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                visit_csharp(collector, body, bytes, depth + 1, Some(loop_idx));
            }
            return;
        }
        "do_statement" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let loop_idx = collector.push_event(
                line,
                depth,
                "LOOP",
                format!("do while ({cond_txt})"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                visit_csharp(collector, body, bytes, depth + 1, Some(loop_idx));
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
            let cl_idx = collector.push_event(line, depth, "CLOSURE", label, true, parent);
            if let Some(body) = node.child_by_field_name("body") {
                visit_csharp(collector, body, bytes, depth + 1, Some(cl_idx));
            }
            return;
        }
        "anonymous_method_expression" => {
            let is_async = has_cs_modifier(node, bytes, "async");
            let label = if is_async { "async delegate" } else { "delegate" }.to_string();
            let cl_idx = collector.push_event(line, depth, "CLOSURE", label, true, parent);
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.kind() == "block" {
                    visit_csharp(collector, ch, bytes, depth + 1, Some(cl_idx));
                }
            }
            return;
        }
        "invocation_expression" => {
            visit_csharp_invocation(collector, node, bytes, depth, parent);
            return;
        }
        "await_expression" => {
            let inner = first_named_child(node);
            let raw = compact_ws(node_text(node, bytes));
            if let Some(inner_node) = inner {
                let multiline = inner_node.end_position().row > inner_node.start_position().row;
                if multiline {
                    collector.push_event(line, depth, "AWAIT", raw, false, parent);
                    visit_csharp(collector, inner_node, bytes, depth, parent);
                } else {
                    visit_csharp(collector, inner_node, bytes, depth, parent);
                    collector.push_event(line, depth, "AWAIT", raw, false, parent);
                }
            } else {
                collector.push_event(line, depth, "AWAIT", raw, false, parent);
            }
            return;
        }
        "assignment_expression" => {
            if let Some(right) = node.child_by_field_name("right") {
                visit_csharp(collector, right, bytes, depth, parent);
            }
            if let Some(left) = node.child_by_field_name("left") {
                if left.kind() == "member_access_expression" {
                    let raw = compact_ws(node_text(node, bytes));
                    collector.push_event(line, depth, "WRITE", raw, false, parent);
                }
                if let Some(expr) = left.child_by_field_name("expression") {
                    visit_csharp(collector, expr, bytes, depth, parent);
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
                        let raw = compact_ws(node_text(node, bytes));
                        collector.push_event(line, depth, "WRITE", raw, false, parent);
                        return;
                    }
                }
            }
        }
        "return_statement" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_csharp(collector, ch, bytes, depth, parent);
            }
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(line, depth, "RETURN", raw, false, parent);
            return;
        }
        "throw_statement" | "throw_expression" => {
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(line, depth, "THROW", raw, false, parent);
            return;
        }
        "break_statement" => {
            collector.push_event(line, depth, "BREAK", "break".to_string(), false, parent);
            return;
        }
        "continue_statement" => {
            collector.push_event(line, depth, "CONTINUE", "continue".to_string(), false, parent);
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        visit_csharp(collector, ch, bytes, depth, parent);
    }
}

fn visit_csharp_else(
    collector: &mut EventCollector,
    alt: Node<'_>,
    bytes: &[u8],
    depth: usize,
    parent: Option<usize>,
) {
    let alt_line = alt.start_position().row + 1;
    if alt.kind() == "if_statement" {
        let ac = alt
            .child_by_field_name("condition")
            .map(|c| compact_ws(node_text(c, bytes)))
            .unwrap_or_default();
        let elif_idx = collector.push_event(
            alt_line,
            depth,
            "ELSE",
            format!("else if ({ac})"),
            false,
            parent,
        );
        if let Some(c) = alt.child_by_field_name("condition") {
            visit_csharp(collector, c, bytes, depth + 1, Some(elif_idx));
        }
        if let Some(cons) = alt.child_by_field_name("consequence") {
            visit_csharp(collector, cons, bytes, depth + 1, Some(elif_idx));
        }
        if let Some(next_alt) = alt.child_by_field_name("alternative") {
            visit_csharp_else(collector, next_alt, bytes, depth, parent);
        }
    } else {
        let else_idx =
            collector.push_event(alt_line, depth, "ELSE", "else".to_string(), false, parent);
        visit_csharp(collector, alt, bytes, depth + 1, Some(else_idx));
    }
}

fn visit_csharp_invocation(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    parent: Option<usize>,
) {
    let line = node.start_position().row + 1;
    let func = node.child_by_field_name("function");
    let mut is_spawn = false;
    let mut callee_display = String::new();

    if let Some(fnode) = func {
        if fnode.kind() == "member_access_expression" {
            if let Some(expr) = fnode.child_by_field_name("expression") {
                if matches!(expr.kind(), "invocation_expression" | "await_expression") {
                    visit_csharp(collector, expr, bytes, depth, parent);
                }
            }
            let method = fnode
                .child_by_field_name("name")
                .map(|n| extract_cs_simple_ident(n, bytes))
                .unwrap_or_default();
            let recv = fnode
                .child_by_field_name("expression")
                .map(|e| shorten_receiver_text(&compact_ws(node_text(e, bytes))))
                .unwrap_or_default();
            callee_display = if recv.is_empty() {
                method.clone()
            } else {
                format!("{recv}.{method}")
            };
            is_spawn = is_cs_spawn_call(&recv, &method);
        } else {
            callee_display = compact_ws(node_text(fnode, bytes));
        }
    }

    let args_txt = node
        .child_by_field_name("arguments")
        .map(|a| compact_ws(node_text(a, bytes)))
        .unwrap_or_else(|| "()".to_string());
    let text = format_call_text(&callee_display, &args_txt);

    if is_spawn {
        let spawn_idx = collector.push_event(line, depth, "SPAWN", text, true, parent);
        if let Some(args) = node.child_by_field_name("arguments") {
            visit_csharp(collector, args, bytes, depth + 1, Some(spawn_idx));
        }
    } else {
        collector.push_event(line, depth, "CALL", text, false, parent);
        if let Some(args) = node.child_by_field_name("arguments") {
            visit_csharp(collector, args, bytes, depth, parent);
        }
    }
}

fn has_cs_modifier(node: Node<'_>, bytes: &[u8], kw: &str) -> bool {
    let mut c = node.walk();
    let found = node
        .children(&mut c)
        .any(|ch| ch.kind() == "modifier" && compact_ws(node_text(ch, bytes)) == kw);
    found
}

fn is_cs_spawn_call(recv: &str, method: &str) -> bool {
    let m_base = method.split('<').next().unwrap_or(method);
    (recv == "Task" && m_base == "Run")
        || (recv.ends_with(".Factory") && m_base == "StartNew")
        || (recv == "Task.Factory" && m_base == "StartNew")
}

fn summarize_cs_switch_section(sec: Node<'_>, bytes: &[u8]) -> String {
    let mut labels = Vec::new();
    let mut c = sec.walk();
    for ch in sec.children(&mut c) {
        match ch.kind() {
            "case_switch_label" | "case_pattern_switch_label" | "default_switch_label" => {
                labels.push(compact_ws(node_text(ch, bytes)));
            }
            _ => {}
        }
    }
    if labels.is_empty() {
        let first_line = node_text(sec, bytes).lines().next().unwrap_or("case");
        compact_ws(first_line)
    } else {
        labels.join(" ")
    }
}
