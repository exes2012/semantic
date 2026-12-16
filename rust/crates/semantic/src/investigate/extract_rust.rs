use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser};

use super::model::{DefKind, ExitCounts, LocalDef, LocalImplTrait, LocalOcc, OccKind, ReceiverHint};
use super::normalize::compact_ws;
use super::resolve::{
    clip_chars, extract_pattern_idents, extract_syntactic_type_name, finish_receiver_hint,
};

#[derive(Clone, Copy)]
pub(super) enum ContainerKind<'a> {
    Impl(&'a str),
    Trait(&'a str),
}

impl<'a> ContainerKind<'a> {
    fn name(self) -> &'a str {
        match self {
            Self::Impl(n) | Self::Trait(n) => n,
        }
    }

    pub(super) fn impl_type(self) -> Option<&'a str> {
        match self {
            Self::Impl(n) => Some(n),
            Self::Trait(_) => None,
        }
    }
}

pub(super) struct RustExtractor<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) defs: Vec<LocalDef>,
    pub(super) occs: Vec<LocalOcc>,
    pub(super) impl_traits: Vec<LocalImplTrait>,
    pub(super) seen_type_uses: HashSet<(usize, usize, String, Option<String>)>,
    pub(super) local_types: HashMap<String, String>,
    pub(super) nested_scope_depth: usize,
}

/// Extracts Rust definitions, occurrences, and trait impls using `tree-sitter-rust`.
/// Returns `(defs, occs, impl_traits, had_parse_error)`.
pub(super) fn extract_rust_file_full(
    file: &str,
    source: &str,
) -> (Vec<LocalDef>, Vec<LocalOcc>, Vec<LocalImplTrait>, bool) {
    let mut parser = Parser::new();
    if let Err(err) = parser.set_language(&tree_sitter_rust::LANGUAGE.into()) {
        eprintln!("[investigate] tree-sitter-rust init failed for '{file}': {err}");
        return (Vec::new(), Vec::new(), Vec::new(), true);
    }
    let Some(tree) = parser.parse(source, None) else {
        eprintln!("[investigate] tree-sitter-rust parse returned None for '{file}'");
        return (Vec::new(), Vec::new(), Vec::new(), true);
    };

    let root = tree.root_node();
    let had_error = root.has_error();
    let mut ext = RustExtractor {
        bytes: source.as_bytes(),
        defs: Vec::new(),
        occs: Vec::new(),
        impl_traits: Vec::new(),
        seen_type_uses: HashSet::new(),
        local_types: HashMap::new(),
        nested_scope_depth: 0,
    };
    let mut mod_stack = Vec::new();
    ext.collect_items(root, &mut mod_stack, None, false);
    (ext.defs, ext.occs, ext.impl_traits, had_error)
}

/// Extracts Rust definitions and function-body occurrences using `tree-sitter-rust`.
/// Returns `(defs, occs, had_parse_error)`.
#[cfg(test)]
pub(super) fn extract_rust_file(file: &str, source: &str) -> (Vec<LocalDef>, Vec<LocalOcc>, bool) {
    let (defs, occs, _, had_error) = extract_rust_file_full(file, source);
    (defs, occs, had_error)
}

impl<'a> RustExtractor<'a> {
    pub(super) fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.bytes).unwrap_or("")
    }

    pub(super) fn field_text(&self, node: Node<'_>, field: &str) -> Option<String> {
        let child = node.child_by_field_name(field)?;
        let txt = compact_ws(self.node_text(child));
        (!txt.is_empty()).then_some(txt)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_def(
        &mut self,
        kind: DefKind,
        name: String,
        qualified: String,
        container: Option<String>,
        node: Node<'_>,
        decl_type: Option<String>,
        attrs: Vec<String>,
        test: bool,
    ) -> usize {
        let idx = self.defs.len();
        let is_pub = has_rust_pub(node, &attrs);
        self.defs.push(LocalDef {
            kind,
            name,
            qualified,
            container,
            line: node.start_position().row + 1,
            end_line: node.end_position().row + 1,
            decl_type,
            value: None,
            attrs,
            exits: ExitCounts::default(),
            test,
            is_pub,
        });
        idx
    }

    fn collect_items(
        &mut self,
        container_node: Node<'_>,
        mod_stack: &mut Vec<String>,
        container: Option<ContainerKind<'_>>,
        in_test: bool,
    ) {
        let mut cursor = container_node.walk();
        let mut pending_attrs: Vec<String> = Vec::new();

        for child in container_node.children(&mut cursor) {
            match child.kind() {
                "inner_attribute_item" => {
                    pending_attrs.clear();
                    continue;
                }
                "attribute_item" => {
                    pending_attrs.push(compact_ws(self.node_text(child)));
                    continue;
                }
                "line_comment" | "block_comment" => {
                    let txt = self.node_text(child);
                    if txt.starts_with("//!") || txt.starts_with("/*!") {
                        pending_attrs.clear();
                    }
                    continue;
                }
                _ => {}
            }

            let attrs = std::mem::take(&mut pending_attrs);
            let item_test = in_test || has_cfg_test_attr(&attrs);

            match child.kind() {
                "mod_item" => {
                    if let (Some(name), Some(body)) =
                        (self.field_text(child, "name"), child.child_by_field_name("body"))
                    {
                        mod_stack.push(name);
                        self.collect_items(body, mod_stack, None, item_test);
                        mod_stack.pop();
                    }
                }
                "foreign_mod_item" => {
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_items(body, mod_stack, None, item_test);
                    }
                }
                "struct_item" | "union_item" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let kind = if child.kind() == "struct_item" {
                        DefKind::Struct
                    } else {
                        DefKind::Union
                    };
                    let qualified = qualify_mod(mod_stack, &name);
                    self.push_def(kind, name.clone(), qualified, None, child, None, attrs, item_test);
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_struct_fields(body, &name, item_test);
                    }
                }
                "enum_item" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let qualified = qualify_mod(mod_stack, &name);
                    self.push_def(
                        DefKind::Enum,
                        name.clone(),
                        qualified,
                        None,
                        child,
                        None,
                        attrs,
                        item_test,
                    );
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_enum_variants(body, &name, item_test);
                    }
                }
                "trait_item" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let qualified = qualify_mod(mod_stack, &name);
                    self.push_def(
                        DefKind::Trait,
                        name.clone(),
                        qualified,
                        None,
                        child,
                        None,
                        attrs,
                        item_test,
                    );
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_items(
                            body,
                            mod_stack,
                            Some(ContainerKind::Trait(&name)),
                            item_test,
                        );
                    }
                }
                "impl_item" => {
                    let impl_ty = child
                        .child_by_field_name("type")
                        .and_then(|n| self.extract_impl_type_name(n))
                        .unwrap_or_else(|| "<impl>".to_string());
                    if let Some(tr_node) = child.child_by_field_name("trait") {
                        if let Some(trait_name) = self.extract_impl_type_name(tr_node) {
                            self.impl_traits.push(LocalImplTrait {
                                target_type: impl_ty.clone(),
                                trait_name,
                                line: child.start_position().row + 1,
                                test: item_test,
                            });
                        }
                    }
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_items(
                            body,
                            mod_stack,
                            Some(ContainerKind::Impl(&impl_ty)),
                            item_test,
                        );
                    }
                }
                "function_item" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let fn_test = item_test || has_unit_test_attr(&attrs);
                    let (kind, c_name, qualified) = match container {
                        Some(ck) => {
                            let cn = ck.name().to_string();
                            let q = format!("{cn}::{name}");
                            (DefKind::Method, Some(cn), q)
                        }
                        None => (DefKind::Fn, None, qualify_mod(mod_stack, &name)),
                    };
                    let def_idx = self.push_def(
                        kind,
                        name,
                        qualified,
                        c_name,
                        child,
                        None,
                        attrs,
                        fn_test,
                    );
                    if let Some(body) = child.child_by_field_name("body") {
                        let impl_ty = container.and_then(ContainerKind::impl_type);
                        let saved_locals = std::mem::take(&mut self.local_types);
                        let saved_depth = self.nested_scope_depth;
                        self.nested_scope_depth = 0;
                        if let Some(it) = impl_ty {
                            self.local_types.insert("self".to_string(), it.to_string());
                        }
                        if let Some(params) = child.child_by_field_name("parameters") {
                            self.bind_rust_params(params, impl_ty);
                        }
                        self.visit_body_node(body, def_idx, impl_ty, fn_test, false, false);
                        self.nested_scope_depth = saved_depth;
                        self.local_types = saved_locals;
                    }
                }
                "function_signature_item" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let (c_name, qualified) = container_qual(container, mod_stack, &name);
                    self.push_def(
                        DefKind::Method,
                        name,
                        qualified,
                        c_name,
                        child,
                        None,
                        attrs,
                        item_test,
                    );
                }
                "const_item" | "static_item" | "type_item" | "associated_type" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let kind = match child.kind() {
                        "const_item" => DefKind::Const,
                        "static_item" => DefKind::Static,
                        _ => DefKind::TypeAlias,
                    };
                    let decl_type = self.field_text(child, "type");
                    let value = if matches!(kind, DefKind::Const | DefKind::Static) {
                        self.field_text(child, "value").map(|s| clip_chars(&s, 120))
                    } else {
                        None
                    };
                    let (c_name, qualified) = container_qual(container, mod_stack, &name);
                    let idx = self.push_def(
                        kind,
                        name,
                        qualified,
                        c_name,
                        child,
                        decl_type,
                        attrs,
                        item_test,
                    );
                    self.defs[idx].value = value;
                }
                "macro_definition" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let qualified = qualify_mod(mod_stack, &name);
                    self.push_def(
                        DefKind::Macro,
                        name,
                        qualified,
                        None,
                        child,
                        None,
                        attrs,
                        item_test,
                    );
                }
                _ => {}
            }
        }
    }

    fn collect_struct_fields(&mut self, body: Node<'_>, struct_name: &str, in_test: bool) {
        let mut cursor = body.walk();
        let mut pending_attrs: Vec<String> = Vec::new();
        let mut tuple_idx = 0usize;

        for child in body.children(&mut cursor) {
            match child.kind() {
                "attribute_item" => {
                    pending_attrs.push(compact_ws(self.node_text(child)));
                }
                "line_comment" | "block_comment" => {}
                "field_declaration" => {
                    let attrs = std::mem::take(&mut pending_attrs);
                    if let Some(name) = self.field_text(child, "name") {
                        let decl_type = self.field_text(child, "type");
                        self.push_def(
                            DefKind::Field,
                            name.clone(),
                            format!("{struct_name}::{name}"),
                            Some(struct_name.to_string()),
                            child,
                            decl_type,
                            attrs,
                            in_test,
                        );
                    }
                }
                "ordered_field_declaration" => {
                    let attrs = std::mem::take(&mut pending_attrs);
                    let decl_type = self.field_text(child, "type");
                    let name = tuple_idx.to_string();
                    tuple_idx += 1;
                    self.push_def(
                        DefKind::Field,
                        name.clone(),
                        format!("{struct_name}::{name}"),
                        Some(struct_name.to_string()),
                        child,
                        decl_type,
                        attrs,
                        in_test,
                    );
                }
                _ => pending_attrs.clear(),
            }
        }
    }

    fn collect_enum_variants(&mut self, body: Node<'_>, enum_name: &str, in_test: bool) {
        let mut cursor = body.walk();
        let mut pending_attrs: Vec<String> = Vec::new();

        for child in body.children(&mut cursor) {
            match child.kind() {
                "attribute_item" => {
                    pending_attrs.push(compact_ws(self.node_text(child)));
                }
                "line_comment" | "block_comment" => {}
                "enum_variant" => {
                    let attrs = std::mem::take(&mut pending_attrs);
                    if let Some(name) = self.field_text(child, "name") {
                        let value = self.field_text(child, "value").map(|s| clip_chars(&s, 120));
                        let idx = self.push_def(
                            DefKind::Variant,
                            name.clone(),
                            format!("{enum_name}::{name}"),
                            Some(enum_name.to_string()),
                            child,
                            None,
                            attrs,
                            in_test,
                        );
                        self.defs[idx].value = value;
                    }
                }
                _ => pending_attrs.clear(),
            }
        }
    }

    fn extract_impl_type_name(&self, node: Node<'_>) -> Option<String> {
        let unwrapped = match node.kind() {
            "generic_type" => node.child_by_field_name("type").unwrap_or(node),
            _ => node,
        };
        match unwrapped.kind() {
            "type_identifier" => Some(compact_ws(self.node_text(unwrapped))),
            "scoped_type_identifier" => unwrapped
                .child_by_field_name("name")
                .map(|n| compact_ws(self.node_text(n))),
            _ => {
                let raw = compact_ws(self.node_text(unwrapped));
                let before_gen = raw.split('<').next().unwrap_or(&raw).trim();
                let last = before_gen.rsplit("::").next().unwrap_or(before_gen).trim();
                (!last.is_empty()).then(|| last.to_string())
            }
        }
    }

    pub(super) fn record_type_use_root(
        &mut self,
        enclosing_def: usize,
        line: usize,
        qual: &str,
        in_test: bool,
    ) {
        let last = qual.rsplit("::").next().unwrap_or(qual).trim();
        if last.is_empty()
            || matches!(last, "self" | "Self" | "super" | "crate")
            || !last.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        {
            return;
        }
        self.record_type_use(enclosing_def, line, last.to_string(), None, in_test);
    }

    pub(super) fn record_type_use(
        &mut self,
        enclosing_def: usize,
        line: usize,
        name: String,
        qualifier: Option<String>,
        in_test: bool,
    ) {
        let key = (enclosing_def, line, name.clone(), qualifier.clone());
        if !self.seen_type_uses.insert(key) {
            return;
        }
        self.occs.push(LocalOcc {
            kind: OccKind::TypeUse,
            name,
            qualifier,
            receiver_hint: None,
            key_arg: false,
            is_method_call: false,
            construct_fields: Vec::new(),
            line,
            local_enclosing_def: enclosing_def,
            test: in_test,
        });
    }
}

fn qualify_mod(mod_stack: &[String], name: &str) -> String {
    if mod_stack.is_empty() {
        name.to_string()
    } else {
        format!("{}::{name}", mod_stack.join("::"))
    }
}

fn container_qual(
    container: Option<ContainerKind<'_>>,
    mod_stack: &[String],
    name: &str,
) -> (Option<String>, String) {
    let c_name = container.map(|c| c.name().to_string());
    let qualified = match &c_name {
        Some(cn) => format!("{cn}::{name}"),
        None => qualify_mod(mod_stack, name),
    };
    (c_name, qualified)
}

fn has_rust_pub(node: Node<'_>, attrs: &[String]) -> bool {
    if attrs.iter().any(|a| a.contains("macro_export")) {
        return true;
    }
    let mut c = node.walk();
    let found = node
        .children(&mut c)
        .any(|ch| ch.kind() == "visibility_modifier");
    found
}

fn has_cfg_test_attr(attrs: &[String]) -> bool {
    attrs.iter().any(|attr| {
        let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
        compact.contains("cfg(test)")
            || compact.contains("cfg(all(test,")
            || compact.contains(",test))")
    })
}

fn has_unit_test_attr(attrs: &[String]) -> bool {
    attrs.iter().any(|attr| {
        let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
        compact == "#[test]" || compact.ends_with("::test]") || compact.contains("::test(")
    })
}

impl<'a> RustExtractor<'a> {
    pub(super) fn bind_rust_params(&mut self, params_node: Node<'_>, impl_type: Option<&str>) {
        let mut c = params_node.walk();
        for ch in params_node.children(&mut c) {
            if ch.kind() == "self_parameter" {
                if let Some(it) = impl_type {
                    self.local_types.insert("self".to_string(), it.to_string());
                }
            } else if ch.kind() == "parameter" {
                let Some(pat) = ch.child_by_field_name("pattern") else {
                    continue;
                };
                if let Some(ident) = extract_rust_simple_ident(pat, self.bytes) {
                    if let Some(ty) = ch.child_by_field_name("type").and_then(|t| {
                        extract_syntactic_type_name(&compact_ws(self.node_text(t)), impl_type)
                    }) {
                        self.local_types.insert(ident, ty);
                    } else {
                        self.local_types.remove(&ident);
                    }
                }
            } else if ch.kind() == "identifier" {
                let ident = compact_ws(self.node_text(ch));
                self.local_types.remove(&ident);
            }
        }
    }

    pub(super) fn update_rust_let_binding(
        &mut self,
        let_node: Node<'_>,
        impl_type: Option<&str>,
    ) {
        let Some(pat) = let_node.child_by_field_name("pattern") else {
            return;
        };
        let Some(ident) = extract_rust_simple_ident(pat, self.bytes) else {
            for shadowed in extract_pattern_idents(pat, self.bytes) {
                self.local_types.remove(&shadowed);
            }
            return;
        };
        if let Some(ty) = let_node.child_by_field_name("type").and_then(|t| {
            extract_syntactic_type_name(&compact_ws(self.node_text(t)), impl_type)
        }) {
            self.local_types.insert(ident, ty);
            return;
        }
        if let Some(val) = let_node.child_by_field_name("value") {
            let unwrapped = unwrap_rust_receiver_wrappers(val);
            if unwrapped.kind() == "struct_expression" {
                if let Some(n) = unwrapped.child_by_field_name("name") {
                    let (sname, _) = self.split_struct_type_node(n, impl_type);
                    if !sname.is_empty() && sname != "Self" {
                        self.local_types.insert(ident, sname);
                        return;
                    }
                }
            } else if let Some(ReceiverHint::Exact(ty)) =
                self.infer_rust_field_receiver(unwrapped, impl_type)
            {
                self.local_types.insert(ident, ty);
                return;
            }
        }
        self.local_types.remove(&ident);
    }

    pub(super) fn infer_rust_field_receiver(
        &self,
        mut expr: Node<'_>,
        impl_type: Option<&str>,
    ) -> Option<ReceiverHint> {
        let mut chain_rev = Vec::new();
        loop {
            expr = unwrap_rust_receiver_wrappers(expr);
            match expr.kind() {
                "self" => {
                    let base = impl_type?.to_string();
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "identifier" => {
                    let ident = compact_ws(self.node_text(expr));
                    let base = self.local_types.get(&ident)?.clone();
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "struct_expression" => {
                    let n = expr.child_by_field_name("name")?;
                    let (base, _) = self.split_struct_type_node(n, impl_type);
                    if base.is_empty() || base == "Self" {
                        return None;
                    }
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "field_expression" => {
                    let f = expr.child_by_field_name("field")?;
                    if f.kind() != "field_identifier" {
                        return None;
                    }
                    let fname = compact_ws(self.node_text(f));
                    if fname.is_empty() {
                        return None;
                    }
                    chain_rev.push(fname);
                    expr = expr.child_by_field_name("value")?;
                }
                _ => return None,
            }
        }
    }
}

fn unwrap_rust_receiver_wrappers(mut node: Node<'_>) -> Node<'_> {
    loop {
        match node.kind() {
            "parenthesized_expression" | "reference_expression" => {
                if let Some(inner) = node
                    .child_by_field_name("value")
                    .or_else(|| super::resolve::first_named_child(node))
                {
                    node = inner;
                } else {
                    break;
                }
            }
            "unary_expression" => {
                let mut c = node.walk();
                let is_deref = node.children(&mut c).any(|ch| ch.kind() == "*");
                if is_deref {
                    if let Some(arg) = node.child_by_field_name("argument") {
                        node = arg;
                        continue;
                    }
                }
                break;
            }
            _ => break,
        }
    }
    node
}

fn extract_rust_simple_ident(mut pat: Node<'_>, bytes: &[u8]) -> Option<String> {
    loop {
        match pat.kind() {
            "identifier" => {
                let s = compact_ws(pat.utf8_text(bytes).ok()?);
                return (!s.is_empty() && s != "_").then_some(s);
            }
            "mut_pattern" | "ref_pattern" => {
                pat = super::resolve::first_named_child(pat)?;
            }
            _ => return None,
        }
    }
}
