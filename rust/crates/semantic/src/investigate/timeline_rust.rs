use tree_sitter::Node;

use super::normalize::compact_ws;
use super::resolve::{first_named_child, node_text};
use super::timeline::{
    format_call_text, shorten_receiver_text, EventCollector, MAX_TIMELINE_TEXT_CHARS,
};

pub(super) fn visit_rust(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    parent: Option<usize>,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "function_item" => return,
        "if_expression" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let if_idx = collector.push_event(
                line,
                depth,
                "IF",
                format!("if {cond_txt}"),
                false,
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_rust(collector, cond, bytes, depth + 1, Some(if_idx));
            }
            if let Some(cons) = node.child_by_field_name("consequence") {
                visit_rust(collector, cons, bytes, depth + 1, Some(if_idx));
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                visit_rust_else(collector, alt, bytes, depth, parent);
            }
            return;
        }
        "match_expression" => {
            let val_txt = node
                .child_by_field_name("value")
                .map(|v| compact_ws(node_text(v, bytes)))
                .unwrap_or_default();
            if let Some(val) = node.child_by_field_name("value") {
                visit_rust(collector, val, bytes, depth, parent);
            }
            let match_idx = collector.push_event(
                line,
                depth,
                "MATCH",
                format!("match {val_txt}"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let mut mc = body.walk();
                for arm in body.children(&mut mc) {
                    if arm.kind() != "match_arm" {
                        continue;
                    }
                    let pat_txt = arm
                        .child_by_field_name("pattern")
                        .map(|p| compact_ws(node_text(p, bytes)))
                        .unwrap_or_else(|| "_".to_string());
                    let arm_line = arm.start_position().row + 1;
                    let arm_idx = collector.push_event(
                        arm_line,
                        depth + 1,
                        "ARM",
                        format!("{pat_txt} =>"),
                        false,
                        Some(match_idx),
                    );
                    if let Some(pat) = arm.child_by_field_name("pattern") {
                        if let Some(guard) = pat.child_by_field_name("condition") {
                            visit_rust(collector, guard, bytes, depth + 2, Some(arm_idx));
                        }
                    }
                    if let Some(val) = arm.child_by_field_name("value") {
                        visit_rust(collector, val, bytes, depth + 2, Some(arm_idx));
                    }
                }
            }
            return;
        }
        "loop_expression" => {
            let loop_idx =
                collector.push_event(line, depth, "LOOP", "loop".to_string(), false, parent);
            if let Some(body) = node.child_by_field_name("body") {
                visit_rust(collector, body, bytes, depth + 1, Some(loop_idx));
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
                visit_rust(collector, val, bytes, depth, parent);
            }
            let loop_idx = collector.push_event(
                line,
                depth,
                "LOOP",
                format!("for {pat} in {val_txt}"),
                false,
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                visit_rust(collector, body, bytes, depth + 1, Some(loop_idx));
            }
            return;
        }
        "while_expression" => {
            let cond_txt = node
                .child_by_field_name("condition")
                .map(|c| compact_ws(node_text(c, bytes)))
                .unwrap_or_default();
            let loop_idx = collector.push_event(
                line,
                depth,
                "LOOP",
                format!("while {cond_txt}"),
                false,
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_rust(collector, cond, bytes, depth + 1, Some(loop_idx));
            }
            if let Some(body) = node.child_by_field_name("body") {
                visit_rust(collector, body, bytes, depth + 1, Some(loop_idx));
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
            let cl_idx = collector.push_event(line, depth, "CLOSURE", label, true, parent);
            if let Some(body) = node.child_by_field_name("body") {
                visit_rust(collector, body, bytes, depth + 1, Some(cl_idx));
            }
            return;
        }
        "async_block" => {
            let has_move = has_child_token(node, "move");
            let label = if has_move { "async move" } else { "async" }.to_string();
            let async_idx = collector.push_event(line, depth, "ASYNC", label, true, parent);
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.kind() == "block" {
                    visit_rust(collector, ch, bytes, depth + 1, Some(async_idx));
                }
            }
            return;
        }
        "let_declaration" => {
            if let Some(val) = node.child_by_field_name("value") {
                visit_rust(collector, val, bytes, depth, parent);
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                let alt_line = alt.start_position().row + 1;
                let else_idx = collector.push_event(
                    alt_line,
                    depth,
                    "ELSE",
                    "let ... else".to_string(),
                    false,
                    parent,
                );
                visit_rust(collector, alt, bytes, depth + 1, Some(else_idx));
            }
            return;
        }
        "call_expression" => {
            visit_rust_call(collector, node, bytes, depth, parent);
            return;
        }
        "macro_invocation" => {
            let mac_name = node
                .child_by_field_name("macro")
                .map(|m| compact_ws(node_text(m, bytes)))
                .unwrap_or_default();
            let short_tail = mac_name.rsplit("::").next().unwrap_or(&mac_name);
            let kind = if matches!(
                short_tail,
                "panic" | "unreachable" | "todo" | "unimplemented"
            ) {
                "PANIC"
            } else {
                "CALL"
            };
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(line, depth, kind, raw, false, parent);
            return;
        }
        "await_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, parent);
            }
            let await_line = node.end_position().row + 1;
            let text = format_rust_await_text(node, bytes);
            collector.push_event(await_line, depth, "AWAIT", text, false, parent);
            return;
        }
        "try_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, parent);
            }
            let q_line = node.end_position().row + 1;
            let text = compact_ws(node_text(node, bytes));
            collector.push_event(q_line, depth, "?", text, false, parent);
            return;
        }
        "assignment_expression" | "compound_assignment_expr" => {
            if let Some(right) = node.child_by_field_name("right") {
                visit_rust(collector, right, bytes, depth, parent);
            }
            if let Some(left) = node.child_by_field_name("left") {
                let unwrapped = unwrap_rust_parens(left);
                if unwrapped.kind() == "field_expression" {
                    let raw = compact_ws(node_text(node, bytes));
                    collector.push_event(line, depth, "WRITE", raw, false, parent);
                }
                if let Some(recv) = unwrapped.child_by_field_name("value") {
                    visit_rust(collector, recv, bytes, depth, parent);
                }
            }
            return;
        }
        "reference_expression" => {
            if has_child_token(node, "mut") {
                if let Some(val) = node.child_by_field_name("value") {
                    if unwrap_rust_parens(val).kind() == "field_expression" {
                        let raw = compact_ws(node_text(node, bytes));
                        collector.push_event(line, depth, "WRITE", raw, false, parent);
                    }
                }
            }
        }
        "return_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, parent);
            }
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(line, depth, "RETURN", raw, false, parent);
            return;
        }
        "break_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_rust(collector, ch, bytes, depth, parent);
            }
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(line, depth, "BREAK", raw, false, parent);
            return;
        }
        "continue_expression" => {
            let raw = compact_ws(node_text(node, bytes));
            collector.push_event(line, depth, "CONTINUE", raw, false, parent);
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        visit_rust(collector, ch, bytes, depth, parent);
    }
}

fn visit_rust_else(
    collector: &mut EventCollector,
    else_node: Node<'_>,
    bytes: &[u8],
    depth: usize,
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
            let elif_idx = collector.push_event(
                line,
                depth,
                "ELSE",
                format!("else if {cond_txt}"),
                false,
                parent,
            );
            if let Some(cond) = ch.child_by_field_name("condition") {
                visit_rust(collector, cond, bytes, depth + 1, Some(elif_idx));
            }
            if let Some(cons) = ch.child_by_field_name("consequence") {
                visit_rust(collector, cons, bytes, depth + 1, Some(elif_idx));
            }
            if let Some(alt) = ch.child_by_field_name("alternative") {
                visit_rust_else(collector, alt, bytes, depth, parent);
            }
        } else {
            let else_idx =
                collector.push_event(line, depth, "ELSE", "else".to_string(), false, parent);
            visit_rust(collector, ch, bytes, depth + 1, Some(else_idx));
        }
    }
}

fn visit_rust_call(
    collector: &mut EventCollector,
    call_node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    parent: Option<usize>,
) {
    let line = call_node.start_position().row + 1;
    let func = call_node.child_by_field_name("function");
    let mut is_spawn = false;
    let mut callee_display = String::new();

    if let Some(fnode) = func {
        let inner = if fnode.kind() == "generic_function" {
            fnode.child_by_field_name("function").unwrap_or(fnode)
        } else {
            fnode
        };
        match inner.kind() {
            "field_expression" => {
                if let Some(val) = inner.child_by_field_name("value") {
                    if matches!(
                        val.kind(),
                        "call_expression" | "await_expression" | "try_expression"
                    ) {
                        visit_rust(collector, val, bytes, depth, parent);
                    }
                }
                let method = inner
                    .child_by_field_name("field")
                    .map(|n| compact_ws(node_text(n, bytes)))
                    .unwrap_or_default();
                let recv_txt = inner
                    .child_by_field_name("value")
                    .map(|v| shorten_receiver_text(&compact_ws(node_text(v, bytes))))
                    .unwrap_or_default();
                is_spawn = is_rust_spawn_name(&method);
                callee_display = if recv_txt.is_empty() {
                    method
                } else {
                    format!("{recv_txt}.{method}")
                };
            }
            "scoped_identifier" => {
                let path_txt = compact_ws(node_text(inner, bytes));
                let tail = inner
                    .child_by_field_name("name")
                    .map(|n| compact_ws(node_text(n, bytes)))
                    .unwrap_or_else(|| path_txt.clone());
                is_spawn = is_rust_spawn_name(&tail);
                callee_display = path_txt;
            }
            "identifier" => {
                let name = compact_ws(node_text(inner, bytes));
                is_spawn = is_rust_spawn_name(&name);
                callee_display = name;
            }
            _ => {
                visit_rust(collector, inner, bytes, depth, parent);
                callee_display = compact_ws(node_text(inner, bytes));
            }
        }
    }

    let args_txt = call_node
        .child_by_field_name("arguments")
        .map(|a| compact_ws(node_text(a, bytes)))
        .unwrap_or_else(|| "()".to_string());
    let text = format_call_text(&callee_display, &args_txt);

    if is_spawn {
        let spawn_idx = collector.push_event(line, depth, "SPAWN", text, true, parent);
        if let Some(args) = call_node.child_by_field_name("arguments") {
            visit_rust(collector, args, bytes, depth + 1, Some(spawn_idx));
        }
    } else {
        collector.push_event(line, depth, "CALL", text, false, parent);
        if let Some(args) = call_node.child_by_field_name("arguments") {
            visit_rust(collector, args, bytes, depth, parent);
        }
    }
}

fn has_child_token(node: Node<'_>, kind: &str) -> bool {
    let mut c = node.walk();
    let found = node.children(&mut c).any(|ch| ch.kind() == kind);
    found
}

fn unwrap_rust_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = first_named_child(node) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn is_rust_spawn_name(name: &str) -> bool {
    matches!(
        name,
        "spawn" | "spawn_local" | "spawn_blocking" | "spawn_named"
    )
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
