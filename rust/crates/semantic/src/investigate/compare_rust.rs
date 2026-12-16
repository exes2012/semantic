use std::collections::{BTreeMap, HashMap};

use tree_sitter::Node;

use super::compare::{record_key_usage, KeyUsage};
use super::normalize::{compact_ws, is_identifier_like_literal};
use super::resolve::{
    extract_pattern_idents, extract_rust_string_or_ref, first_named_child, node_text,
};

const RUST_KEY_METHODS: &[&str] = &[
    "get",
    "get_mut",
    "contains_key",
    "remove",
    "insert",
    "index",
    "get_key_value",
];
const RUST_CHAIN_VALUE_METHODS: &[&str] = &["get", "get_mut", "get_key_value", "remove"];
const RUST_CHAIN_UNWRAP_METHODS: &[&str] = &[
    "as_ref",
    "as_mut",
    "as_object",
    "as_array",
    "unwrap",
    "unwrap_or",
    "unwrap_or_default",
    "expect",
    "ok",
    "clone",
    "to_owned",
];
const RUST_CHAIN_ADAPTOR_METHODS: &[&str] =
    &["and_then", "map", "or_else", "unwrap_or_else", "ok_or_else"];

pub(super) fn extract_rust_fn_profile(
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
                "self_parameter" => {
                    let ty = compact_ws(node_text(ch, bytes));
                    params.insert("self".to_string(), ty);
                }
                "parameter" => {
                    let raw_pat = ch
                        .child_by_field_name("pattern")
                        .map(|n| compact_ws(node_text(n, bytes)))
                        .unwrap_or_default();
                    let name = raw_pat
                        .strip_prefix("mut ")
                        .unwrap_or(&raw_pat)
                        .trim()
                        .to_string();
                    let ty = ch
                        .child_by_field_name("type")
                        .map(|n| compact_ws(node_text(n, bytes)))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "yes".to_string());
                    if !name.is_empty() {
                        params.insert(name, ty);
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(body) = fn_node.child_by_field_name("body") {
        let mut aliases: HashMap<String, Vec<String>> = HashMap::new();
        walk_rust_body(body, bytes, &mut aliases, keys, early_exits, false);
    }
}

fn walk_rust_body(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &mut HashMap<String, Vec<String>>,
    keys: &mut BTreeMap<String, KeyUsage>,
    early_exits: &mut usize,
    in_nested_scope: bool,
) {
    match node.kind() {
        "function_item" => return,
        "closure_expression" => {
            if let Some(body) = node.child_by_field_name("body") {
                let mut child_aliases = aliases.clone();
                walk_rust_body(body, bytes, &mut child_aliases, keys, early_exits, true);
            }
            return;
        }
        "async_block" => {
            let mut child_aliases = aliases.clone();
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                walk_rust_body(ch, bytes, &mut child_aliases, keys, early_exits, true);
            }
            return;
        }
        "block" => {
            let mut scoped = aliases.clone();
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                walk_rust_body(ch, bytes, &mut scoped, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "return_expression" | "try_expression" => {
            if !in_nested_scope {
                *early_exits += 1;
            }
        }
        "let_declaration" => {
            if let Some(val) = node.child_by_field_name("value") {
                walk_rust_body(val, bytes, aliases, keys, early_exits, in_nested_scope);
                let chain = resolve_rust_chain(val, bytes, aliases);
                if !chain.is_empty() {
                    if let Some(pat) = node.child_by_field_name("pattern") {
                        for ident in extract_pattern_idents(pat, bytes) {
                            aliases.insert(ident, chain.clone());
                        }
                    }
                }
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                walk_rust_body(alt, bytes, aliases, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "if_expression" => {
            let mut then_aliases = aliases.clone();
            if let Some(cond) = node.child_by_field_name("condition") {
                walk_rust_if_cond(
                    cond,
                    bytes,
                    &mut then_aliases,
                    keys,
                    early_exits,
                    in_nested_scope,
                );
            }
            if let Some(cons) = node.child_by_field_name("consequence") {
                walk_rust_body(
                    cons,
                    bytes,
                    &mut then_aliases,
                    keys,
                    early_exits,
                    in_nested_scope,
                );
            }
            if let Some(alt) = node.child_by_field_name("alternative") {
                let mut alt_aliases = aliases.clone();
                walk_rust_body(
                    alt,
                    bytes,
                    &mut alt_aliases,
                    keys,
                    early_exits,
                    in_nested_scope,
                );
            }
            return;
        }
        "match_expression" => {
            let mut subj_chain = Vec::new();
            if let Some(val) = node.child_by_field_name("value") {
                walk_rust_body(val, bytes, aliases, keys, early_exits, in_nested_scope);
                subj_chain = resolve_rust_chain(val, bytes, aliases);
            }
            if let Some(body) = node.child_by_field_name("body") {
                let mut cursor = body.walk();
                for arm in body.children(&mut cursor) {
                    if arm.kind() != "match_arm" {
                        continue;
                    }
                    let mut arm_aliases = aliases.clone();
                    if !subj_chain.is_empty() {
                        if let Some(pat) = arm.child_by_field_name("pattern") {
                            for ident in extract_pattern_idents(pat, bytes) {
                                arm_aliases.insert(ident, subj_chain.clone());
                            }
                        }
                    }
                    if let Some(val) = arm.child_by_field_name("value") {
                        walk_rust_body(
                            val,
                            bytes,
                            &mut arm_aliases,
                            keys,
                            early_exits,
                            in_nested_scope,
                        );
                    }
                }
            }
            return;
        }
        "index_expression" => {
            let mut named = Vec::new();
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                named.push(ch);
            }
            if let Some((idx_node, base_slice)) = named.split_last() {
                if let Some(key) = extract_rust_string_or_ref(*idx_node, bytes) {
                    if is_identifier_like_literal(&key) {
                        let chain = base_slice
                            .first()
                            .map(|b| resolve_rust_chain(*b, bytes, aliases))
                            .unwrap_or_default();
                        record_key_usage(keys, key, &chain, idx_node.start_position().row + 1);
                    }
                }
                for &b in base_slice {
                    walk_rust_body(b, bytes, aliases, keys, early_exits, in_nested_scope);
                }
                walk_rust_body(*idx_node, bytes, aliases, keys, early_exits, in_nested_scope);
            }
            return;
        }
        "call_expression" => {
            if let Some(func) = node.child_by_field_name("function") {
                let inner = if func.kind() == "generic_function" {
                    func.child_by_field_name("function").unwrap_or(func)
                } else {
                    func
                };
                if inner.kind() == "field_expression" {
                    let method_name = inner
                        .child_by_field_name("field")
                        .map(|n| compact_ws(node_text(n, bytes)))
                        .unwrap_or_default();
                    let recv = inner.child_by_field_name("value");

                    if let Some(r) = recv {
                        walk_rust_body(r, bytes, aliases, keys, early_exits, in_nested_scope);
                    }

                    let recv_chain = recv
                        .map(|r| resolve_rust_chain(r, bytes, aliases))
                        .unwrap_or_default();

                    if RUST_KEY_METHODS.contains(&method_name.as_str()) {
                        if let Some(args) = node.child_by_field_name("arguments") {
                            if let Some(first_arg) = first_named_child(args) {
                                if let Some(key) = extract_rust_string_or_ref(first_arg, bytes) {
                                    if is_identifier_like_literal(&key) {
                                        record_key_usage(
                                            keys,
                                            key,
                                            &recv_chain,
                                            first_arg.start_position().row + 1,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    if let Some(args) = node.child_by_field_name("arguments") {
                        let is_adaptor = RUST_CHAIN_ADAPTOR_METHODS.contains(&method_name.as_str());
                        let mut ac = args.walk();
                        for arg in args.named_children(&mut ac) {
                            if is_adaptor
                                && arg.kind() == "closure_expression"
                                && !recv_chain.is_empty()
                            {
                                let mut cl_aliases = aliases.clone();
                                if let Some(cparams) = arg.child_by_field_name("parameters") {
                                    for ident in extract_pattern_idents(cparams, bytes) {
                                        cl_aliases.insert(ident, recv_chain.clone());
                                    }
                                }
                                if let Some(cbody) = arg.child_by_field_name("body") {
                                    walk_rust_body(
                                        cbody,
                                        bytes,
                                        &mut cl_aliases,
                                        keys,
                                        early_exits,
                                        true,
                                    );
                                }
                            } else {
                                walk_rust_body(
                                    arg,
                                    bytes,
                                    aliases,
                                    keys,
                                    early_exits,
                                    in_nested_scope,
                                );
                            }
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
        walk_rust_body(ch, bytes, aliases, keys, early_exits, in_nested_scope);
    }
}

fn walk_rust_if_cond(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &mut HashMap<String, Vec<String>>,
    keys: &mut BTreeMap<String, KeyUsage>,
    early_exits: &mut usize,
    in_nested_scope: bool,
) {
    match node.kind() {
        "let_condition" => {
            if let Some(val) = node.child_by_field_name("value") {
                walk_rust_body(val, bytes, aliases, keys, early_exits, in_nested_scope);
                let chain = resolve_rust_chain(val, bytes, aliases);
                if !chain.is_empty() {
                    if let Some(pat) = node.child_by_field_name("pattern") {
                        for ident in extract_pattern_idents(pat, bytes) {
                            aliases.insert(ident, chain.clone());
                        }
                    }
                }
            }
        }
        "let_chain" => {
            let mut cursor = node.walk();
            for ch in node.children(&mut cursor) {
                walk_rust_if_cond(ch, bytes, aliases, keys, early_exits, in_nested_scope);
            }
        }
        _ => walk_rust_body(node, bytes, aliases, keys, early_exits, in_nested_scope),
    }
}

fn resolve_rust_chain(
    node: Node<'_>,
    bytes: &[u8],
    aliases: &HashMap<String, Vec<String>>,
) -> Vec<String> {
    match node.kind() {
        "parenthesized_expression" | "try_expression" | "await_expression" => {
            first_named_child(node)
                .map(|ch| resolve_rust_chain(ch, bytes, aliases))
                .unwrap_or_default()
        }
        "reference_expression" | "unary_expression" => node
            .child_by_field_name("value")
            .or_else(|| node.child_by_field_name("argument"))
            .map(|inner| resolve_rust_chain(inner, bytes, aliases))
            .unwrap_or_default(),
        "identifier" => {
            let name = compact_ws(node_text(node, bytes));
            aliases.get(&name).cloned().unwrap_or_default()
        }
        "field_expression" => {
            let mut chain = node
                .child_by_field_name("value")
                .map(|v| resolve_rust_chain(v, bytes, aliases))
                .unwrap_or_default();
            if let Some(f) = node.child_by_field_name("field") {
                let fname = compact_ws(node_text(f, bytes));
                if !fname.is_empty() {
                    chain.push(fname);
                }
            }
            chain
        }
        "index_expression" => {
            let mut named = Vec::new();
            let mut cursor = node.walk();
            for ch in node.named_children(&mut cursor) {
                named.push(ch);
            }
            if let Some((idx, base)) = named.split_last() {
                let mut chain = base
                    .first()
                    .map(|b| resolve_rust_chain(*b, bytes, aliases))
                    .unwrap_or_default();
                if let Some(k) = extract_rust_string_or_ref(*idx, bytes) {
                    if is_identifier_like_literal(&k) {
                        chain.push(k);
                    }
                }
                return chain;
            }
            Vec::new()
        }
        "call_expression" => {
            let Some(func) = node.child_by_field_name("function") else {
                return Vec::new();
            };
            let inner = if func.kind() == "generic_function" {
                func.child_by_field_name("function").unwrap_or(func)
            } else {
                func
            };
            if inner.kind() != "field_expression" {
                return Vec::new();
            }
            let method = inner
                .child_by_field_name("field")
                .map(|n| compact_ws(node_text(n, bytes)))
                .unwrap_or_default();
            let mut recv_chain = inner
                .child_by_field_name("value")
                .map(|v| resolve_rust_chain(v, bytes, aliases))
                .unwrap_or_default();

            if RUST_CHAIN_VALUE_METHODS.contains(&method.as_str()) {
                if let Some(args) = node.child_by_field_name("arguments") {
                    if let Some(first_arg) = first_named_child(args) {
                        if let Some(k) = extract_rust_string_or_ref(first_arg, bytes) {
                            if is_identifier_like_literal(&k) {
                                recv_chain.push(k);
                                return recv_chain;
                            }
                        }
                    }
                }
            }
            if RUST_CHAIN_UNWRAP_METHODS.contains(&method.as_str()) {
                return recv_chain;
            }
            if matches!(method.as_str(), "and_then" | "map") {
                if let Some(args) = node.child_by_field_name("arguments") {
                    if let Some(cl) = first_named_child(args) {
                        if cl.kind() == "closure_expression" {
                            let mut cl_aliases = aliases.clone();
                            if !recv_chain.is_empty() {
                                if let Some(cp) = cl.child_by_field_name("parameters") {
                                    for ident in extract_pattern_idents(cp, bytes) {
                                        cl_aliases.insert(ident, recv_chain.clone());
                                    }
                                }
                            }
                            if let Some(cb) = cl.child_by_field_name("body") {
                                let inner_chain = resolve_rust_chain(cb, bytes, &cl_aliases);
                                if !inner_chain.is_empty() {
                                    return inner_chain;
                                }
                            }
                        }
                    }
                }
                return recv_chain;
            }
            if method == "or_else" {
                return recv_chain;
            }
            Vec::new()
        }
        _ => Vec::new(),
    }
}
