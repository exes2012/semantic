use tree_sitter::Node;

use super::body_summary::format_chain_call_text;
use super::extract_ts::unwrap_ts_expr;
use super::normalize::compact_ws;
use super::resolve::{first_named_child, node_text};
use super::timeline::{
    format_call_text, is_trivial_timeline_call, shorten_receiver_text, EventCollector,
    MAX_TIMELINE_TEXT_CHARS,
};

pub(super) fn visit_ts(
    collector: &mut EventCollector,
    node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => return,
        "statement_block" => {
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.is_named() {
                    let sub_stmt = collector.alloc_stmt();
                    visit_ts(collector, ch, bytes, depth, sub_stmt, parent);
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
                format!("if {cond_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_ts(collector, cond, bytes, depth + 1, stmt_id, Some(if_idx));
            }
            if let Some(cons) = node.child_by_field_name("consequence") {
                let pushed = collector.summary.enter_body(cond_id, Some(&clean_c));
                let cons_stmt = collector.alloc_stmt();
                visit_ts(collector, cons, bytes, depth + 1, cons_stmt, Some(if_idx));
                collector.summary.leave_body(pushed);
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                let alt_stmt = collector.alloc_stmt();
                visit_ts_else(collector, alt, bytes, depth, alt_stmt, parent);
            }
            return;
        }
        "switch_statement" => {
            let val_txt = node
                .child_by_field_name("value")
                .map(|v| compact_ws(node_text(v, bytes)))
                .unwrap_or_default();
            if let Some(val) = node.child_by_field_name("value") {
                visit_ts(collector, val, bytes, depth, stmt_id, parent);
            }
            let sw_cond = collector
                .summary
                .push_switch_cond(line, "switch ", &val_txt, true);
            let sw_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "MATCH",
                format!("switch {val_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            let pushed_sw = collector.summary.enter_body(sw_cond, None);
            if let Some(body) = node.child_by_field_name("body") {
                let mut sc = body.walk();
                for sec in body.children(&mut sc) {
                    match sec.kind() {
                        "switch_case" => {
                            let arm_line = sec.start_position().row + 1;
                            let val_label = sec
                                .child_by_field_name("value")
                                .map(|v| compact_ws(node_text(v, bytes)))
                                .unwrap_or_default();
                            let arm_stmt = collector.alloc_stmt();
                            let arm_idx = collector.push_event(
                                arm_line,
                                arm_stmt,
                                depth + 1,
                                "ARM",
                                format!("case {val_label}:"),
                                false,
                                false,
                                Vec::new(),
                                Some(sw_idx),
                            );
                            let val_id = sec.child_by_field_name("value").map(|v| v.id());
                            let mut cc = sec.walk();
                            for ch in sec.named_children(&mut cc) {
                                if Some(ch.id()) == val_id || ch.kind() == "break_statement" {
                                    continue;
                                }
                                let sub_stmt = collector.alloc_stmt();
                                visit_ts(collector, ch, bytes, depth + 2, sub_stmt, Some(arm_idx));
                            }
                        }
                        "switch_default" => {
                            let arm_line = sec.start_position().row + 1;
                            let arm_stmt = collector.alloc_stmt();
                            let arm_idx = collector.push_event(
                                arm_line,
                                arm_stmt,
                                depth + 1,
                                "ARM",
                                "default:".to_string(),
                                false,
                                false,
                                Vec::new(),
                                Some(sw_idx),
                            );
                            let mut cc = sec.walk();
                            for ch in sec.named_children(&mut cc) {
                                if ch.kind() == "break_statement" {
                                    continue;
                                }
                                let sub_stmt = collector.alloc_stmt();
                                visit_ts(collector, ch, bytes, depth + 2, sub_stmt, Some(arm_idx));
                            }
                        }
                        _ => {}
                    }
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
                visit_ts(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
            }
            return;
        }
        "for_in_statement" => {
            let left = node
                .child_by_field_name("left")
                .map(|l| compact_ws(node_text(l, bytes)))
                .unwrap_or_default();
            let op = node
                .child_by_field_name("operator")
                .map(|o| compact_ws(node_text(o, bytes)))
                .unwrap_or_else(|| "of".to_string());
            let right_txt = node
                .child_by_field_name("right")
                .map(|r| compact_ws(node_text(r, bytes)))
                .unwrap_or_default();
            if let Some(r) = node.child_by_field_name("right") {
                visit_ts(collector, r, bytes, depth, stmt_id, parent);
            }
            let prefix = if has_ts_child_token(node, "await") {
                "for await"
            } else {
                "for"
            };
            let loop_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "LOOP",
                format!("{prefix} ({left} {op} {right_txt})"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_ts(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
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
                format!("while {cond_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_ts(collector, cond, bytes, depth + 1, stmt_id, Some(loop_idx));
            }
            if let Some(body) = node.child_by_field_name("body") {
                let pushed = collector.summary.enter_body(cond_id, None);
                let body_stmt = collector.alloc_stmt();
                visit_ts(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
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
                format!("do while {cond_txt}"),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let pushed = collector.summary.enter_body(cond_id, None);
                let body_stmt = collector.alloc_stmt();
                visit_ts(collector, body, bytes, depth + 1, body_stmt, Some(loop_idx));
                collector.summary.leave_body(pushed);
            }
            if let Some(cond) = node.child_by_field_name("condition") {
                visit_ts(collector, cond, bytes, depth + 1, stmt_id, Some(loop_idx));
            }
            return;
        }
        "try_statement" => {
            let try_idx = collector.push_event(
                line,
                stmt_id,
                depth,
                "TRY",
                "try".to_string(),
                false,
                false,
                Vec::new(),
                parent,
            );
            if let Some(body) = node.child_by_field_name("body") {
                let body_stmt = collector.alloc_stmt();
                visit_ts(collector, body, bytes, depth + 1, body_stmt, Some(try_idx));
            }
            if let Some(handler) = node.child_by_field_name("handler") {
                let h_line = handler.start_position().row + 1;
                let h_stmt = collector.alloc_stmt();
                let param = handler
                    .child_by_field_name("parameter")
                    .map(|p| format!(" ({})", compact_ws(node_text(p, bytes))))
                    .unwrap_or_default();
                let catch_idx = collector.push_event(
                    h_line,
                    h_stmt,
                    depth,
                    "CATCH",
                    format!("catch{param}"),
                    false,
                    false,
                    Vec::new(),
                    parent,
                );
                if let Some(body) = handler.child_by_field_name("body") {
                    let b_stmt = collector.alloc_stmt();
                    visit_ts(collector, body, bytes, depth + 1, b_stmt, Some(catch_idx));
                }
            }
            if let Some(fin) = node.child_by_field_name("finalizer") {
                let f_line = fin.start_position().row + 1;
                let f_stmt = collector.alloc_stmt();
                let fin_idx = collector.push_event(
                    f_line,
                    f_stmt,
                    depth,
                    "FINALLY",
                    "finally".to_string(),
                    false,
                    false,
                    Vec::new(),
                    parent,
                );
                if let Some(body) = fin.child_by_field_name("body") {
                    let b_stmt = collector.alloc_stmt();
                    visit_ts(collector, body, bytes, depth + 1, b_stmt, Some(fin_idx));
                }
            }
            return;
        }
        "arrow_function" | "function_expression" | "generator_function" => {
            let params_txt = node
                .child_by_field_name("parameters")
                .or_else(|| node.child_by_field_name("parameter"))
                .map(|p| compact_ws(node_text(p, bytes)))
                .unwrap_or_else(|| "()".to_string());
            let is_async = has_ts_child_token(node, "async");
            let label = match (node.kind(), is_async) {
                ("arrow_function", true) => format!("async {params_txt} =>"),
                ("arrow_function", false) => format!("{params_txt} =>"),
                (_, true) => format!("async function {params_txt}"),
                (_, false) => format!("function {params_txt}"),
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
                visit_ts(collector, body, bytes, depth + 1, body_stmt, Some(cl_idx));
            }
            return;
        }
        "call_expression" => {
            visit_ts_call_chain(collector, node, bytes, depth, stmt_id, parent);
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
                    visit_ts(collector, inner_node, bytes, depth, stmt_id, parent);
                } else {
                    visit_ts(collector, inner_node, bytes, depth, stmt_id, parent);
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
        "assignment_expression" | "augmented_assignment_expression" => {
            collector.summary.record_ts_set(node, bytes);
            collector.summary.mark_action();
            if let Some(right) = node.child_by_field_name("right") {
                visit_ts(collector, right, bytes, depth, stmt_id, parent);
            }
            if let Some(left) = node.child_by_field_name("left") {
                let unwrapped = unwrap_ts_expr(left);
                if unwrapped.kind() == "member_expression" {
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
                if let Some(obj) = unwrapped.child_by_field_name("object") {
                    visit_ts(collector, obj, bytes, depth, stmt_id, parent);
                }
            }
            return;
        }
        "update_expression" => {
            if let Some(arg) = node.child_by_field_name("argument") {
                let unwrapped = unwrap_ts_expr(arg);
                if unwrapped.kind() == "member_expression" {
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
        "return_statement" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                visit_ts(collector, ch, bytes, depth, stmt_id, parent);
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
        "throw_statement" => {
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
        "break_statement" => {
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
        "continue_statement" => {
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
        "variable_declarator" | "object" => {
            collector.summary.record_ts_set(node, bytes);
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        visit_ts(collector, ch, bytes, depth, stmt_id, parent);
    }
}

fn visit_ts_else(
    collector: &mut EventCollector,
    else_node: Node<'_>,
    bytes: &[u8],
    depth: usize,
    stmt_id: usize,
    parent: Option<usize>,
) {
    let line = else_node.start_position().row + 1;
    let Some(inner) = first_named_child(else_node) else {
        return;
    };
    if inner.kind() == "if_statement" {
        let cond_txt = inner
            .child_by_field_name("condition")
            .map(|c| compact_ws(node_text(c, bytes)))
            .unwrap_or_default();
        let (cond_id, clean_c) = collector
            .summary
            .push_branch_cond(line, "else if ", &cond_txt, true);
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
        if let Some(c) = inner.child_by_field_name("condition") {
            visit_ts(collector, c, bytes, depth + 1, stmt_id, Some(elif_idx));
        }
        if let Some(cons) = inner.child_by_field_name("consequence") {
            let pushed = collector.summary.enter_body(cond_id, Some(&clean_c));
            let cons_stmt = collector.alloc_stmt();
            visit_ts(collector, cons, bytes, depth + 1, cons_stmt, Some(elif_idx));
            collector.summary.leave_body(pushed);
        }
        if let Some(next_alt) = inner.child_by_field_name("alternative") {
            let next_stmt = collector.alloc_stmt();
            visit_ts_else(collector, next_alt, bytes, depth, next_stmt, parent);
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
        visit_ts(collector, inner, bytes, depth + 1, body_stmt, Some(else_idx));
    }
}

struct TsCallInfo<'a> {
    call_node: Node<'a>,
    line: usize,
    is_trivial: bool,
    tail_name: String,
    callee_display: String,
    root_receiver: Option<(String, Node<'a>)>,
    unrecognized_callee: Option<Node<'a>>,
}

fn inspect_ts_call<'a>(node: Node<'a>, bytes: &[u8]) -> TsCallInfo<'a> {
    let line = node.start_position().row + 1;
    let mut tail_name = String::new();
    let mut callee_display = String::new();
    let mut root_receiver = None;
    let mut unrecognized_callee = None;

    if let Some(fnode_raw) = node.child_by_field_name("function") {
        let inner = unwrap_ts_expr(fnode_raw);
        match inner.kind() {
            "member_expression" => {
                let method = inner
                    .child_by_field_name("property")
                    .map(|p| compact_ws(node_text(p, bytes)))
                    .unwrap_or_default();
                let obj_node = inner.child_by_field_name("object");
                let raw_recv = obj_node
                    .map(|o| compact_ws(node_text(o, bytes)))
                    .unwrap_or_default();
                if let Some(on) = obj_node {
                    root_receiver = Some((raw_recv.clone(), on));
                }
                let short_recv = shorten_receiver_text(&raw_recv);
                tail_name = method.clone();
                callee_display = if short_recv.is_empty() {
                    method
                } else {
                    format!("{short_recv}.{method}")
                };
            }
            "identifier" => {
                let name = compact_ws(node_text(inner, bytes));
                tail_name = name.clone();
                callee_display = name;
            }
            _ => {
                unrecognized_callee = Some(inner);
                callee_display = compact_ws(node_text(inner, bytes));
                tail_name = callee_display.clone();
            }
        }
    }

    let is_trivial = is_trivial_timeline_call(&callee_display, &tail_name);
    TsCallInfo {
        call_node: node,
        line,
        is_trivial,
        tail_name,
        callee_display,
        root_receiver,
        unrecognized_callee,
    }
}

fn visit_ts_call_chain(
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
        let info = inspect_ts_call(cur, bytes);
        let next_call = info.root_receiver.as_ref().and_then(|(_, rn)| {
            let u = unwrap_ts_expr(*rn);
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

    if let Some((_, root_expr)) = chain[0].root_receiver.as_ref() {
        if ts_expr_contains_call_or_control(*root_expr) {
            visit_ts(collector, *root_expr, bytes, depth, stmt_id, parent);
        }
    }
    if let Some(unrec) = chain[0].unrecognized_callee {
        visit_ts(collector, unrec, bytes, depth, stmt_id, parent);
    }

    for link in &chain {
        collector
            .summary
            .record_call_guard(link.line, link.tail_name.clone());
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
        let args_txt = chain[0]
            .call_node
            .child_by_field_name("arguments")
            .map(|a| compact_ws(node_text(a, bytes)))
            .unwrap_or_else(|| "()".to_string());
        format_call_text(&chain[0].callee_display, &args_txt)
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
            visit_ts(collector, args, bytes, depth, stmt_id, parent);
            if link.is_trivial {
                collector.mark_trivial_only_closures_after(before);
            }
        }
    }
}

fn ts_expr_contains_call_or_control(node: Node<'_>) -> bool {
    match node.kind() {
        "identifier" | "this" | "super" => false,
        "member_expression" => node
            .child_by_field_name("object")
            .is_some_and(ts_expr_contains_call_or_control),
        _ => true,
    }
}

fn has_ts_child_token(node: Node<'_>, kind: &str) -> bool {
    let mut c = node.walk();
    let found = node.children(&mut c).any(|ch| ch.kind() == kind);
    found
}
