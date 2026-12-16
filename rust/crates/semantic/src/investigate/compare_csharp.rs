use std::collections::{BTreeMap, HashMap};

use tree_sitter::Node;

use super::compare::{record_key_usage, KeyUsage};
use super::normalize::{compact_ws, is_identifier_like_literal};
use super::resolve::{
    extract_cs_simple_ident, extract_csharp_arg_string, extract_pattern_idents,
    find_named_child_kind, first_named_child, node_text,
};

const CS_KEY_METHODS: &[&str] = &[
    "TryGetValue",
    "ContainsKey",
    "GetValueOrDefault",
    "Remove",
    "Add",
    "TryAdd",
];
const CS_CHAIN_VALUE_METHODS: &[&str] = &["TryGetValue", "GetValueOrDefault", "Remove"];
const CS_CHAIN_ADAPTOR_METHODS: &[&str] = &["Select", "Where"];

pub(super) fn extract_csharp_fn_profile(
    fn_node: Node<'_>,
    bytes: &[u8],
    params: &mut BTreeMap<String, String>,
    keys: &mut BTreeMap<String, KeyUsage>,
    early_exits: &mut usize,
) {
    if let Some(plist) = fn_node.child_by_field_name("parameters") {
        let mut cursor = plist.walk();
        for ch in plist.children(&mut cursor) {
            if ch.kind() == "parameter" {
                let name = ch
                    .child_by_field_name("name")
                    .map(|n| compact_ws(node_text(n, bytes)))
                    .unwrap_or_default();
                let ty = ch
                    .child_by_field_name("type")
                    .map(|n| compact_ws(node_text(n, bytes)))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "yes".to_string());
                if !name.is_empty() {
                    params.insert(name, ty);
                }
            }
        }
    }

    if let Some(body) = fn_node.child_by_field_name("body") {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        walk_csharp_body(body, bytes, &mut aliases, keys, early_exits, false);
    }
}

fn walk_csharp_body(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &mut HashMap<String, Vec<String>>,
    keys: &mut BTreeMap<String, KeyUsage>,
    early_exits: &mut usize,
    in_nested_scope: bool,
) {
    match node.kind() {
        "local_function_statement" => return,
        "lambda_expression" | "anonymous_method_expression" => {
            let mut child_aliases = aliases.clone();
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                walk_csharp_body(ch, bytes, &mut child_aliases, keys, early_exits, true);
            }
            return;
        }
        "block" => {
            let mut scoped = aliases.clone();
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                walk_csharp_body(ch, bytes, &mut scoped, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "return_statement" => {
            if !in_nested_scope {
                *early_exits += 1;
            }
        }
        "variable_declarator" => {
            let name = node
                .child_by_field_name("name")
                .map(|n| compact_ws(node_text(n, bytes)))
                .unwrap_or_default();
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                if ch.kind() == "equals_value_clause" {
                    walk_csharp_body(ch, bytes, aliases, keys, early_exits, in_nested_scope);
                    if !name.is_empty() {
                        if let Some(rhs) = first_named_child(ch) {
                            let chain = resolve_csharp_chain(rhs, bytes, aliases);
                            if !chain.is_empty() {
                                aliases.insert(name.clone(), chain);
                            }
                        }
                    }
                }
            }
            return;
        }
        "element_access_expression" => {
            if let Some(expr) = node.child_by_field_name("expression") {
                walk_csharp_body(expr, bytes, aliases, keys, early_exits, in_nested_scope);
                let chain = resolve_csharp_chain(expr, bytes, aliases);
                if let Some(sub) = node.child_by_field_name("subscript") {
                    if let Some(first_arg) = find_named_child_kind(sub, "argument") {
                        if let Some(key) = extract_csharp_arg_string(first_arg, bytes) {
                            if is_identifier_like_literal(&key) {
                                record_key_usage(
                                    keys,
                                    key,
                                    &chain,
                                    first_arg.start_position().row + 1,
                                );
                            }
                        }
                    }
                }
            }
            if let Some(sub) = node.child_by_field_name("subscript") {
                walk_csharp_body(sub, bytes, aliases, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "invocation_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                if func.kind() == "member_access_expression" {
                    let method = func
                        .child_by_field_name("name")
                        .map(|n| extract_cs_simple_ident(n, bytes))
                        .unwrap_or_default();
                    let recv = func.child_by_field_name("expression");
                    if let Some(r) = recv {
                        walk_csharp_body(r, bytes, aliases, keys, early_exits, in_nested_scope);
                    }
                    let recv_chain = recv
                        .map(|r| resolve_csharp_chain(r, bytes, aliases))
                        .unwrap_or_default();

                    if CS_KEY_METHODS.contains(&method.as_str()) {
                        if let Some(args) = node.child_by_field_name("arguments") {
                            let mut ac = args.walk();
                            let named_args: Vec<Node<'_>> = args
                                .named_children(&mut ac)
                                .filter(|c| c.kind() == "argument")
                                .collect();
                            if let Some(&first_arg) = named_args.first() {
                                if let Some(key) = extract_csharp_arg_string(first_arg, bytes) {
                                    if is_identifier_like_literal(&key) {
                                        record_key_usage(
                                            keys,
                                            key.clone(),
                                            &recv_chain,
                                            first_arg.start_position().row + 1,
                                        );
                                        if method == "TryGetValue" {
                                            if let Some(&second) = named_args.get(1) {
                                                let mut next_chain = recv_chain.clone();
                                                next_chain.push(key);
                                                for out_ident in extract_cs_out_idents(second, bytes)
                                                {
                                                    aliases.insert(out_ident, next_chain.clone());
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if let Some(args) = node.child_by_field_name("arguments") {
                        let is_adaptor = CS_CHAIN_ADAPTOR_METHODS.contains(&method.as_str());
                        let mut ac = args.walk();
                        for arg in args.named_children(&mut ac) {
                            if is_adaptor && !recv_chain.is_empty() {
                                if let Some(lam) = find_named_child_kind(arg, "lambda_expression") {
                                    let mut cl_aliases = aliases.clone();
                                    if let Some(p) = lam.child_by_field_name("parameters") {
                                        for ident in extract_pattern_idents(p, bytes) {
                                            cl_aliases.insert(ident, recv_chain.clone());
                                        }
                                    }
                                    if let Some(b) = lam.child_by_field_name("body") {
                                        walk_csharp_body(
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
                            }
                            walk_csharp_body(arg, bytes, aliases, keys, early_exits, in_nested_scope);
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
        walk_csharp_body(ch, bytes, aliases, keys, early_exits, in_nested_scope);
    }
}

fn resolve_csharp_chain(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    match node.kind() {
        "parenthesized_expression" | "await_expression" | "cast_expression" => {
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                if ch.kind() != "type" {
                    return resolve_csharp_chain(ch, bytes, aliases);
                }
            }
            Vec::new()
        }
        "identifier" => {
            let name = compact_ws(node_text(node, bytes));
            aliases.get(&name).cloned().unwrap_or_default()
        }
        "member_access_expression" => {
            let mut chain = node
                .child_by_field_name("expression")
                .map(|e| resolve_csharp_chain(e, bytes, aliases))
                .unwrap_or_default();
            if let Some(n) = node.child_by_field_name("name") {
                let fname = extract_cs_simple_ident(n, bytes);
                if !fname.is_empty() {
                    chain.push(fname);
                }
            }
            chain
        }
        "element_access_expression" => {
            let mut chain = node
                .child_by_field_name("expression")
                .map(|e| resolve_csharp_chain(e, bytes, aliases))
                .unwrap_or_default();
            if let Some(sub) = node.child_by_field_name("subscript") {
                if let Some(arg) = find_named_child_kind(sub, "argument") {
                    if let Some(k) = extract_csharp_arg_string(arg, bytes) {
                        if is_identifier_like_literal(&k) {
                            chain.push(k);
                        }
                    }
                }
            }
            chain
        }
        "invocation_expression" => {
            let Some(func) = node.child_by_field_name("function") else {
                return Vec::new();
            };
            if func.kind() != "member_access_expression" {
                return Vec::new();
            }
            let method = func
                .child_by_field_name("name")
                .map(|n| extract_cs_simple_ident(n, bytes))
                .unwrap_or_default();
            let mut chain = func
                .child_by_field_name("expression")
                .map(|e| resolve_csharp_chain(e, bytes, aliases))
                .unwrap_or_default();
            if CS_CHAIN_VALUE_METHODS.contains(&method.as_str()) {
                if let Some(args) = node.child_by_field_name("arguments") {
                    if let Some(arg) = find_named_child_kind(args, "argument") {
                        if let Some(k) = extract_csharp_arg_string(arg, bytes) {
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

fn extract_cs_out_idents(arg_node: Node<'_>, bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![arg_node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "declaration_expression" {
            if let Some(n) = cur.child_by_field_name("name") {
                let s = compact_ws(node_text(n, bytes));
                if !s.is_empty() {
                    out.push(s);
                }
            }
        }
        let mut c = cur.walk();
        for ch in cur.children(&mut c) {
            stack.push(ch);
        }
    }
    out
}
