use tree_sitter::Node;

use super::normalize::compact_ws;
use super::resolve::{clip_chars, first_named_child, node_text};
use super::timeline::{
    format_call_text, is_trivial_timeline_call, shorten_receiver_text, EventCollector,
    MAX_TIMELINE_TEXT_CHARS,
};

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
                let cons_stmt = collector.alloc_stmt();
                visit_rust(collector, cons, bytes, depth + 1, cons_stmt, Some(if_idx));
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
                    if let Some(pat) = arm.child_by_field_name("pattern") {
                        if let Some(guard) = pat.child_by_field_name("condition") {
                            visit_rust(collector, guard, bytes, depth + 2, arm_stmt, Some(arm_idx));
                        }
                    }
                    if let Some(val) = arm.child_by_field_name("value") {
                        let body_stmt = collector.alloc_stmt();
                        visit_rust(collector, val, bytes, depth + 2, body_stmt, Some(arm_idx));
                    }
                }
            }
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
                let body_stmt = collector.alloc_stmt();
                visit_rust(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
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
                let cons_stmt = collector.alloc_stmt();
                visit_rust(collector, cons, bytes, depth + 1, cons_stmt, Some(elif_idx));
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

struct RustCallInfo<'a> {
    call_node: Node<'a>,
    line: usize,
    is_spawn: bool,
    is_trivial: bool,
    tail_name: String,
    callee_display: String,
    root_receiver: Option<(String, Node<'a>)>,
    unrecognized_callee: Option<Node<'a>>,
}

fn inspect_rust_call<'a>(node: Node<'a>, bytes: &[u8]) -> RustCallInfo<'a> {
    let line = node.start_position().row + 1;
    let mut is_spawn = false;
    let mut tail_name = String::new();
    let mut callee_display = String::new();
    let mut root_receiver = None;
    let mut unrecognized_callee = None;

    if let Some(fnode) = node.child_by_field_name("function") {
        let inner = if fnode.kind() == "generic_function" {
            fnode.child_by_field_name("function").unwrap_or(fnode)
        } else {
            fnode
        };
        match inner.kind() {
            "field_expression" => {
                let method = inner
                    .child_by_field_name("field")
                    .map(|n| compact_ws(node_text(n, bytes)))
                    .unwrap_or_default();
                let recv_node = inner.child_by_field_name("value");
                let raw_recv = recv_node
                    .map(|v| compact_ws(node_text(v, bytes)))
                    .unwrap_or_default();
                if let Some(rn) = recv_node {
                    root_receiver = Some((raw_recv.clone(), rn));
                }
                let short_recv = shorten_receiver_text(&raw_recv);
                tail_name = method.clone();
                is_spawn = is_rust_spawn_name(&method);
                callee_display = if short_recv.is_empty() {
                    method
                } else {
                    format!("{short_recv}.{method}")
                };
            }
            "scoped_identifier" => {
                let path_txt = compact_ws(node_text(inner, bytes));
                let tail = inner
                    .child_by_field_name("name")
                    .map(|n| compact_ws(node_text(n, bytes)))
                    .unwrap_or_else(|| path_txt.clone());
                tail_name = tail;
                is_spawn = is_rust_spawn_name(&tail_name);
                callee_display = path_txt;
            }
            "identifier" => {
                let name = compact_ws(node_text(inner, bytes));
                tail_name = name.clone();
                is_spawn = is_rust_spawn_name(&name);
                callee_display = name;
            }
            _ => {
                unrecognized_callee = Some(inner);
                callee_display = compact_ws(node_text(inner, bytes));
                tail_name = callee_display.clone();
            }
        }
    }

    let is_trivial = !is_spawn && is_trivial_timeline_call(&callee_display, &tail_name);
    RustCallInfo {
        call_node: node,
        line,
        is_spawn,
        is_trivial,
        tail_name,
        callee_display,
        root_receiver,
        unrecognized_callee,
    }
}

fn visit_rust_call_chain(
    collector: &mut EventCollector,
    call_node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let mut chain_rev = Vec::new();
    let mut cur = call_node;
    loop {
        let info = inspect_rust_call(cur, bytes);
        let next_call = info.root_receiver.as_ref().and_then(|(_, rn)| {
            let u = unwrap_rust_parens(*rn);
            (u.kind() == "call_expression").then_some(u)
        });
        chain_rev.push(info);
        if let Some(prev) = next_call {
            cur = prev;
        } else {
            break;
        }
    }
    chain_rev.reverse();
    let chain = chain_rev;

    // Visit complex root expression (e.g., `client.connect().await?.finish()`) before the chain event.
    if let Some((_, root_expr)) = chain[0].root_receiver.as_ref() {
        if expr_contains_call_or_control(*root_expr) {
            visit_rust(collector, *root_expr, bytes, depth, stmt_id, parent);
        }
    }
    if let Some(unrec) = chain[0].unrecognized_callee {
        visit_rust(collector, unrec, bytes, depth, stmt_id, parent);
    }

    if chain.iter().any(|l| l.is_spawn) {
        for link in &chain {
            let text = format_single_rust_call(link, bytes);
            let match_names = vec![
                link.tail_name.clone(),
                link.callee_display.clone(),
                text.clone(),
            ];
            if link.is_spawn {
                let spawn_idx = collector.push_event(
                    link.line,
                    stmt_id,
                    depth,
                    "SPAWN",
                    text,
                    true,
                    false,
                    match_names,
                    parent,
                );
                if let Some(args) = link.call_node.child_by_field_name("arguments") {
                    visit_rust(collector, args, bytes, depth + 1, stmt_id, Some(spawn_idx));
                }
            } else {
                collector.push_event(
                    link.line,
                    stmt_id,
                    depth,
                    "CALL",
                    text,
                    false,
                    link.is_trivial,
                    match_names,
                    parent,
                );
                if let Some(args) = link.call_node.child_by_field_name("arguments") {
                    visit_rust(collector, args, bytes, depth, stmt_id, parent);
                }
            }
        }
        return;
    }

    let last_meaningful = chain.iter().rposition(|l| !l.is_trivial);
    let chosen_idx = last_meaningful.unwrap_or(chain.len() - 1);
    let all_trivial = last_meaningful.is_none();

    let mut match_names = Vec::with_capacity(chain.len() * 2 + 1);
    for l in &chain {
        match_names.push(l.tail_name.clone());
        match_names.push(l.callee_display.clone());
    }
    let full_raw = compact_ws(node_text(chain.last().unwrap().call_node, bytes));
    match_names.push(full_raw);

    let text = if chosen_idx == 0 {
        format_single_rust_call(&chain[0], bytes)
    } else {
        let chosen_node = chain[chosen_idx].call_node;
        let raw_chosen = compact_ws(node_text(chosen_node, bytes));
        if raw_chosen.chars().count() <= MAX_TIMELINE_TEXT_CHARS {
            raw_chosen
        } else if let Some((ref root_raw, _)) = chain[0].root_receiver {
            let short = shorten_receiver_text(root_raw);
            if short != *root_raw {
                if let Some(rest) = raw_chosen.strip_prefix(root_raw.as_str()) {
                    clip_chars(&format!("{short}{rest}"), MAX_TIMELINE_TEXT_CHARS)
                } else {
                    clip_chars(&raw_chosen, MAX_TIMELINE_TEXT_CHARS)
                }
            } else {
                clip_chars(&raw_chosen, MAX_TIMELINE_TEXT_CHARS)
            }
        } else {
            clip_chars(&raw_chosen, MAX_TIMELINE_TEXT_CHARS)
        }
    };

    collector.push_event(
        chain[chosen_idx].line,
        stmt_id,
        depth,
        "CALL",
        text,
        false,
        all_trivial,
        match_names,
        parent,
    );

    for link in &chain {
        if let Some(args) = link.call_node.child_by_field_name("arguments") {
            let before = collector.events.len();
            visit_rust(collector, args, bytes, depth, stmt_id, parent);
            if link.is_trivial {
                collector.mark_trivial_only_closures_after(before);
            }
        }
    }
}

fn format_single_rust_call(link: &RustCallInfo<'_>, bytes: &[u8]) -> String {
    let args_txt = link
        .call_node
        .child_by_field_name("arguments")
        .map(|a| compact_ws(node_text(a, bytes)))
        .unwrap_or_else(|| "()".to_string());
    format_call_text(&link.callee_display, &args_txt)
}

fn expr_contains_call_or_control(node: Node<'_>) -> bool {
    match node.kind() {
        "identifier" | "self" | "scoped_identifier" | "type_identifier" => false,
        "field_expression" => node
            .child_by_field_name("value")
            .is_some_and(expr_contains_call_or_control),
        _ => true,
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
