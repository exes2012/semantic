use tree_sitter::Node;

use super::extract_ts::{extract_ts_string_node, unwrap_ts_expr, TsExtractor};
use super::model::{LocalOcc, OccKind, ReceiverHint};
use super::normalize::{
    clip_qualifier, compact_ws, is_identifier_like_literal, is_screaming_case,
};
use super::resolve::{extract_syntactic_type_name, finish_receiver_hint, first_named_child};

const TS_KEY_METHODS: &[&str] = &["get", "has", "set", "delete", "getAll", "hasOwnProperty"];

impl<'a> TsExtractor<'a> {
    pub(super) fn visit_body_node(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        container: Option<&str>,
        is_key_arg: bool,
    ) {
        let line = node.start_position().row + 1;
        match node.kind() {
            "arrow_function"
            | "function_expression"
            | "generator_function"
            | "function_declaration"
            | "generator_function_declaration" => {
                let saved = self.local_types.clone();
                let saved_depth = self.nested_scope_depth;
                self.nested_scope_depth += 1;
                if matches!(
                    node.kind(),
                    "function_expression"
                        | "generator_function"
                        | "function_declaration"
                        | "generator_function_declaration"
                ) {
                    self.local_types.remove("this");
                }
                if let Some(plist) = node.child_by_field_name("parameters") {
                    self.bind_ts_params(plist, container);
                    self.record_ts_type_uses_in(plist, enclosing_def);
                } else if let Some(single) = node.child_by_field_name("parameter") {
                    let ident = compact_ws(self.node_text(single));
                    if !ident.is_empty() {
                        self.local_types.remove(&ident);
                    }
                }
                if let Some(ret) = node.child_by_field_name("return_type") {
                    self.record_ts_type_uses_in(ret, enclosing_def);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, container, false);
                }
                self.nested_scope_depth = saved_depth;
                self.local_types = saved;
                return;
            }
            "statement_block" | "for_statement" => {
                let saved = self.local_types.clone();
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(ch, enclosing_def, container, false);
                }
                self.local_types = saved;
                return;
            }
            "for_in_statement" => {
                let saved = self.local_types.clone();
                if let Some(right) = node.child_by_field_name("right") {
                    self.visit_body_node(right, enclosing_def, container, false);
                }
                if let Some(left) = node.child_by_field_name("left") {
                    for ident in extract_ts_pattern_idents(left, self.bytes) {
                        self.local_types.remove(&ident);
                    }
                    self.visit_body_node(left, enclosing_def, container, false);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, container, false);
                }
                self.local_types = saved;
                return;
            }
            "catch_clause" => {
                let saved = self.local_types.clone();
                if let Some(param) = node.child_by_field_name("parameter") {
                    for ident in extract_ts_pattern_idents(param, self.bytes) {
                        self.local_types.remove(&ident);
                    }
                }
                if let Some(ty) = node.child_by_field_name("type") {
                    self.record_ts_type_uses_in(ty, enclosing_def);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, container, false);
                }
                self.local_types = saved;
                return;
            }
            "lexical_declaration" | "variable_declaration" => {
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    if ch.kind() == "variable_declarator" {
                        if let Some(ty) = ch.child_by_field_name("type") {
                            self.record_ts_type_uses_in(ty, enclosing_def);
                        }
                        if let Some(val) = ch.child_by_field_name("value") {
                            self.visit_body_node(val, enclosing_def, container, false);
                        }
                        self.update_ts_var_decl(ch, container);
                    } else {
                        self.visit_body_node(ch, enclosing_def, container, false);
                    }
                }
                return;
            }
            "call_expression" => {
                self.handle_ts_call(node, enclosing_def, container);
                return;
            }
            "new_expression" => {
                self.handle_ts_new(node, enclosing_def, container);
                return;
            }
            "member_expression" => {
                let obj_node = node.child_by_field_name("object");
                if let Some(prop_node) = node.child_by_field_name("property") {
                    let name = compact_ws(self.node_text(prop_node));
                    let qualifier = obj_node
                        .map(|o| clip_qualifier(compact_ws(self.node_text(o)), 80));
                    if !name.is_empty() {
                        let is_write = is_ts_field_write(node);
                        if !is_write && is_screaming_case(&name) {
                            self.record_type_use(enclosing_def, line, name, qualifier);
                        } else {
                            let receiver_hint = obj_node
                                .and_then(|o| self.infer_ts_field_receiver(o, container))
                                .map(Box::new);
                            let kind = if is_write {
                                OccKind::FieldWrite
                            } else {
                                OccKind::FieldRead
                            };
                            let mut occ = LocalOcc::simple(
                                kind,
                                name,
                                qualifier,
                                line,
                                enclosing_def,
                                self.file_test,
                            );
                            occ.receiver_hint = receiver_hint;
                            self.occs.push(occ);
                        }
                    }
                }
                if let Some(obj) = obj_node {
                    self.visit_body_node(obj, enclosing_def, container, false);
                }
                return;
            }
            "subscript_expression" => {
                if let Some(obj) = node.child_by_field_name("object") {
                    self.visit_body_node(obj, enclosing_def, container, false);
                }
                if let Some(idx) = node.child_by_field_name("index") {
                    let mark = is_ts_string_literal_expr(idx, self.bytes);
                    self.visit_body_node(idx, enclosing_def, container, mark);
                }
                return;
            }
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression"
            | "type_assertion" => {
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(ch, enclosing_def, container, is_key_arg);
                }
                return;
            }
            "string" | "template_string" => {
                if let Some(val) = extract_ts_string_node(node, self.bytes) {
                    if is_identifier_like_literal(&val) {
                        let mut occ = LocalOcc::simple(
                            OccKind::Literal,
                            val,
                            None,
                            line,
                            enclosing_def,
                            self.file_test,
                        );
                        occ.key_arg = is_key_arg;
                        self.occs.push(occ);
                    }
                    return;
                }
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(ch, enclosing_def, container, false);
                }
                return;
            }
            "type_identifier" => {
                let name = compact_ws(self.node_text(node));
                self.record_type_use(enclosing_def, line, name, None);
                return;
            }
            "nested_type_identifier" => {
                let (name, qual) = self.split_ts_type_node(node);
                self.record_type_use(enclosing_def, line, name, qual);
                return;
            }
            "shorthand_property_identifier" => {
                let name = compact_ws(self.node_text(node));
                if is_screaming_case(&name) {
                    self.record_type_use(enclosing_def, line, name, None);
                }
                return;
            }
            "identifier" => {
                if !is_ts_binding_ident(node) {
                    let name = compact_ws(self.node_text(node));
                    if is_screaming_case(&name) {
                        self.record_type_use(enclosing_def, line, name, None);
                    }
                }
                return;
            }
            "return_statement" if self.nested_scope_depth == 0 => {
                self.defs[enclosing_def].exits.returns =
                    self.defs[enclosing_def].exits.returns.saturating_add(1);
            }
            "throw_statement" if self.nested_scope_depth == 0 => {
                self.defs[enclosing_def].exits.throws =
                    self.defs[enclosing_def].exits.throws.saturating_add(1);
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            self.visit_body_node(ch, enclosing_def, container, false);
        }
    }

    fn handle_ts_call(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        container: Option<&str>,
    ) {
        let line = node.start_position().row + 1;
        let mut called_name = String::new();

        if let Some(func_raw) = node.child_by_field_name("function") {
            let func = unwrap_ts_expr(func_raw);
            match func.kind() {
                "member_expression" => {
                    if let Some(prop) = func.child_by_field_name("property") {
                        let name = compact_ws(self.node_text(prop));
                        let qual = func
                            .child_by_field_name("object")
                            .map(|o| clip_qualifier(compact_ws(self.node_text(o)), 80));
                        called_name = name.clone();
                        let mut occ = LocalOcc::simple(
                            OccKind::Call,
                            name,
                            qual,
                            line,
                            enclosing_def,
                            self.file_test,
                        );
                        occ.is_method_call = true;
                        self.occs.push(occ);
                    }
                    if let Some(obj) = func.child_by_field_name("object") {
                        self.visit_body_node(obj, enclosing_def, container, false);
                    }
                }
                "identifier" => {
                    let name = compact_ws(self.node_text(func));
                    called_name = name.clone();
                    self.occs.push(LocalOcc::simple(
                        OccKind::Call,
                        name,
                        None,
                        line,
                        enclosing_def,
                        self.file_test,
                    ));
                }
                "super" => {}
                _ => {
                    self.visit_body_node(func_raw, enclosing_def, container, false);
                }
            }
        }

        if let Some(ta) = node.child_by_field_name("type_arguments") {
            self.record_ts_type_uses_in(ta, enclosing_def);
        }

        if let Some(args) = node.child_by_field_name("arguments") {
            if args.kind() == "arguments" {
                let is_key_0 = TS_KEY_METHODS.contains(&called_name.as_str());
                let is_has_own = called_name == "hasOwn";
                let mut c = args.walk();
                for (arg_idx, ch) in args.named_children(&mut c).enumerate() {
                    let mark_key = ((is_key_0 && arg_idx == 0) || (is_has_own && arg_idx == 1))
                        && is_ts_string_literal_expr(ch, self.bytes);
                    self.visit_body_node(ch, enclosing_def, container, mark_key);
                }
            } else {
                self.visit_body_node(args, enclosing_def, container, false);
            }
        }
    }

    fn handle_ts_new(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        container: Option<&str>,
    ) {
        let line = node.start_position().row + 1;
        let (name, qual) = match node.child_by_field_name("constructor") {
            Some(ctor) => self.split_ts_type_node(ctor),
            None => (String::new(), None),
        };
        let construct_fields = node
            .child_by_field_name("arguments")
            .map(|args| self.collect_single_object_arg_fields(args))
            .unwrap_or_default();

        if !name.is_empty() {
            let mut occ = LocalOcc::simple(
                OccKind::Construct,
                name,
                qual,
                line,
                enclosing_def,
                self.file_test,
            );
            occ.construct_fields = construct_fields;
            self.occs.push(occ);
        }
        if let Some(ta) = node.child_by_field_name("type_arguments") {
            self.record_ts_type_uses_in(ta, enclosing_def);
        }
        if let Some(args) = node.child_by_field_name("arguments") {
            self.visit_body_node(args, enclosing_def, container, false);
        }
    }

    fn collect_single_object_arg_fields(&self, args: Node<'_>) -> Vec<String> {
        let mut c = args.walk();
        let named: Vec<Node<'_>> = args.named_children(&mut c).collect();
        if named.len() != 1 {
            return Vec::new();
        }
        let obj = unwrap_ts_expr(named[0]);
        if obj.kind() != "object" {
            return Vec::new();
        }
        let mut fields = Vec::new();
        let mut oc = obj.walk();
        for ch in obj.children(&mut oc) {
            match ch.kind() {
                "pair" => {
                    if let Some(k) = ch.child_by_field_name("key") {
                        let key_name = if k.kind() == "string" {
                            extract_ts_string_node(k, self.bytes).unwrap_or_default()
                        } else {
                            compact_ws(self.node_text(k))
                        };
                        if !key_name.is_empty() {
                            fields.push(key_name);
                        }
                    }
                }
                "shorthand_property_identifier" => {
                    let key_name = compact_ws(self.node_text(ch));
                    if !key_name.is_empty() {
                        fields.push(key_name);
                    }
                }
                _ => {}
            }
        }
        fields
    }

    fn update_ts_var_decl(&mut self, declarator: Node<'_>, container: Option<&str>) {
        let Some(name_node) = declarator.child_by_field_name("name") else {
            return;
        };
        if name_node.kind() != "identifier" {
            for shadowed in extract_ts_pattern_idents(name_node, self.bytes) {
                self.local_types.remove(&shadowed);
            }
            return;
        }
        let name = compact_ws(self.node_text(name_node));
        if name.is_empty() {
            return;
        }
        if let Some(ty) = self
            .extract_type_annotation(declarator, "type")
            .and_then(|dt| extract_syntactic_type_name(&dt, container))
        {
            self.local_types.insert(name, ty);
            return;
        }
        if let Some(val) = declarator.child_by_field_name("value") {
            if let Some(ty) = self.infer_init_type_name(val, container) {
                self.local_types.insert(name, ty);
                return;
            }
        }
        self.local_types.remove(&name);
    }

    pub(super) fn infer_init_type_name(
        &self,
        expr: Node<'_>,
        container: Option<&str>,
    ) -> Option<String> {
        let unwrapped = unwrap_ts_expr(expr);
        match unwrapped.kind() {
            "new_expression" => {
                let ctor = unwrapped.child_by_field_name("constructor")?;
                let (name, _) = self.split_ts_type_node(ctor);
                (!name.is_empty()).then_some(name)
            }
            "call_expression" => {
                let func = unwrapped.child_by_field_name("function")?;
                if func.kind() == "identifier" && compact_ws(self.node_text(func)) == "inject" {
                    let args = unwrapped.child_by_field_name("arguments")?;
                    let first = first_named_child(args)?;
                    let (name, _) = self.split_ts_type_node(first);
                    if !name.is_empty() {
                        return Some(name);
                    }
                }
                None
            }
            _ => match self.infer_ts_field_receiver(unwrapped, container) {
                Some(ReceiverHint::Exact(ty)) => Some(ty),
                Some(ReceiverHint::Chain { base_type, fields }) => {
                    let mut cur = base_type;
                    for f in fields {
                        cur = self.class_field_types.get(&(cur, f))?.clone();
                    }
                    Some(cur)
                }
                None => None,
            },
        }
    }

    pub(super) fn infer_ts_field_receiver(
        &self,
        mut expr: Node<'_>,
        container: Option<&str>,
    ) -> Option<ReceiverHint> {
        let mut chain_rev = Vec::new();
        loop {
            expr = unwrap_ts_expr(expr);
            match expr.kind() {
                "this" => {
                    let base = container?.to_string();
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "identifier" => {
                    let ident = compact_ws(self.node_text(expr));
                    let base = self.local_types.get(&ident)?.clone();
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "new_expression" => {
                    let ctor = expr.child_by_field_name("constructor")?;
                    let (base, _) = self.split_ts_type_node(ctor);
                    if base.is_empty() {
                        return None;
                    }
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "member_expression" => {
                    let prop = expr.child_by_field_name("property")?;
                    let fname = compact_ws(self.node_text(prop));
                    if fname.is_empty() {
                        return None;
                    }
                    chain_rev.push(fname);
                    expr = expr.child_by_field_name("object")?;
                }
                _ => return None,
            }
        }
    }

    pub(super) fn split_ts_type_node(&self, node: Node<'_>) -> (String, Option<String>) {
        match node.kind() {
            "generic_type" => {
                if let Some(n) = node.child_by_field_name("name") {
                    return self.split_ts_type_node(n);
                }
                (String::new(), None)
            }
            "nested_type_identifier" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| compact_ws(self.node_text(n)))
                    .unwrap_or_default();
                let qual = node
                    .child_by_field_name("module")
                    .map(|m| clip_qualifier(compact_ws(self.node_text(m)), 80));
                (name, qual)
            }
            "member_expression" | "nested_identifier" => {
                let name = node
                    .child_by_field_name("property")
                    .map(|p| compact_ws(self.node_text(p)))
                    .unwrap_or_default();
                let qual = node
                    .child_by_field_name("object")
                    .map(|o| clip_qualifier(compact_ws(self.node_text(o)), 80));
                (name, qual)
            }
            "type_identifier" | "identifier" => (compact_ws(self.node_text(node)), None),
            _ => {
                let raw = compact_ws(self.node_text(node));
                let before = raw.split('<').next().unwrap_or(&raw).trim();
                let clean = before.trim_end_matches("[]");
                if let Some((q, n)) = clean.rsplit_once('.') {
                    (n.to_string(), Some(q.to_string()))
                } else {
                    (clean.to_string(), None)
                }
            }
        }
    }

    pub(super) fn record_type_use(
        &mut self,
        enclosing_def: usize,
        line: usize,
        name: String,
        qualifier: Option<String>,
    ) {
        if name.is_empty() {
            return;
        }
        let key = (enclosing_def, line, name.clone(), qualifier.clone());
        if !self.seen_type_uses.insert(key) {
            return;
        }
        self.occs.push(LocalOcc::simple(
            OccKind::TypeUse,
            name,
            qualifier,
            line,
            enclosing_def,
            self.file_test,
        ));
    }

    pub(super) fn record_ts_type_uses_in(&mut self, node: Node<'_>, enclosing_def: usize) {
        let mut stack = vec![node];
        while let Some(cur) = stack.pop() {
            match cur.kind() {
                "type_identifier" => {
                    let name = compact_ws(self.node_text(cur));
                    self.record_type_use(
                        enclosing_def,
                        cur.start_position().row + 1,
                        name,
                        None,
                    );
                }
                "nested_type_identifier" => {
                    let (name, qual) = self.split_ts_type_node(cur);
                    self.record_type_use(
                        enclosing_def,
                        cur.start_position().row + 1,
                        name,
                        qual,
                    );
                }
                _ => {
                    let mut c = cur.walk();
                    for ch in cur.children(&mut c) {
                        stack.push(ch);
                    }
                }
            }
        }
    }
}

fn is_ts_string_literal_expr(node: Node<'_>, bytes: &[u8]) -> bool {
    let u = unwrap_ts_expr(node);
    extract_ts_string_node(u, bytes).is_some()
}

fn is_ts_field_write(member_node: Node<'_>) -> bool {
    let mut cur = member_node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression"
            | "non_null_expression"
            | "as_expression"
            | "satisfies_expression"
            | "type_assertion" => cur = parent,
            "assignment_expression" | "augmented_assignment_expression" => {
                return parent
                    .child_by_field_name("left")
                    .is_some_and(|l| l.id() == cur.id());
            }
            "update_expression" => {
                return parent
                    .child_by_field_name("argument")
                    .is_some_and(|a| a.id() == cur.id());
            }
            _ => return false,
        }
    }
    false
}

fn is_ts_binding_ident(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let is_field = |f: &str| parent.child_by_field_name(f).is_some_and(|n| n.id() == node.id());
    match parent.kind() {
        "variable_declarator"
        | "function_declaration"
        | "generator_function_declaration"
        | "function_expression"
        | "generator_function" => is_field("name"),
        "required_parameter" | "optional_parameter" => is_field("pattern") || is_field("name"),
        "arrow_function" | "catch_clause" => is_field("parameter"),
        "labeled_statement" | "break_statement" | "continue_statement" => is_field("label"),
        "object_assignment_pattern" => is_field("left"),
        "pair_pattern" => is_field("key"),
        "shorthand_property_identifier_pattern"
        | "import_specifier"
        | "import_clause"
        | "namespace_import" => true,
        _ => false,
    }
}

pub(super) fn extract_ts_pattern_idents(node: Node<'_>, bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        match cur.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                let s = compact_ws(cur.utf8_text(bytes).unwrap_or(""));
                if !s.is_empty() {
                    out.push(s);
                }
            }
            "pair_pattern" => {
                if let Some(v) = cur.child_by_field_name("value") {
                    stack.push(v);
                }
            }
            "object_assignment_pattern" => {
                if let Some(l) = cur.child_by_field_name("left") {
                    stack.push(l);
                }
            }
            _ => {
                let mut c = cur.walk();
                for ch in cur.children(&mut c) {
                    stack.push(ch);
                }
            }
        }
    }
    out
}
