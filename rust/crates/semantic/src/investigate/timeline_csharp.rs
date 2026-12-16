use tree_sitter::Node;

use super::normalize::compact_ws;
use super::resolve::{clip_chars, extract_cs_simple_ident, first_named_child, node_text};
use super::timeline::{
    format_call_text, is_trivial_timeline_call, shorten_receiver_text, EventCollector,
    MAX_TIMELINE_TEXT_CHARS,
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
                let cons_stmt = collector.alloc_stmt();
                visit_csharp(collector, cons, bytes, depth + 1, cons_stmt, Some(if_idx));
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
                        arm_line,
                        arm_stmt,
                        depth + 1,
                        "ARM",
                        pat,
                        false,
                        false,
                        Vec::new(),
                        Some(sw_idx),
                    );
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
                            let body_stmt = collector.alloc_stmt();
                            visit_csharp(collector, ch, bytes, depth + 2, body_stmt, Some(arm_idx));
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
                visit_csharp(collector, val, bytes, depth, stmt_id, parent);
                named.remove(0);
            }
            let sw_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "MATCH",
                format!("{val_txt} switch"),
                false,
                false,
                Vec::new(),
                parent,
            );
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
                    arm_line,
                    arm_stmt,
                    depth + 1,
                    "ARM",
                    pat,
                    false,
                    false,
                    Vec::new(),
                    Some(sw_idx),
                );
                for part in parts.into_iter().skip(1) {
                    let p_stmt = collector.alloc_stmt();
                    visit_csharp(collector, part, bytes, depth + 2, p_stmt, Some(arm_idx));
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
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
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
                let body_stmt = collector.alloc_stmt();
                visit_csharp(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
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
            let cons_stmt = collector.alloc_stmt();
            visit_csharp(collector, cons, bytes, depth + 1, cons_stmt, Some(elif_idx));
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

fn visit_csharp_invocation_chain(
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

    if chain.iter().any(|l| l.is_spawn) {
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
        if raw_chosen.chars().count() <= MAX_TIMELINE_TEXT_CHARS {
            raw_chosen
        } else if let Some((ref root_raw, _)) = chain[0].root_expr {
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
