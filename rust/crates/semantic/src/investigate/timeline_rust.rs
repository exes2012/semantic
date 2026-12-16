use tree_sitter::Node;

use super::body_summary::{clean_cond_text, format_arm_guard_when};
use super::normalize::compact_ws;
use super::resolve::{first_named_child, node_text};
use super::timeline::{is_trivial_timeline_call, EventCollector, MAX_TIMELINE_TEXT_CHARS};
use super::timeline_rust_calls::visit_rust_call_chain;

pub(super) fn visit_rust(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "function_item" => return,
        "block" => {
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.is_named() {
                    let sub_stmt = collector.alloc_stmt();
                    visit_rust(collector, ch, bytes, depth, sub_stmt, parent);
                }
            }
            return;
        }
        "if_expression" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let (cond_id, clean_c) = collector
                .summary
                .push_branch_cond(line, "if ", &cond_txt, false);
            let if_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "IF",
                format!("if {cond_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_rust(collector, cond, bytes, depth + 1, stmt_id, Some(if_idx));
            }
            if let Some(cons) = node.child_by_field_name("consequence") {
                let pushed = collector.summary.enter_body(cond_id, Some(&clean_c));
                let cons_stmt = collector.alloc_stmt();
                visit_rust(collector, cons, bytes, depth + 1, cons_stmt, Some(if_idx));
                collector.summary.leave_body(pushed);
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                let alt_stmt = collector.alloc_stmt();
                visit_rust_else(collector, alt, bytes, depth, alt_stmt, parent);
            }
            return;
        }
        "match_expression" => {
            let val_txt = node
                .child_by_field_name("value")
                .map(|v| compact_ws(node_text(v, bytes)))
                .unwrap_or_default();
            if let Some(val) = node.child_by_field_name("value") {
                visit_rust(collector, val, bytes, depth, stmt_id, parent);
            }
            let match_cond_id = collector
                .summary
                .push_switch_cond(line, "match ", &val_txt, false);
            let match_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "MATCH",
                format!("match {val_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            let pushed_m = collector.summary.enter_body(match_cond_id, None);
            if let Some(body) = node.child_by_field_name("body") {
                let mut mc = body.walk();
                for arm in body.children(&mut mc) {
                    if arm.kind() != "match_arm" {
                        continue;
                    }
                    let arm_stmt = collector.alloc_stmt();
                    let pat_txt = arm
                        .child_by_field_name("pattern")
                        .map(|p| compact_ws(node_text(p, bytes)))
                        .unwrap_or_else(|| "_".to_string());
                    let arm_line = arm.start_position().row + 1;
                    let arm_idx = collector.push_event(
                        arm_line,
                        arm_stmt,
                        depth + 1,
                        "ARM",
                        format!("{pat_txt} =>"),
                        false,
                        false,
                        Vec::new(),
                        Some(match_idx),
                    );
                    let mut guard_clean: Option<String> = None;
                    let mut guard_cond_id: Option<usize> = None;
                    if let Some(pat) = arm.child_by_field_name("pattern") {
                        if let Some(guard) = pat.child_by_field_name("condition") {
                            let gc = clean_cond_text(node_text(guard, bytes), false);
                            let pat_only = pat_txt.split(" if ").next().unwrap_or(&pat_txt);
                            let when_txt = format_arm_guard_when(pat_only, &gc, "if");
                            guard_cond_id =
                                Some(collector.summary.push_cond(arm_line, when_txt, false));
                            guard_clean = Some(gc);
                            visit_rust(collector, guard, bytes, depth + 2, arm_stmt, Some(arm_idx));
                        }
                    }
                    if let Some(val) = arm.child_by_field_name("value") {
                        let pushed_g = guard_cond_id.map(|gid| {
                            collector.summary.enter_body(gid, guard_clean.as_deref())
                        });
                        let body_stmt = collector.alloc_stmt();
                        visit_rust(collector, val, bytes, depth + 2, body_stmt, Some(arm_idx));
                        if let Some(pg) = pushed_g {
                            collector.summary.leave_body(pg);
                        }
                    }
                }
            }
            collector.summary.leave_body(pushed_m);
            return;
        }
        "loop_expression" => {
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                "loop".to_string(),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_rust(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
            }
            return;
        }
        "for_expression" => {
            let pat = node
                .child_by_field_name("pattern")
                .map(|p| compact_ws(node_text(p, bytes)))
                .unwrap_or_default();
            let val_txt = node
                .child_by_field_name("value")
                .map(|v| compact_ws(node_text(v, bytes)))
                .unwrap_or_default();
            if let Some(val) = node.child_by_field_name("value") {
                visit_rust(collector, val, bytes, depth, stmt_id, parent);
            }
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("for {pat} in {val_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_rust(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
            }
            return;
        }
        "while_expression" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let (cond_id, _) = collector
                .summary
                .push_branch_cond(line, "while ", &cond_txt, false);
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("while {cond_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_rust(collector, cond, bytes, depth + 1, stmt_id, Some(loop_idx));
            }
            if let Some(body) = node.child_by_field_name("body") {
                let pushed = collector.summary.enter_body(cond_id, None);
                let body_stmt = collector.alloc_stmt();
                visit_rust(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
                collector.summary.leave_body(pushed);
            }
            return;
        }
        "closure_expression" => {
            let params_txt = node
                .child_by_field_name("parameters")
                .map(|p| compact_ws(node_text(p, bytes)))
                .unwrap_or_else(|| "||".to_string());
            let has_move = has_child_token(node, "move");
            let label = if has_move {
                format!("move {params_txt}")
            } else {
                params_txt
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
                visit_rust(collector, body, bytes, depth + 1, body_stmt, Some(cl_idx));
            }
            return;
        }
        "async_block" => {
            let has_move = has_child_token(node, "move");
            let label = if has_move { "async move" } else { "async" }.to_string();
            let async_stmt = collector.alloc_stmt();
            let async_idx = collector.push_event(
                line,
                async_stmt,
                depth,
                "ASYNC",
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
                    visit_rust(collector, ch, bytes, depth + 1, body_stmt, Some(async_idx));
                }
            }
            return;
        }
        "let_declaration" => {
            collector.summary.record_rust_set(node, bytes);
            if let Some(val) = node.child_by_field_name("value") {
                visit_rust(collector, val, bytes, depth, stmt_id, parent);
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                let alt_line = alt.start_position().row + 1;
                let alt_stmt = collector.alloc_stmt();
                let else_idx = collector.push_event(
                    alt_line,
                    alt_stmt,
                    depth,
                    "ELSE",
                    "let ... else".to_string(),
                    false,
                    false,
                    Vec::new(),
                    parent,
                );
                let body_stmt = collector.alloc_stmt();
                visit_rust(collector, alt, bytes, depth + 1, body_stmt, Some(else_idx));
            }
            return;
        }
        "call_expression" => {
            visit_rust_call_chain(collector, node, bytes, depth, stmt_id, parent);
            return;
        }
        "macro_invocation" => {
            let mac_name = node
                .child_by_field_name("macro")
                .map(|m| compact_ws(node_text(m, bytes)))
                .unwrap_or_default();
            let short_tail = mac_name.rsplit("::").next().unwrap_or(&mac_name);
            let is_panic = matches!(
                short_tail,
                "panic" | "unreachable" | "todo" | "unimplemented"
            );
            let kind = if is_panic { "PANIC" } else { "CALL" };
            let tail_bang = format!("{short_tail}!");
            let is_trivial = !is_panic && is_trivial_timeline_call(&mac_name, &tail_bang);
            collector.summary.record_call_guard(line, tail_bang.clone());
            if !is_trivial {
                collector.summary.mark_action();
            }
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(
                line,
                stmt_id,
                depth,
                kind,
                raw.clone(),
                false,
                is_trivial,
                vec![tail_bang, mac_name, raw],
                parent,
            );
            return;
        }
        "await_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, stmt_id, parent);
            }
            let await_line = node.end_position().row + 1;
            let text = format_rust_await_text(node, bytes);
            collector.push_event(
                await_line,
                stmt_id,
                depth,
                "AWAIT",
                text,
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        "try_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, stmt_id, parent);
            }
            collector.summary.mark_action();
            let q_line = node.end_position().row + 1;
            let text = compact_ws(node_text(node, bytes));
            collector.push_event(
                q_line,
                stmt_id,
                depth,
                "?",
                text,
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        "assignment_expression" | "compound_assignment_expr" => {
            collector.summary.record_rust_set(node, bytes);
            collector.summary.mark_action();
            if let Some(right) = node.child_by_field_name("right") {
                visit_rust(collector, right, bytes, depth, stmt_id, parent);
            }
            if let Some(left) = node.child_by_field_name("left") {
                let unwrapped = unwrap_rust_parens(left);
                if unwrapped.kind() == "field_expression" {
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
                if let Some(recv) = unwrapped.child_by_field_name("value") {
                    visit_rust(collector, recv, bytes, depth, stmt_id, parent);
                }
            }
            return;
        }
        "reference_expression" => {
            if has_child_token(node, "mut") {
                if let Some(val) = node.child_by_field_name("value") {
                    if unwrap_rust_parens(val).kind() == "field_expression" {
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
                    }
                }
            }
        }
        "return_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, stmt_id, parent);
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
        "struct_expression" => {
            collector.summary.record_rust_set(node, bytes);
        }
        "break_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, stmt_id, parent);
            }
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(
                line,
                stmt_id,
                depth,
                "BREAK",
                raw,
                false,
                false,
                Vec::new(),
                parent,
            );
            return;
        }
        "continue_expression" => {
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(
                line,
                stmt_id,
                depth,
                "CONTINUE",
                raw,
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
        visit_rust(collector, ch, bytes, depth, stmt_id, parent);
    }
}

fn visit_rust_else(
    collector: &mut EventCollector,
    else_node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let line = else_node.start_position().row + 1;
    let mut cursor = else_node.walk();
    for ch in else_node.named_children(&mut cursor) {
        if ch.kind() == "if_expression" {
            let cond_txt = ch
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let (cond_id, clean_c) = collector
                .summary
                .push_branch_cond(line, "else if ", &cond_txt, false);
            let elif_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "ELSE",
                format!("else if {cond_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = ch.child_by_field_name("condition") {
                visit_rust(collector, cond, bytes, depth + 1, stmt_id, Some(elif_idx));
            }
            if let Some(cons) = ch.child_by_field_name("consequence") {
                let pushed = collector.summary.enter_body(cond_id, Some(&clean_c));
                let cons_stmt = collector.alloc_stmt();
                visit_rust(collector, cons, bytes, depth + 1, cons_stmt, Some(elif_idx));
                collector.summary.leave_body(pushed);
            }
            if let Some(alt) = ch.child_by_field_name("alternative") {
                let alt_stmt = collector.alloc_stmt();
                visit_rust_else(collector, alt, bytes, depth, alt_stmt, parent);
            }
        } else {
            let else_idx = collector.push_event(
                line,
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
            visit_rust(collector, ch, bytes, depth + 1, body_stmt, Some(else_idx));
        }
    }
}

fn has_child_token(node: Node<'_>, kind: &str) -> bool {
    let mut c = node.walk();
    let found = node.children(&mut c).any(|ch| ch.kind() == kind);
    found
}

pub(super) fn unwrap_rust_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = first_named_child(node) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn format_rust_await_text(node: Node<'_>, bytes: &[u8]) -> String {
    let raw = compact_ws(node_text(node, bytes));
    if raw.chars().count() <= MAX_TIMELINE_TEXT_CHARS {
        return raw;
    }
    let prefix_max = MAX_TIMELINE_TEXT_CHARS.saturating_sub(7);
    let head: String = raw.chars().take(prefix_max).collect();
    format!("{head}….await")
}
