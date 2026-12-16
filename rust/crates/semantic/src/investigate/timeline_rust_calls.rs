use tree_sitter::Node;

use super::body_summary::format_chain_call_text;
use super::normalize::compact_ws;
use super::resolve::node_text;
use super::timeline::{
    format_call_text, is_trivial_timeline_call, shorten_receiver_text, EventCollector,
    MAX_TIMELINE_TEXT_CHARS,
};
use super::timeline_rust::{unwrap_rust_parens, visit_rust};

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

pub(super) fn visit_rust_call_chain(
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

    for link in &chain {
        collector
            .summary
            .record_call_guard(link.line, link.tail_name.clone());
    }

    if chain.iter().any(|l| l.is_spawn) {
        collector.summary.mark_action();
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
    if !all_trivial {
        collector.summary.mark_action();
    }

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
        let root_raw = chain[0].root_receiver.as_ref().map(|(r, _)| r.as_str());
        format_chain_call_text(raw_chosen, root_raw, MAX_TIMELINE_TEXT_CHARS)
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

fn is_rust_spawn_name(name: &str) -> bool {
    matches!(
        name,
        "spawn" | "spawn_local" | "spawn_blocking" | "spawn_named"
    )
}
