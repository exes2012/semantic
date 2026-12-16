use tree_sitter::Node;

use super::extract_rust::RustExtractor;
use super::model::{DefKind, ExitCounts, LocalDef, LocalOcc, OccKind};
use super::normalize::{
    clip_qualifier, compact_ws, is_identifier_like_literal, is_screaming_case,
};
use super::resolve::extract_pattern_idents;

const KEY_METHODS: &[&str] = &[
    "get",
    "get_mut",
    "contains_key",
    "remove",
    "insert",
    "index",
    "get_key_value",
];

impl<'a> RustExtractor<'a> {
    pub(super) fn visit_body_node(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        impl_type: Option<&str>,
        in_test: bool,
        in_pattern: bool,
        is_key_arg: bool,
    ) {
        let line = node.start_position().row + 1;
        match node.kind() {
            "function_item" => {
                if let Some(name) = self.field_text(node, "name") {
                    let nested_def = self.defs.len();
                    self.defs.push(LocalDef {
                        kind: DefKind::Fn,
                        qualified: name.clone(),
                        name,
                        container: None,
                        line,
                        end_line: node.end_position().row + 1,
                        decl_type: None,
                        value: None,
                        attrs: Vec::new(),
                        exits: ExitCounts::default(),
                        test: in_test,
                        is_pub: false,
                    });
                    if let Some(body) = node.child_by_field_name("body") {
                        let saved = std::mem::take(&mut self.local_types);
                        let saved_depth = self.nested_scope_depth;
                        self.nested_scope_depth = 0;
                        if let Some(it) = impl_type {
                            self.local_types.insert("self".to_string(), it.to_string());
                        }
                        if let Some(params) = node.child_by_field_name("parameters") {
                            self.bind_rust_params(params, impl_type);
                        }
                        self.visit_body_node(body, nested_def, impl_type, in_test, false, false);
                        self.nested_scope_depth = saved_depth;
                        self.local_types = saved;
                    }
                }
                return;
            }
            "call_expression" => {
                self.handle_call_expression(node, enclosing_def, impl_type, in_test);
                return;
            }
            "index_expression" => {
                let mut named_children = Vec::new();
                let mut c = node.walk();
                for ch in node.named_children(&mut c) {
                    named_children.push(ch);
                }
                if let Some((last, rest)) = named_children.split_last() {
                    for &obj in rest {
                        self.visit_body_node(obj, enclosing_def, impl_type, in_test, false, false);
                    }
                    let sub_is_key = is_literal_or_ref_literal(*last);
                    self.visit_body_node(*last, enclosing_def, impl_type, in_test, false, sub_is_key);
                }
                return;
            }
            "macro_invocation" => {
                if let Some(mac) = node.child_by_field_name("macro") {
                    let (raw_name, qual) = self.split_path_node(mac, impl_type);
                    self.occs.push(LocalOcc::simple(
                        OccKind::Call,
                        format!("{raw_name}!"),
                        qual,
                        line,
                        enclosing_def,
                        in_test,
                    ));
                }
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "token_tree" {
                        self.visit_token_tree_literals(ch, enclosing_def, in_test);
                    }
                }
                return;
            }
            "field_expression" => {
                if let Some(field) = node.child_by_field_name("field") {
                    if field.kind() == "field_identifier" {
                        let name = compact_ws(self.node_text(field));
                        let val_node = node.child_by_field_name("value");
                        let qualifier = val_node
                            .map(|v| clip_qualifier(compact_ws(self.node_text(v)), 80));
                        let receiver_hint = val_node
                            .and_then(|v| self.infer_rust_field_receiver(v, impl_type))
                            .map(Box::new);
                        let kind = if is_rust_field_write(node) {
                            OccKind::FieldWrite
                        } else {
                            OccKind::FieldRead
                        };
                        let mut occ =
                            LocalOcc::simple(kind, name, qualifier, line, enclosing_def, in_test);
                        occ.receiver_hint = receiver_hint;
                        self.occs.push(occ);
                    }
                }
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_body_node(val, enclosing_def, impl_type, in_test, false, false);
                }
                return;
            }
            "struct_expression" => {
                let (name, qual) = match node.child_by_field_name("name") {
                    Some(n) => self.split_struct_type_node(n, impl_type),
                    None => (String::new(), None),
                };
                let mut construct_fields = Vec::new();
                if let Some(body) = node.child_by_field_name("body") {
                    self.collect_struct_expr_fields(body, &mut construct_fields);
                }
                if !name.is_empty() {
                    let mut occ = LocalOcc::simple(
                        OccKind::Construct,
                        name,
                        qual,
                        line,
                        enclosing_def,
                        in_test,
                    );
                    occ.construct_fields = construct_fields;
                    self.occs.push(occ);
                }
                if let Some(name_node) = node.child_by_field_name("name") {
                    self.visit_type_args_only(name_node, enclosing_def, impl_type, in_test);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    let mut bc = body.walk();
                    for ch in body.children(&mut bc) {
                        match ch.kind() {
                            "field_initializer" => {
                                if let Some(v) = ch.child_by_field_name("value") {
                                    self.visit_body_node(v, enclosing_def, impl_type, in_test, false, false);
                                }
                            }
                            "base_field_initializer" => {
                                self.visit_body_node(ch, enclosing_def, impl_type, in_test, false, false);
                            }
                            _ => {}
                        }
                    }
                }
                return;
            }
            "struct_pattern" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    let (name, qual) = self.split_struct_type_node(ty, impl_type);
                    let mut fields = Vec::new();
                    let mut c = node.walk();
                    for ch in node.children(&mut c) {
                        if ch.kind() == "field_pattern" {
                            if let Some(fn_node) = ch.child_by_field_name("name") {
                                fields.push(compact_ws(self.node_text(fn_node)));
                            }
                        }
                    }
                    if !name.is_empty() {
                        if let Some(ref q) = qual {
                            self.record_type_use_root(enclosing_def, line, q, in_test);
                        }
                        let mut occ = LocalOcc::simple(
                            OccKind::Pattern,
                            name,
                            qual,
                            line,
                            enclosing_def,
                            in_test,
                        );
                        occ.construct_fields = fields;
                        self.occs.push(occ);
                    }
                }
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "field_pattern" {
                        if let Some(pat) = ch.child_by_field_name("pattern") {
                            self.visit_body_node(pat, enclosing_def, impl_type, in_test, true, false);
                        }
                    }
                }
                return;
            }
            "tuple_struct_pattern" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    let (name, qual) = self.split_path_node(ty, impl_type);
                    if !name.is_empty() {
                        if let Some(ref q) = qual {
                            self.record_type_use_root(enclosing_def, line, q, in_test);
                        }
                        self.occs.push(LocalOcc::simple(
                            OccKind::Pattern,
                            name,
                            qual,
                            line,
                            enclosing_def,
                            in_test,
                        ));
                    }
                }
                let ty_id = node.child_by_field_name("type").map(|n| n.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if Some(ch.id()) != ty_id {
                        self.visit_body_node(ch, enclosing_def, impl_type, in_test, true, false);
                    }
                }
                return;
            }
            "scoped_identifier" => {
                let (name, qual) = self.split_path_node(node, impl_type);
                if !name.is_empty() {
                    if let Some(ref q) = qual {
                        self.record_type_use_root(enclosing_def, line, q, in_test);
                    }
                    if in_pattern {
                        self.occs.push(LocalOcc::simple(
                            OccKind::Pattern,
                            name,
                            qual,
                            line,
                            enclosing_def,
                            in_test,
                        ));
                    } else {
                        self.record_type_use(enclosing_def, line, name, qual, in_test);
                    }
                }
                self.visit_type_args_only(node, enclosing_def, impl_type, in_test);
                return;
            }
            "scoped_type_identifier" => {
                let (name, qual) = self.split_struct_type_node(node, impl_type);
                if !name.is_empty() && name != "Self" {
                    self.record_type_use(enclosing_def, line, name, qual, in_test);
                }
                self.visit_type_args_only(node, enclosing_def, impl_type, in_test);
                return;
            }
            "type_identifier" => {
                let name = compact_ws(self.node_text(node));
                if !name.is_empty() && name != "Self" {
                    self.record_type_use(enclosing_def, line, name, None, in_test);
                }
                return;
            }
            "identifier" => {
                if !in_pattern || is_rust_match_pattern_ident(node) {
                    let name = compact_ws(self.node_text(node));
                    if is_screaming_case(&name) {
                        self.record_type_use(enclosing_def, line, name, None, in_test);
                    }
                }
                return;
            }
            "return_expression" => {
                if self.nested_scope_depth == 0 {
                    self.defs[enclosing_def].exits.returns =
                        self.defs[enclosing_def].exits.returns.saturating_add(1);
                }
            }
            "try_expression" => {
                if self.nested_scope_depth == 0 {
                    self.defs[enclosing_def].exits.tries =
                        self.defs[enclosing_def].exits.tries.saturating_add(1);
                }
            }
            "reference_expression" | "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, in_pattern, is_key_arg);
                }
                return;
            }
            "string_literal" | "raw_string_literal" => {
                if let Some(val) = self.extract_rust_string(node) {
                    if is_identifier_like_literal(&val) {
                        let mut occ = LocalOcc::simple(
                            OccKind::Literal,
                            val,
                            None,
                            line,
                            enclosing_def,
                            in_test,
                        );
                        occ.key_arg = is_key_arg;
                        self.occs.push(occ);
                    }
                }
                return;
            }
            "match_arm" => {
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.visit_body_node(pat, enclosing_def, impl_type, in_test, true, false);
                }
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_body_node(val, enclosing_def, impl_type, in_test, false, false);
                }
                return;
            }
            "match_pattern" => {
                let cond_id = node.child_by_field_name("condition").map(|n| n.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    let is_pat = Some(ch.id()) != cond_id;
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, is_pat, false);
                }
                return;
            }
            "block" | "async_block" => {
                let saved = self.local_types.clone();
                let saved_depth = self.nested_scope_depth;
                if node.kind() == "async_block" {
                    self.nested_scope_depth += 1;
                }
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, in_pattern, false);
                }
                self.nested_scope_depth = saved_depth;
                self.local_types = saved;
                return;
            }
            "let_declaration" => {
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_body_node(val, enclosing_def, impl_type, in_test, false, false);
                }
                if let Some(ty) = node.child_by_field_name("type") {
                    self.visit_body_node(ty, enclosing_def, impl_type, in_test, false, false);
                }
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.visit_body_node(pat, enclosing_def, impl_type, in_test, true, false);
                }
                self.update_rust_let_binding(node, impl_type);
                if let Some(alt) = node.child_by_field_name("alternative") {
                    self.visit_body_node(alt, enclosing_def, impl_type, in_test, false, false);
                }
                return;
            }
            "let_condition" | "for_expression" => {
                let saved = if node.kind() == "for_expression" {
                    Some(self.local_types.clone())
                } else {
                    None
                };
                if let Some(val) = node.child_by_field_name("value") {
                    self.visit_body_node(val, enclosing_def, impl_type, in_test, false, false);
                }
                if let Some(pat) = node.child_by_field_name("pattern") {
                    self.visit_body_node(pat, enclosing_def, impl_type, in_test, true, false);
                    for ident in extract_pattern_idents(pat, self.bytes) {
                        self.local_types.remove(&ident);
                    }
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, impl_type, in_test, false, false);
                }
                if let Some(prev) = saved {
                    self.local_types = prev;
                }
                return;
            }
            "parameter" => {
                let pat_id = node.child_by_field_name("pattern").map(|n| n.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    let child_pat = Some(ch.id()) == pat_id;
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, child_pat, false);
                }
                return;
            }
            "closure_parameters" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, true, false);
                }
                return;
            }
            "closure_expression" => {
                let saved = self.local_types.clone();
                let saved_depth = self.nested_scope_depth;
                self.nested_scope_depth += 1;
                let params_id = node.child_by_field_name("parameters").map(|n| n.id());
                if let Some(params) = node.child_by_field_name("parameters") {
                    self.bind_rust_params(params, impl_type);
                }
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    let child_pat = Some(ch.id()) == params_id;
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, child_pat, false);
                }
                self.nested_scope_depth = saved_depth;
                self.local_types = saved;
                return;
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            self.visit_body_node(ch, enclosing_def, impl_type, in_test, in_pattern, false);
        }
    }

    fn handle_call_expression(
        &mut self,
        call_node: Node<'_>,
        enclosing_def: usize,
        impl_type: Option<&str>,
        in_test: bool,
    ) {
        let line = call_node.start_position().row + 1;
        let mut called_name = String::new();

        if let Some(func_node) = call_node.child_by_field_name("function") {
            let (inner_func, type_args) = if func_node.kind() == "generic_function" {
                (
                    func_node.child_by_field_name("function").unwrap_or(func_node),
                    func_node.child_by_field_name("type_arguments"),
                )
            } else {
                (func_node, None)
            };

            match inner_func.kind() {
                "field_expression" => {
                    if let Some(field) = inner_func.child_by_field_name("field") {
                        let name = compact_ws(self.node_text(field));
                        let qual = inner_func
                            .child_by_field_name("value")
                            .map(|v| clip_qualifier(compact_ws(self.node_text(v)), 80));
                        called_name = name.clone();
                        let mut occ = LocalOcc::simple(
                            OccKind::Call,
                            name,
                            qual,
                            line,
                            enclosing_def,
                            in_test,
                        );
                        occ.is_method_call = true;
                        self.occs.push(occ);
                    }
                    if let Some(val) = inner_func.child_by_field_name("value") {
                        self.visit_body_node(val, enclosing_def, impl_type, in_test, false, false);
                    }
                }
                "scoped_identifier" => {
                    let (name, qual) = self.split_path_node(inner_func, impl_type);
                    called_name = name.clone();
                    if let Some(ref q) = qual {
                        self.record_type_use_root(enclosing_def, line, q, in_test);
                    }
                    self.occs.push(LocalOcc::simple(
                        OccKind::Call,
                        name,
                        qual,
                        line,
                        enclosing_def,
                        in_test,
                    ));
                    self.visit_type_args_only(inner_func, enclosing_def, impl_type, in_test);
                }
                "identifier" => {
                    let name = compact_ws(self.node_text(inner_func));
                    called_name = name.clone();
                    self.occs.push(LocalOcc::simple(
                        OccKind::Call,
                        name,
                        None,
                        line,
                        enclosing_def,
                        in_test,
                    ));
                }
                _ => {
                    self.visit_body_node(inner_func, enclosing_def, impl_type, in_test, false, false);
                }
            }

            if let Some(ta) = type_args {
                self.visit_body_node(ta, enclosing_def, impl_type, in_test, false, false);
            }
        }

        if let Some(args) = call_node.child_by_field_name("arguments") {
            let is_key_method = KEY_METHODS.contains(&called_name.as_str());
            let mut cursor = args.walk();
            for (arg_idx, ch) in args.named_children(&mut cursor).enumerate() {
                let mark_key = is_key_method && arg_idx == 0 && is_literal_or_ref_literal(ch);
                self.visit_body_node(ch, enclosing_def, impl_type, in_test, false, mark_key);
            }
        }
    }

    fn visit_token_tree_literals(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        in_test: bool,
    ) {
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            match ch.kind() {
                "string_literal" | "raw_string_literal" => {
                    if let Some(val) = self.extract_rust_string(ch) {
                        if is_identifier_like_literal(&val) {
                            self.occs.push(LocalOcc::simple(
                                OccKind::Literal,
                                val,
                                None,
                                ch.start_position().row + 1,
                                enclosing_def,
                                in_test,
                            ));
                        }
                    }
                }
                "identifier" => {
                    let name = compact_ws(self.node_text(ch));
                    if is_screaming_case(&name) {
                        self.record_type_use(
                            enclosing_def,
                            ch.start_position().row + 1,
                            name,
                            None,
                            in_test,
                        );
                    }
                }
                "token_tree" => self.visit_token_tree_literals(ch, enclosing_def, in_test),
                _ => {}
            }
        }
    }

    fn visit_type_args_only(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        impl_type: Option<&str>,
        in_test: bool,
    ) {
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            match ch.kind() {
                "type_arguments" => {
                    self.visit_body_node(ch, enclosing_def, impl_type, in_test, false, false);
                }
                "generic_type" | "generic_type_with_turbofish" | "scoped_type_identifier"
                | "scoped_identifier" => {
                    self.visit_type_args_only(ch, enclosing_def, impl_type, in_test);
                }
                _ => {}
            }
        }
    }

    fn collect_struct_expr_fields(&self, body: Node<'_>, out: &mut Vec<String>) {
        let mut cursor = body.walk();
        for ch in body.children(&mut cursor) {
            match ch.kind() {
                "field_initializer" => {
                    if let Some(f) = ch.child_by_field_name("field") {
                        let name = compact_ws(self.node_text(f));
                        if !name.is_empty() {
                            out.push(name);
                        }
                    }
                }
                "shorthand_field_initializer" => {
                    let mut sc = ch.walk();
                    for sub in ch.children(&mut sc) {
                        if sub.kind() == "identifier" {
                            let name = compact_ws(self.node_text(sub));
                            if !name.is_empty() {
                                out.push(name);
                            }
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn split_path_node(&self, node: Node<'_>, impl_type: Option<&str>) -> (String, Option<String>) {
        match node.kind() {
            "scoped_identifier" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| compact_ws(self.node_text(n)))
                    .unwrap_or_default();
                let qual = node
                    .child_by_field_name("path")
                    .map(|p| self.normalize_rust_path_text(self.node_text(p), impl_type));
                (name, qual)
            }
            "generic_type" | "generic_type_with_turbofish" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    self.split_struct_type_node(ty, impl_type)
                } else {
                    (compact_ws(self.node_text(node)), None)
                }
            }
            _ => (
                self.normalize_rust_path_text(self.node_text(node), impl_type),
                None,
            ),
        }
    }

    pub(super) fn split_struct_type_node(
        &self,
        node: Node<'_>,
        impl_type: Option<&str>,
    ) -> (String, Option<String>) {
        match node.kind() {
            "generic_type_with_turbofish" | "generic_type" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    return self.split_struct_type_node(ty, impl_type);
                }
                let raw = compact_ws(self.node_text(node));
                let before = raw.split('<').next().unwrap_or(&raw).trim();
                split_double_colon_tail(before, impl_type)
            }
            "scoped_type_identifier" | "scoped_identifier" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| compact_ws(self.node_text(n)))
                    .unwrap_or_default();
                let qual = node
                    .child_by_field_name("path")
                    .map(|p| self.normalize_rust_path_text(self.node_text(p), impl_type));
                (name, qual)
            }
            "type_identifier" | "identifier" => (
                self.normalize_rust_path_text(self.node_text(node), impl_type),
                None,
            ),
            _ => split_double_colon_tail(&compact_ws(self.node_text(node)), impl_type),
        }
    }

    fn normalize_rust_path_text(&self, raw: &str, impl_type: Option<&str>) -> String {
        let compact = compact_ws(raw);
        let stripped = compact.split("::<").next().unwrap_or(&compact).trim();
        if stripped == "Self" {
            if let Some(it) = impl_type {
                return it.to_string();
            }
        }
        if let Some(rest) = stripped.strip_prefix("Self::") {
            if let Some(it) = impl_type {
                return format!("{it}::{rest}");
            }
        }
        stripped.to_string()
    }

    fn extract_rust_string(&self, node: Node<'_>) -> Option<String> {
        let raw = self.node_text(node);
        if node.kind() == "raw_string_literal" {
            let after_r = raw.strip_prefix('r')?;
            let hashes = after_r.bytes().take_while(|b| *b == b'#').count();
            let inner = after_r.get(hashes + 1..after_r.len().checked_sub(hashes + 1)?)?;
            return Some(inner.to_string());
        }
        let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
        Some(inner.to_string())
    }
}

fn split_double_colon_tail(raw: &str, impl_type: Option<&str>) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some((q, n)) = trimmed.rsplit_once("::") {
        let qual = if q == "Self" {
            impl_type.unwrap_or(q).to_string()
        } else {
            q.to_string()
        };
        (n.to_string(), Some(qual))
    } else if trimmed == "Self" {
        (impl_type.unwrap_or("Self").to_string(), None)
    } else {
        (trimmed.to_string(), None)
    }
}

fn is_rust_field_write(field_node: Node<'_>) -> bool {
    let mut cur = field_node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression" => cur = parent,
            "assignment_expression" | "compound_assignment_expr" => {
                return parent
                    .child_by_field_name("left")
                    .is_some_and(|l| l.id() == cur.id());
            }
            "reference_expression" => {
                let is_val = parent
                    .child_by_field_name("value")
                    .is_some_and(|v| v.id() == cur.id());
                if !is_val {
                    return false;
                }
                let mut pc = parent.walk();
                return parent.children(&mut pc).any(|c| c.kind() == "mutable_specifier");
            }
            _ => return false,
        }
    }
    false
}

fn is_literal_or_ref_literal(node: Node<'_>) -> bool {
    match node.kind() {
        "string_literal" | "raw_string_literal" => true,
        "reference_expression" => node
            .child_by_field_name("value")
            .is_some_and(|v| matches!(v.kind(), "string_literal" | "raw_string_literal")),
        _ => false,
    }
}

fn is_rust_match_pattern_ident(node: Node<'_>) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "match_pattern" => return true,
            "mut_pattern" | "ref_pattern" | "captured_pattern" | "let_declaration"
            | "let_condition" | "parameter" | "closure_parameters" | "for_expression" => {
                return false;
            }
            "or_pattern"
            | "tuple_pattern"
            | "slice_pattern"
            | "reference_pattern"
            | "parenthesized_pattern"
            | "tuple_struct_pattern"
            | "struct_pattern"
            | "field_pattern" => cur = parent,
            _ => return false,
        }
    }
    false
}
