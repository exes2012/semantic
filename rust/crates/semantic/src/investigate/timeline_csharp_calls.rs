use tree_sitter::Node;

use super::body_summary::{clean_cond_text, format_chain_call_text};
use super::normalize::compact_ws;
use super::resolve::{extract_cs_simple_ident, first_named_child, node_text};
use super::timeline::{
    format_call_text, is_trivial_timeline_call, shorten_receiver_text, EventCollector,
    MAX_TIMELINE_TEXT_CHARS,
};
use super::timeline_csharp::visit_csharp;

struct CsCallInfo<'a> {
    node: Node<'a>,
    line: usize,
    is_spawn: bool,
    is_trivial: bool,
    method_base: String,
    callee_display: String,
    root_expr: Option<(String, Node<'a>)>,
}

fn inspect_cs_call<'a>(node: Node<'a>, bytes: &[u8]) -> CsCallInfo<'a> {
    let line = node.start_position().row + 1;
    let mut is_spawn = false;
    let mut method_base = String::new();
    let mut callee_display = String::new();
    let mut root_expr = None;

    if let Some(fnode) = node.child_by_field_name("function") {
        if fnode.kind() == "member_access_expression" {
            let method = fnode
                .child_by_field_name("name")
                .map(|n| extract_cs_simple_ident(n, bytes))
                .unwrap_or_default();
            let expr_node = fnode.child_by_field_name("expression");
            let raw_recv = expr_node
                .map(|e| compact_ws(node_text(e, bytes)))
                .unwrap_or_default();
            if let Some(en) = expr_node {
                root_expr = Some((raw_recv.clone(), en));
            }
            let short_recv = shorten_receiver_text(&raw_recv);
            method_base = method.split('<').next().unwrap_or(&method).to_string();
            is_spawn = is_cs_spawn_call(&short_recv, &method);
            callee_display = if short_recv.is_empty() {
                method
            } else {
                format!("{short_recv}.{method}")
            };
        } else {
            callee_display = compact_ws(node_text(fnode, bytes));
            method_base = extract_cs_simple_ident(fnode, bytes);
        }
    }

    let is_trivial = !is_spawn && is_trivial_timeline_call(&callee_display, &method_base);
    CsCallInfo {
        node,
        line,
        is_spawn,
        is_trivial,
        method_base,
        callee_display,
        root_expr,
    }
}

pub(super) fn visit_csharp_invocation_chain(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let mut chain_rev = Vec::new();
    let mut cur = node;
    loop {
        let info = inspect_cs_call(cur, bytes);
        let next_inv = info.root_expr.as_ref().and_then(|(_, en)| {
            let mut u = *en;
            while u.kind() == "parenthesized_expression" {
                u = first_named_child(u)?;
            }
            (u.kind() == "invocation_expression").then_some(u)
        });
        chain_rev.push(info);
        if let Some(prev) = next_inv {
            cur = prev;
        } else {
            break;
        }
    }
    chain_rev.reverse();
    let chain = chain_rev;

    if let Some((_, root_node)) = chain[0].root_expr.as_ref() {
        if !matches!(
            root_node.kind(),
            "identifier" | "this_expression" | "member_access_expression" | "predefined_type"
        ) {
            visit_csharp(collector, *root_node, bytes, depth, stmt_id, parent);
        }
    }

    for link in &chain {
        collector
            .summary
            .record_call_guard(link.line, link.method_base.clone());
    }

    if chain.iter().any(|l| l.is_spawn) {
        collector.summary.mark_action();
        for link in &chain {
            let text = format_single_cs_call(link, bytes);
            let match_names = vec![
                link.method_base.clone(),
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
                if let Some(args) = link.node.child_by_field_name("arguments") {
                    visit_csharp(collector, args, bytes, depth + 1, stmt_id, Some(spawn_idx));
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
                if let Some(args) = link.node.child_by_field_name("arguments") {
                    visit_csharp(collector, args, bytes, depth, stmt_id, parent);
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
        match_names.push(l.method_base.clone());
        match_names.push(l.callee_display.clone());
    }
    let full_raw = compact_ws(node_text(chain.last().unwrap().node, bytes));
    match_names.push(full_raw);

    let text = if chosen_idx == 0 {
        format_single_cs_call(&chain[0], bytes)
    } else {
        let raw_chosen = compact_ws(node_text(chain[chosen_idx].node, bytes));
        let root_raw = chain[0].root_expr.as_ref().map(|(r, _)| r.as_str());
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
        if let Some(args) = link.node.child_by_field_name("arguments") {
            let before = collector.events.len();
            visit_csharp(collector, args, bytes, depth, stmt_id, parent);
            if link.is_trivial {
                collector.mark_trivial_only_closures_after(before);
            }
        }
    }
}

fn format_single_cs_call(link: &CsCallInfo<'_>, bytes: &[u8]) -> String {
    let args_txt = link
        .node
        .child_by_field_name("arguments")
        .map(|a| compact_ws(node_text(a, bytes)))
        .unwrap_or_else(|| "()".to_string());
    format_call_text(&link.callee_display, &args_txt)
}

fn is_cs_spawn_call(recv: &str, method: &str) -> bool {
    let m_base = method.split('<').next().unwrap_or(method);
    (recv == "Task" && m_base == "Run")
        || (recv.ends_with(".Factory") && m_base == "StartNew")
        || (recv == "Task.Factory" && m_base == "StartNew")
}

pub(super) fn summarize_cs_switch_section(sec: Node<'_>, bytes: &[u8]) -> String {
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

pub(super) fn find_cs_when_clause<'a>(sec: Node<'a>, bytes: &[u8]) -> Option<(Node<'a>, String)> {
    let mut c = sec.walk();
    for ch in sec.children(&mut c) {
        if ch.kind() == "when_clause" {
            let expr = first_named_child(ch)?;
            return Some((ch, clean_cond_text(node_text(expr, bytes), true)));
        }
        if ch.kind() == "case_pattern_switch_label" {
            let mut lc = ch.walk();
            for sub in ch.children(&mut lc) {
                if sub.kind() == "when_clause" {
                    let expr = first_named_child(sub)?;
                    return Some((sub, clean_cond_text(node_text(expr, bytes), true)));
                }
            }
        }
    }
    None
}
