use tree_sitter::Node;

use super::body_summary::{BodySummaryFacts, SetEntry, MAX_SET_RHS_CHARS};
use super::extract_ts::{extract_ts_string_node, unwrap_ts_expr};
use super::normalize::{compact_ws, is_screaming_case, is_trivial_call, shorten_receiver_text};
use super::resolve::{clip_chars, first_named_child, node_text};

fn push_set_entry(
    facts: &mut BodySummaryFacts,
    line: usize,
    lhs_raw: &str,
    sep: &str,
    rhs_raw: &str,
    is_field_or_init: bool,
    in_guard: bool,
) {
    let lhs_compact = compact_ws(lhs_raw);
    let rhs_compact = compact_ws(rhs_raw);
    if lhs_compact.is_empty() || rhs_compact.is_empty() {
        return;
    }
    if rhs_compact.chars().count() > MAX_SET_RHS_CHARS {
        return;
    }
    let lhs_short = shorten_lhs_member(&lhs_compact);
    let tier = classify_set_tier(&rhs_compact, is_field_or_init, in_guard);
    let display = format!("{lhs_short}{sep}{rhs_compact}");
    let dedup_key = display.clone();
    let seq = facts.sets.len();
    facts.sets.push(SetEntry {
        line,
        seq,
        dedup_key,
        display,
        tier,
    });
}

fn shorten_lhs_member(lhs: &str) -> String {
    if lhs.chars().count() <= 28 {
        return lhs.to_string();
    }
    if let Some((recv, field)) = lhs.rsplit_once('.') {
        format!("{}.{field}", shorten_receiver_text(recv))
    } else {
        clip_chars(lhs, 32)
    }
}

fn classify_set_tier(rhs: &str, is_field_or_init: bool, in_guard: bool) -> u8 {
    let is_boring_default = matches!(
        rhs,
        "None" | "null" | "undefined" | "Default::default()" | "default" | "()"
    );
    if is_boring_default {
        return 1;
    }
    let tail = rhs
        .rsplit("::")
        .next()
        .unwrap_or(rhs)
        .rsplit('.')
        .next()
        .unwrap_or(rhs);
    if is_field_or_init || in_guard || is_screaming_case(tail) {
        3
    } else {
        2
    }
}

fn extract_assign_op(node: Node<'_>, bytes: &[u8], left: Node<'_>, right: Node<'_>) -> String {
    if let Some(op) = node.child_by_field_name("operator") {
        let t = compact_ws(node_text(op, bytes));
        if !t.is_empty() {
            return t;
        }
    }
    if left.end_byte() <= right.start_byte() {
        if let Ok(mid) = std::str::from_utf8(&bytes[left.end_byte()..right.start_byte()]) {
            let t = mid.trim();
            if !t.is_empty() && t.len() <= 4 && !t.contains('/') {
                return t.to_string();
            }
        }
    }
    "=".to_string()
}

pub(super) fn record_rust_set(
    facts: &mut BodySummaryFacts,
    node: Node<'_>,
    bytes: &[u8],
    in_guard: bool,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "assignment_expression" | "compound_assignment_expr" => {
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return;
            };
            let mut u = left;
            while u.kind() == "parenthesized_expression" {
                let Some(inner) = first_named_child(u) else { break };
                u = inner;
            }
            let is_field = match u.kind() {
                "field_expression" => true,
                "identifier" => false,
                "unary_expression" => u
                    .child_by_field_name("argument")
                    .or_else(|| first_named_child(u))
                    .is_some_and(|a| matches!(a.kind(), "identifier" | "field_expression")),
                _ => return,
            };
            if is_simple_rust_rhs(right, bytes, is_field, 0) {
                let op = extract_assign_op(node, bytes, left, right);
                push_set_entry(
                    facts,
                    line,
                    node_text(u, bytes),
                    &format!(" {op} "),
                    node_text(right, bytes),
                    is_field,
                    in_guard,
                );
            }
        }
        "let_declaration" => {
            let (Some(pat), Some(val)) = (
                node.child_by_field_name("pattern"),
                node.child_by_field_name("value"),
            ) else {
                return;
            };
            let ident_node = if pat.kind() == "mut_pattern" {
                first_named_child(pat).unwrap_or(pat)
            } else {
                pat
            };
            if ident_node.kind() != "identifier" {
                return;
            }
            let lhs = compact_ws(node_text(ident_node, bytes));
            if lhs.is_empty() || lhs == "_" {
                return;
            }
            if is_simple_rust_rhs(val, bytes, false, 0) {
                push_set_entry(facts, line, &lhs, " = ", node_text(val, bytes), false, in_guard);
            }
        }
        "struct_expression" => {
            let Some(body) = node.child_by_field_name("body") else { return };
            let mut cursor = body.walk();
            for ch in body.children(&mut cursor) {
                if ch.kind() != "field_initializer" {
                    continue;
                }
                let (Some(f), Some(v)) = (
                    ch.child_by_field_name("field"),
                    ch.child_by_field_name("value"),
                ) else {
                    continue;
                };
                if is_simple_rust_rhs(v, bytes, false, 0) {
                    push_set_entry(
                        facts,
                        ch.start_position().row + 1,
                        node_text(f, bytes),
                        ": ",
                        node_text(v, bytes),
                        true,
                        in_guard,
                    );
                }
            }
        }
        _ => {}
    }
}

fn is_simple_rust_rhs(node: Node<'_>, bytes: &[u8], allow_call: bool, depth: u8) -> bool {
    if depth > 2 {
        return false;
    }
    match node.kind() {
        "parenthesized_expression" => first_named_child(node)
            .is_some_and(|ch| is_simple_rust_rhs(ch, bytes, allow_call, depth + 1)),
        "reference_expression" | "unary_expression" | "type_cast_expression" => node
            .child_by_field_name("value")
            .or_else(|| node.child_by_field_name("argument"))
            .or_else(|| first_named_child(node))
            .is_some_and(|ch| is_simple_rust_rhs(ch, bytes, false, depth + 1)),
        "integer_literal"
        | "float_literal"
        | "string_literal"
        | "raw_string_literal"
        | "char_literal"
        | "boolean_literal"
        | "unit_expression"
        | "identifier"
        | "scoped_identifier"
        | "field_expression"
        | "self" => true,
        "binary_expression" => {
            depth == 0
                && node
                    .child_by_field_name("left")
                    .is_some_and(|l| is_simple_rust_rhs(l, bytes, false, depth + 1))
                && node
                    .child_by_field_name("right")
                    .is_some_and(|r| is_simple_rust_rhs(r, bytes, false, depth + 1))
        }
        "call_expression" => {
            let func_txt = node
                .child_by_field_name("function")
                .map(|f| compact_ws(node_text(f, bytes)))
                .unwrap_or_default();
            if matches!(
                func_txt.as_str(),
                "Some" | "Ok" | "Err" | "Option::Some" | "Result::Ok" | "Result::Err"
            ) {
                return node
                    .child_by_field_name("arguments")
                    .and_then(first_named_child)
                    .is_some_and(|arg| is_simple_rust_rhs(arg, bytes, false, depth + 1));
            }
            if !allow_call || node.start_position().row != node.end_position().row {
                return false;
            }
            let tail = func_txt.rsplit("::").next().unwrap_or(&func_txt);
            !is_trivial_call(&func_txt, tail)
                && !compact_ws(node_text(node, bytes)).contains('{')
        }
        _ => false,
    }
}

pub(super) fn record_cs_set(
    facts: &mut BodySummaryFacts,
    node: Node<'_>,
    bytes: &[u8],
    in_guard: bool,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "assignment_expression" => {
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return;
            };
            let is_init = node
                .parent()
                .is_some_and(|p| p.kind() == "initializer_expression");
            let mut u = left;
            while u.kind() == "parenthesized_expression" {
                let Some(inner) = first_named_child(u) else { break };
                u = inner;
            }
            let is_field = match u.kind() {
                "member_access_expression" => true,
                "identifier" => is_init,
                _ => return,
            };
            if is_simple_cs_rhs(right, bytes, is_field && !is_init, 0) {
                let op = extract_assign_op(node, bytes, left, right);
                push_set_entry(
                    facts,
                    line,
                    node_text(u, bytes),
                    &format!(" {op} "),
                    node_text(right, bytes),
                    is_field || is_init,
                    in_guard,
                );
            }
        }
        "variable_declarator" => {
            let Some(decl) = node.parent() else { return };
            if decl.kind() != "variable_declaration"
                || decl.parent().is_some_and(|p| p.kind() == "for_statement")
            {
                return;
            }
            let Some(name_node) = node.child_by_field_name("name") else { return };
            let mut eq_node = None;
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() == "equals_value_clause" {
                    eq_node = Some(ch);
                    break;
                }
            }
            let Some(rhs) = eq_node.and_then(first_named_child) else { return };
            if is_simple_cs_rhs(rhs, bytes, false, 0) {
                push_set_entry(
                    facts,
                    line,
                    node_text(name_node, bytes),
                    " = ",
                    node_text(rhs, bytes),
                    false,
                    in_guard,
                );
            }
        }
        _ => {}
    }
}

fn is_simple_cs_rhs(node: Node<'_>, bytes: &[u8], allow_call: bool, depth: u8) -> bool {
    if depth > 2 {
        return false;
    }
    match node.kind() {
        "parenthesized_expression" => first_named_child(node)
            .is_some_and(|ch| is_simple_cs_rhs(ch, bytes, allow_call, depth + 1)),
        "cast_expression" => node
            .child_by_field_name("value")
            .is_some_and(|v| is_simple_cs_rhs(v, bytes, false, depth + 1)),
        "prefix_unary_expression" => node
            .child_by_field_name("argument")
            .or_else(|| first_named_child(node))
            .is_some_and(|ch| is_simple_cs_rhs(ch, bytes, false, depth + 1)),
        "integer_literal"
        | "real_literal"
        | "string_literal"
        | "verbatim_string_literal"
        | "raw_string_literal"
        | "character_literal"
        | "boolean_literal"
        | "null_literal"
        | "default_expression"
        | "identifier"
        | "member_access_expression"
        | "this_expression"
        | "base_expression" => true,
        "binary_expression" => {
            depth == 0
                && node
                    .child_by_field_name("left")
                    .is_some_and(|l| is_simple_cs_rhs(l, bytes, false, depth + 1))
                && node
                    .child_by_field_name("right")
                    .is_some_and(|r| is_simple_cs_rhs(r, bytes, false, depth + 1))
        }
        "invocation_expression"
        | "object_creation_expression"
        | "implicit_object_creation_expression" => {
            allow_call
                && node.start_position().row == node.end_position().row
                && !compact_ws(node_text(node, bytes)).contains('{')
        }
        _ => false,
    }
}

pub(super) fn record_ts_set(
    facts: &mut BodySummaryFacts,
    node: Node<'_>,
    bytes: &[u8],
    in_guard: bool,
) {
    let line = node.start_position().row + 1;
    match node.kind() {
        "assignment_expression" | "augmented_assignment_expression" => {
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return;
            };
            let u = unwrap_ts_expr(left);
            let is_field = match u.kind() {
                "member_expression" => true,
                "identifier" => false,
                _ => return,
            };
            if is_simple_ts_rhs(right, bytes, is_field, 0) {
                let op = extract_assign_op(node, bytes, left, right);
                push_set_entry(
                    facts,
                    line,
                    node_text(u, bytes),
                    &format!(" {op} "),
                    node_text(right, bytes),
                    is_field,
                    in_guard,
                );
            }
        }
        "variable_declarator" => {
            let Some(decl) = node.parent() else { return };
            if decl.parent().is_some_and(|p| p.kind() == "for_statement") {
                return;
            }
            let (Some(name_node), Some(val)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("value"),
            ) else {
                return;
            };
            if name_node.kind() != "identifier" {
                return;
            }
            if is_simple_ts_rhs(val, bytes, false, 0) {
                push_set_entry(
                    facts,
                    line,
                    node_text(name_node, bytes),
                    " = ",
                    node_text(val, bytes),
                    false,
                    in_guard,
                );
            }
        }
        "object" => {
            if is_inside_trivial_ts_call(node, bytes) {
                return;
            }
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.kind() != "pair" {
                    continue;
                }
                let (Some(k), Some(v)) = (
                    ch.child_by_field_name("key"),
                    ch.child_by_field_name("value"),
                ) else {
                    continue;
                };
                let key_name = if k.kind() == "string" {
                    extract_ts_string_node(k, bytes).unwrap_or_default()
                } else {
                    compact_ws(node_text(k, bytes))
                };
                if !key_name.is_empty() && is_simple_ts_rhs(v, bytes, false, 0) {
                    push_set_entry(
                        facts,
                        ch.start_position().row + 1,
                        &key_name,
                        ": ",
                        node_text(v, bytes),
                        true,
                        in_guard,
                    );
                }
            }
        }
        _ => {}
    }
}

fn is_simple_ts_rhs(node: Node<'_>, bytes: &[u8], allow_call: bool, depth: u8) -> bool {
    if depth > 2 {
        return false;
    }
    let u = unwrap_ts_expr(node);
    match u.kind() {
        "unary_expression" => u
            .child_by_field_name("argument")
            .or_else(|| first_named_child(u))
            .is_some_and(|ch| is_simple_ts_rhs(ch, bytes, false, depth + 1)),
        "number" | "string" | "true" | "false" | "null" | "undefined" | "regex"
        | "identifier" | "member_expression" | "this" | "super" => true,
        "template_string" => u.start_position().row == u.end_position().row,
        "binary_expression" => {
            depth == 0
                && u.child_by_field_name("left")
                    .is_some_and(|l| is_simple_ts_rhs(l, bytes, false, depth + 1))
                && u.child_by_field_name("right")
                    .is_some_and(|r| is_simple_ts_rhs(r, bytes, false, depth + 1))
        }
        "call_expression" | "new_expression" => {
            allow_call
                && u.start_position().row == u.end_position().row
                && !compact_ws(node_text(u, bytes)).contains('{')
        }
        _ => false,
    }
}

fn is_inside_trivial_ts_call(obj_node: Node<'_>, bytes: &[u8]) -> bool {
    let Some(args) = obj_node.parent().filter(|p| p.kind() == "arguments") else {
        return false;
    };
    let Some(call) = args.parent().filter(|p| p.kind() == "call_expression") else {
        return false;
    };
    let Some(func) = call.child_by_field_name("function") else {
        return false;
    };
    let ftxt = compact_ws(node_text(unwrap_ts_expr(func), bytes));
    let tail = ftxt.rsplit('.').next().unwrap_or(&ftxt);
    is_trivial_call(&ftxt, tail)
}
