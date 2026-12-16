use std::collections::{BTreeMap, HashMap};

use tree_sitter::Node;

use super::compare::{record_key_usage, KeyUsage};
use super::extract_ts::{extract_ts_string_node, unwrap_ts_expr};
use super::extract_ts_body::extract_ts_pattern_idents;
use super::normalize::{compact_ws, is_identifier_like_literal};
use super::resolve::{first_named_child, node_text};

const TS_KEY_METHODS: &[&str] = &["get", "has", "set", "delete", "getAll", "hasOwnProperty"];
const TS_CHAIN_VALUE_METHODS: &[&str] = &["get"];
const TS_CHAIN_ADAPTOR_METHODS: &[&str] = &["map", "filter", "then", "flatMap", "find"];

pub(super) fn extract_ts_fn_profile(
    fn_node: Node<'_>,
    bytes: &[u8],
    params: &mut BTreeMap<String, String>,
    keys: &mut BTreeMap<String, KeyUsage>,
    early_exits: &mut usize,
) {
    if let Some(plist) = fn_node.child_by_field_name("parameters") {
        let mut cursor = plist.walk();
        for ch in plist.children(&mut cursor) {
            match ch.kind() {
                "required_parameter" | "optional_parameter" => {
                    let name = ch
                        .child_by_field_name("pattern")
                        .or_else(|| ch.child_by_field_name("name"))
                        .map(|n| compact_ws(node_text(n, bytes)))
                        .unwrap_or_default();
                    let ty = ch
                        .child_by_field_name("type")
                        .map(|n| compact_ws(node_text(n, bytes)))
                        .map(|s| s.strip_prefix(':').unwrap_or(&s).trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "yes".to_string());
                    if !name.is_empty() {
                        params.insert(name, ty);
                    }
                }
                "rest_parameter" => {
                    let name = compact_ws(node_text(ch, bytes));
                    if !name.is_empty() {
                        params.insert(name, "rest".to_string());
                    }
                }
                _ => {}
            }
        }
    } else if let Some(single) = fn_node.child_by_field_name("parameter") {
        let name = compact_ws(node_text(single, bytes));
        if !name.is_empty() {
            params.insert(name, "yes".to_string());
        }
    }

    if let Some(body) = fn_node.child_by_field_name("body") {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        walk_ts_body(body, bytes, &mut aliases, keys, early_exits, false);
    }
}

fn walk_ts_body(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &mut HashMap<String, Vec<String>>,
    keys: &mut BTreeMap<String, KeyUsage>,
    early_exits: &mut usize,
    in_nested_scope: bool,
) {
    match node.kind() {
        "function_declaration" | "generator_function_declaration" => return,
        "arrow_function" | "function_expression" | "generator_function" => {
            if let Some(body) = node.child_by_field_name("body") {
                let mut child_aliases = aliases.clone();
                walk_ts_body(body, bytes, &mut child_aliases, keys, early_exits, true);
            }
            return;
        }
        "statement_block" => {
            let mut scoped = aliases.clone();
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                walk_ts_body(ch, bytes, &mut scoped, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "return_statement" | "throw_statement" => {
            if !in_nested_scope {
                *early_exits += 1;
            }
        }
        "variable_declarator" => {
            if let Some(val) = node.child_by_field_name("value") {
                walk_ts_body(val, bytes, aliases, keys, early_exits, in_nested_scope);
                let chain = resolve_ts_chain(val, bytes, aliases);
                if !chain.is_empty() {
                    if let Some(pat) = node.child_by_field_name("name") {
                        for ident in extract_ts_pattern_idents(pat, bytes) {
                            aliases.insert(ident, chain.clone());
                        }
                    }
                }
            }
            return;
        }
        "subscript_expression" => {
            if let Some(obj) = node.child_by_field_name("object") {
                walk_ts_body(obj, bytes, aliases, keys, early_exits, in_nested_scope);
                let chain = resolve_ts_chain(obj, bytes, aliases);
                if let Some(idx) = node.child_by_field_name("index") {
                    let unwrapped_idx = unwrap_ts_expr(idx);
                    if let Some(key) = extract_ts_string_node(unwrapped_idx, bytes) {
                        if is_identifier_like_literal(&key) {
                            record_key_usage(keys, key, &chain, unwrapped_idx.start_position().row + 1);
                        }
                    }
                }
            }
            if let Some(idx) = node.child_by_field_name("index") {
                walk_ts_body(idx, bytes, aliases, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "call_expression" => {
            if let Some(func_raw) = node.child_by_field_name("function") {
                let func = unwrap_ts_expr(func_raw);
                if func.kind() == "member_expression" {
                    let method_name = func
                        .child_by_field_name("property")
                        .map(|n| compact_ws(node_text(n, bytes)))
                        .unwrap_or_default();
                    let recv = func.child_by_field_name("object");
                    if let Some(r) = recv {
                        walk_ts_body(r, bytes, aliases, keys, early_exits, in_nested_scope);
                    }
                    let recv_chain = recv
                        .map(|r| resolve_ts_chain(r, bytes, aliases))
                        .unwrap_or_default();

                    if TS_KEY_METHODS.contains(&method_name.as_str()) {
                        if let Some(args) = node.child_by_field_name("arguments") {
                            if let Some(first_arg) = first_named_child(args) {
                                let unwrapped = unwrap_ts_expr(first_arg);
                                if let Some(key) = extract_ts_string_node(unwrapped, bytes) {
                                    if is_identifier_like_literal(&key) {
                                        record_key_usage(
                                            keys,
                                            key,
                                            &recv_chain,
                                            unwrapped.start_position().row + 1,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    if let Some(args) = node.child_by_field_name("arguments") {
                        let is_adaptor = TS_CHAIN_ADAPTOR_METHODS.contains(&method_name.as_str());
                        let mut ac = args.walk();
                        for arg in args.named_children(&mut ac) {
                            let u = unwrap_ts_expr(arg);
                            if is_adaptor
                                && matches!(u.kind(), "arrow_function" | "function_expression")
                                && !recv_chain.is_empty()
                            {
                                let mut cl_aliases = aliases.clone();
                                if let Some(p) = u.child_by_field_name("parameters") {
                                    for ident in extract_ts_pattern_idents(p, bytes) {
                                        cl_aliases.insert(ident, recv_chain.clone());
                                    }
                                } else if let Some(p) = u.child_by_field_name("parameter") {
                                    let ident = compact_ws(node_text(p, bytes));
                                    if !ident.is_empty() {
                                        cl_aliases.insert(ident, recv_chain.clone());
                                    }
                                }
                                if let Some(b) = u.child_by_field_name("body") {
                                    walk_ts_body(
                                        b,
                                        bytes,
                                        &mut cl_aliases,
                                        keys,
                                        early_exits,
                                        true,
                                    );
                                    continue;
                                }
                            }
                            walk_ts_body(arg, bytes, aliases, keys, early_exits, in_nested_scope);
                        }
                    }
                    return;
                }
            }
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        walk_ts_body(ch, bytes, aliases, keys, early_exits, in_nested_scope);
    }
}

fn resolve_ts_chain(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    let unwrapped = unwrap_ts_expr(node);
    match unwrapped.kind() {
        "await_expression" => first_named_child(unwrapped)
            .map(|ch| resolve_ts_chain(ch, bytes, aliases))
            .unwrap_or_default(),
        "identifier" => {
            let name = compact_ws(node_text(unwrapped, bytes));
            aliases.get(&name).cloned().unwrap_or_default()
        }
        "member_expression" => {
            let mut chain = unwrapped
                .child_by_field_name("object")
                .map(|o| resolve_ts_chain(o, bytes, aliases))
                .unwrap_or_default();
            if let Some(p) = unwrapped.child_by_field_name("property") {
                let fname = compact_ws(node_text(p, bytes));
                if !fname.is_empty() {
                    chain.push(fname);
                }
            }
            chain
        }
        "subscript_expression" => {
            let mut chain = unwrapped
                .child_by_field_name("object")
                .map(|o| resolve_ts_chain(o, bytes, aliases))
                .unwrap_or_default();
            if let Some(idx) = unwrapped.child_by_field_name("index") {
                if let Some(k) = extract_ts_string_node(unwrap_ts_expr(idx), bytes) {
                    if is_identifier_like_literal(&k) {
                        chain.push(k);
                    }
                }
            }
            chain
        }
        "call_expression" => {
            let Some(func_raw) = unwrapped.child_by_field_name("function") else {
                return Vec::new();
            };
            let func = unwrap_ts_expr(func_raw);
            if func.kind() != "member_expression" {
                return Vec::new();
            }
            let method = func
                .child_by_field_name("property")
                .map(|p| compact_ws(node_text(p, bytes)))
                .unwrap_or_default();
            let mut chain = func
                .child_by_field_name("object")
                .map(|o| resolve_ts_chain(o, bytes, aliases))
                .unwrap_or_default();
            if TS_CHAIN_VALUE_METHODS.contains(&method.as_str()) {
                if let Some(args) = unwrapped.child_by_field_name("arguments") {
                    if let Some(first_arg) = first_named_child(args) {
                        if let Some(k) = extract_ts_string_node(unwrap_ts_expr(first_arg), bytes) {
                            if is_identifier_like_literal(&k) {
                                chain.push(k);
                                return chain;
                            }
                        }
                    }
                }
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}
