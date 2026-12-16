use tree_sitter::Node;

use super::extract_csharp::CSharpExtractor;
use super::model::{LocalOcc, OccKind, ReceiverHint};
use super::normalize::{
    clip_qualifier, compact_ws, is_identifier_like_literal, is_screaming_case,
};
use super::resolve::{
    extract_syntactic_type_name, find_child_kind, finish_receiver_hint, first_named_child,
};

const KEY_METHODS_CS: &[&str] = &[
    "TryGetValue",
    "ContainsKey",
    "GetValueOrDefault",
    "Remove",
    "Add",
    "TryAdd",
];

impl<'a> CSharpExtractor<'a> {
    pub(super) fn visit_body_node(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        container: Option<&str>,
        cond_qualifier: Option<&str>,
        cond_receiver: Option<&ReceiverHint>,
        is_key_arg: bool,
    ) {
        let line = node.start_position().row + 1;
        match node.kind() {
            "block" => {
                let saved = self.local_types.clone();
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(ch, enclosing_def, container, None, None, false);
                }
                self.local_types = saved;
                return;
            }
            "local_function_statement" => {
                let saved = std::mem::take(&mut self.local_types);
                let saved_depth = self.nested_scope_depth;
                self.nested_scope_depth += 1;
                if let Some(c) = container {
                    self.local_types.insert("this".to_string(), c.to_string());
                }
                if let Some(plist) = find_child_kind(node, "parameter_list") {
                    self.bind_cs_params(plist, container);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, container, None, None, false);
                }
                self.nested_scope_depth = saved_depth;
                self.local_types = saved;
                return;
            }
            "lambda_expression" => {
                let saved = self.local_types.clone();
                let saved_depth = self.nested_scope_depth;
                self.nested_scope_depth += 1;
                if let Some(plist) = node.child_by_field_name("parameters") {
                    if plist.kind() == "parameter_list" {
                        self.bind_cs_params(plist, container);
                    } else if plist.kind() == "identifier" {
                        let name = compact_ws(self.node_text(plist));
                        self.local_types.remove(&name);
                    }
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, container, None, None, false);
                }
                self.nested_scope_depth = saved_depth;
                self.local_types = saved;
                return;
            }
            "anonymous_method_expression" => {
                let saved = self.local_types.clone();
                let saved_depth = self.nested_scope_depth;
                self.nested_scope_depth += 1;
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "block" {
                        self.visit_body_node(ch, enclosing_def, container, None, None, false);
                    }
                }
                self.nested_scope_depth = saved_depth;
                self.local_types = saved;
                return;
            }
            "foreach_statement" => {
                let saved = self.local_types.clone();
                if let Some(r) = node.child_by_field_name("right") {
                    self.visit_body_node(r, enclosing_def, container, None, None, false);
                }
                if let Some(l) = node.child_by_field_name("left") {
                    let var = compact_ws(self.node_text(l));
                    if let Some(ty) = node
                        .child_by_field_name("type")
                        .and_then(|t| extract_syntactic_type_name(&compact_ws(self.node_text(t)), container))
                    {
                        self.local_types.insert(var, ty);
                    } else {
                        self.local_types.remove(&var);
                    }
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit_body_node(body, enclosing_def, container, None, None, false);
                }
                self.local_types = saved;
                return;
            }
            "invocation_expression" => {
                self.handle_invocation(node, enclosing_def, container, cond_qualifier, cond_receiver);
                return;
            }
            "conditional_access_expression" => {
                let cond_node = node.child_by_field_name("condition");
                let cond_q = cond_node
                    .map(|c| clip_qualifier(compact_ws(self.node_text(c)), 80));
                let cond_rec = cond_node.and_then(|c| self.infer_cs_field_receiver(c, container));
                if let Some(cond) = cond_node {
                    self.visit_body_node(cond, enclosing_def, container, None, None, false);
                }
                let cond_id = cond_node.map(|c| c.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if Some(ch.id()) != cond_id {
                        self.visit_body_node(
                            ch,
                            enclosing_def,
                            container,
                            cond_q.as_deref(),
                            cond_rec.as_ref(),
                            false,
                        );
                    }
                }
                return;
            }
            "member_binding_expression" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.extract_simple_ident(name_node);
                    if !name.is_empty() {
                        let mut occ = LocalOcc::simple(
                            OccKind::FieldRead,
                            name,
                            cond_qualifier.map(ToOwned::to_owned),
                            line,
                            enclosing_def,
                            false,
                        );
                        occ.receiver_hint = cond_receiver.cloned().map(Box::new);
                        self.occs.push(occ);
                    }
                }
                return;
            }
            "member_access_expression" => {
                let expr_node = node.child_by_field_name("expression");
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.extract_simple_ident(name_node);
                    let qualifier =
                        expr_node.map(|e| clip_qualifier(compact_ws(self.node_text(e)), 80));
                    if !name.is_empty() {
                        let is_write = is_csharp_field_write(node);
                        if !is_write && is_screaming_case(&name) {
                            self.record_screaming_use(enclosing_def, line, name, qualifier);
                        } else {
                            let receiver_hint = expr_node
                                .and_then(|e| self.infer_cs_field_receiver(e, container))
                                .map(Box::new);
                            let kind = if is_write {
                                OccKind::FieldWrite
                            } else {
                                OccKind::FieldRead
                            };
                            let mut occ =
                                LocalOcc::simple(kind, name, qualifier, line, enclosing_def, false);
                            occ.receiver_hint = receiver_hint;
                            self.occs.push(occ);
                        }
                    }
                    self.visit_generic_type_args(name_node, enclosing_def);
                }
                if let Some(expr) = expr_node {
                    self.visit_body_node(expr, enclosing_def, container, None, None, false);
                }
                return;
            }
            "element_access_expression" => {
                if let Some(expr) = node.child_by_field_name("expression") {
                    self.visit_body_node(expr, enclosing_def, container, None, None, false);
                }
                if let Some(sub) = node.child_by_field_name("subscript") {
                    let mut sc = sub.walk();
                    let mut idx = 0usize;
                    for ch in sub.named_children(&mut sc) {
                        if ch.kind() == "argument" {
                            let mark = idx == 0 && arg_is_string_literal(ch);
                            self.visit_body_node(ch, enclosing_def, container, None, None, mark);
                            idx += 1;
                        }
                    }
                }
                return;
            }
            "object_creation_expression" => {
                let (name, qual) = match node.child_by_field_name("type") {
                    Some(ty) => self.split_csharp_type(ty),
                    None => (String::new(), None),
                };
                let construct_fields = node
                    .child_by_field_name("initializer")
                    .map(|init| self.collect_initializer_fields(init))
                    .unwrap_or_default();
                if !name.is_empty() {
                    let mut occ = LocalOcc::simple(
                        OccKind::Construct,
                        name,
                        qual,
                        line,
                        enclosing_def,
                        false,
                    );
                    occ.construct_fields = construct_fields;
                    self.occs.push(occ);
                }
                if let Some(ty) = node.child_by_field_name("type") {
                    self.visit_generic_type_args(ty, enclosing_def);
                }
                if let Some(args) = node.child_by_field_name("arguments") {
                    self.visit_body_node(args, enclosing_def, container, None, None, false);
                }
                if let Some(init) = node.child_by_field_name("initializer") {
                    self.visit_initializer_values(init, enclosing_def, container);
                }
                return;
            }
            "implicit_object_creation_expression" => {
                let init_node = find_child_kind(node, "initializer_expression");
                let construct_fields = init_node
                    .map(|init| self.collect_initializer_fields(init))
                    .unwrap_or_default();
                let (name, qual) = self
                    .infer_implicit_new_type(node)
                    .unwrap_or_else(|| ("new".to_string(), None));
                let mut occ = LocalOcc::simple(
                    OccKind::Construct,
                    name,
                    qual,
                    line,
                    enclosing_def,
                    false,
                );
                occ.construct_fields = construct_fields;
                self.occs.push(occ);
                if let Some(args) = find_child_kind(node, "argument_list") {
                    self.visit_body_node(args, enclosing_def, container, None, None, false);
                }
                if let Some(init) = init_node {
                    self.visit_initializer_values(init, enclosing_def, container);
                }
                return;
            }
            "recursive_pattern" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    let (name, qual) = self.split_csharp_type(ty);
                    let mut fields = Vec::new();
                    if let Some(clause) = find_child_kind(node, "property_pattern_clause") {
                        let mut cc = clause.walk();
                        for sub in clause.children(&mut cc) {
                            if sub.kind() == "subpattern" {
                                if let Some(id) = find_child_kind(sub, "identifier") {
                                    fields.push(compact_ws(self.node_text(id)));
                                }
                            }
                        }
                    }
                    if !name.is_empty() {
                        let mut occ = LocalOcc::simple(
                            OccKind::Pattern,
                            name,
                            qual,
                            line,
                            enclosing_def,
                            false,
                        );
                        occ.construct_fields = fields;
                        self.occs.push(occ);
                    }
                }
            }
            "typeof_expression" | "cast_expression" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    self.record_csharp_type_use(ty, enclosing_def);
                }
            }
            "variable_declaration" => {
                if let Some(ty) = node.child_by_field_name("type") {
                    self.record_csharp_type_use(ty, enclosing_def);
                }
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(ch, enclosing_def, container, None, None, false);
                }
                self.update_cs_var_decl(node, container);
                return;
            }
            "argument" | "parenthesized_expression" => {
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(
                        ch,
                        enclosing_def,
                        container,
                        cond_qualifier,
                        cond_receiver,
                        is_key_arg,
                    );
                }
                return;
            }
            "string_literal" | "verbatim_string_literal" | "raw_string_literal" => {
                if let Some(val) = self.extract_csharp_string(node) {
                    if is_identifier_like_literal(&val) {
                        let mut occ = LocalOcc::simple(
                            OccKind::Literal,
                            val,
                            None,
                            line,
                            enclosing_def,
                            false,
                        );
                        occ.key_arg = is_key_arg;
                        self.occs.push(occ);
                    }
                }
                return;
            }
            "identifier" => {
                if !is_cs_binding_ident(node) {
                    let name = compact_ws(self.node_text(node));
                    if is_screaming_case(&name) {
                        self.record_screaming_use(enclosing_def, line, name, None);
                    }
                }
                return;
            }
            "return_statement" if self.nested_scope_depth == 0 => {
                self.defs[enclosing_def].exits.returns =
                    self.defs[enclosing_def].exits.returns.saturating_add(1);
            }
            "throw_statement" | "throw_expression" if self.nested_scope_depth == 0 => {
                self.defs[enclosing_def].exits.throws =
                    self.defs[enclosing_def].exits.throws.saturating_add(1);
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            self.visit_body_node(ch, enclosing_def, container, None, None, false);
        }
    }

    fn handle_invocation(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        container: Option<&str>,
        cond_qualifier: Option<&str>,
        cond_receiver: Option<&ReceiverHint>,
    ) {
        let line = node.start_position().row + 1;
        let mut called_name = String::new();

        if let Some(func) = node.child_by_field_name("function") {
            match func.kind() {
                "member_access_expression" => {
                    if let Some(name_node) = func.child_by_field_name("name") {
                        let name = self.extract_simple_ident(name_node);
                        let qualifier = func
                            .child_by_field_name("expression")
                            .map(|e| clip_qualifier(compact_ws(self.node_text(e)), 80));
                        called_name = name.clone();
                        let mut occ = LocalOcc::simple(
                            OccKind::Call,
                            name,
                            qualifier,
                            line,
                            enclosing_def,
                            false,
                        );
                        occ.is_method_call = true;
                        self.occs.push(occ);
                        self.visit_generic_type_args(name_node, enclosing_def);
                    }
                    if let Some(expr) = func.child_by_field_name("expression") {
                        self.visit_body_node(expr, enclosing_def, container, None, None, false);
                    }
                }
                "member_binding_expression" => {
                    if let Some(name_node) = func.child_by_field_name("name") {
                        let name = self.extract_simple_ident(name_node);
                        called_name = name.clone();
                        let mut occ = LocalOcc::simple(
                            OccKind::Call,
                            name,
                            cond_qualifier.map(ToOwned::to_owned),
                            line,
                            enclosing_def,
                            false,
                        );
                        occ.is_method_call = true;
                        self.occs.push(occ);
                        self.visit_generic_type_args(name_node, enclosing_def);
                    }
                }
                "identifier" | "generic_name" => {
                    let name = self.extract_simple_ident(func);
                    called_name = name.clone();
                    self.occs.push(LocalOcc::simple(
                        OccKind::Call,
                        name,
                        None,
                        line,
                        enclosing_def,
                        false,
                    ));
                    self.visit_generic_type_args(func, enclosing_def);
                }
                _ => {
                    self.visit_body_node(
                        func,
                        enclosing_def,
                        container,
                        cond_qualifier,
                        cond_receiver,
                        false,
                    );
                }
            }
        }

        if let Some(args) = node.child_by_field_name("arguments") {
            let is_key_method = KEY_METHODS_CS.contains(&called_name.as_str());
            let mut cursor = args.walk();
            let mut arg_idx = 0usize;
            for ch in args.named_children(&mut cursor) {
                if ch.kind() == "argument" {
                    let mark = is_key_method && arg_idx == 0 && arg_is_string_literal(ch);
                    self.visit_body_node(ch, enclosing_def, container, None, None, mark);
                    arg_idx += 1;
                } else {
                    self.visit_body_node(ch, enclosing_def, container, None, None, false);
                }
            }
        }
    }

    fn visit_initializer_values(
        &mut self,
        init: Node<'_>,
        enclosing_def: usize,
        container: Option<&str>,
    ) {
        let mut cursor = init.walk();
        for ch in init.children(&mut cursor) {
            if ch.kind() == "assignment_expression" {
                if let Some(right) = ch.child_by_field_name("right") {
                    self.visit_body_node(right, enclosing_def, container, None, None, false);
                }
            } else {
                self.visit_body_node(ch, enclosing_def, container, None, None, false);
            }
        }
    }

    fn update_cs_var_decl(&mut self, var_decl: Node<'_>, container: Option<&str>) {
        let decl_ty = var_decl
            .child_by_field_name("type")
            .and_then(|t| extract_syntactic_type_name(&compact_ws(self.node_text(t)), container));
        let mut cursor = var_decl.walk();
        for ch in var_decl.children(&mut cursor) {
            if ch.kind() != "variable_declarator" {
                continue;
            }
            let Some(name) = self.field_text(ch, "name") else {
                continue;
            };
            if let Some(ref ty) = decl_ty {
                self.local_types.insert(name, ty.clone());
                continue;
            }
            if let Some(eq) = find_child_kind(ch, "equals_value_clause") {
                if let Some(rhs) = first_named_child(eq) {
                    let unwrapped = unwrap_cs_parens(rhs);
                    if unwrapped.kind() == "object_creation_expression" {
                        if let Some(ty_node) = unwrapped.child_by_field_name("type") {
                            let (tname, _) = self.split_csharp_type(ty_node);
                            if !tname.is_empty() {
                                self.local_types.insert(name, tname);
                                continue;
                            }
                        }
                    } else if let Some(ReceiverHint::Exact(ty)) =
                        self.infer_cs_field_receiver(unwrapped, container)
                    {
                        self.local_types.insert(name, ty);
                        continue;
                    }
                }
            }
            self.local_types.remove(&name);
        }
    }

    fn infer_cs_field_receiver(
        &self,
        mut expr: Node<'_>,
        container: Option<&str>,
    ) -> Option<ReceiverHint> {
        let mut chain_rev = Vec::new();
        loop {
            expr = unwrap_cs_parens(expr);
            match expr.kind() {
                "this_expression" => {
                    let base = container?.to_string();
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "identifier" => {
                    let ident = compact_ws(self.node_text(expr));
                    let base = self.local_types.get(&ident)?.clone();
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "object_creation_expression" => {
                    let ty = expr.child_by_field_name("type")?;
                    let (base, _) = self.split_csharp_type(ty);
                    if base.is_empty() {
                        return None;
                    }
                    return Some(finish_receiver_hint(base, chain_rev));
                }
                "member_access_expression" => {
                    let fname = self.extract_simple_ident(expr.child_by_field_name("name")?);
                    if fname.is_empty() {
                        return None;
                    }
                    chain_rev.push(fname);
                    expr = expr.child_by_field_name("expression")?;
                }
                _ => return None,
            }
        }
    }
}

fn unwrap_cs_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = first_named_child(node) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn is_csharp_field_write(member_node: Node<'_>) -> bool {
    let mut cur = member_node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression" => cur = parent,
            "assignment_expression" => {
                return parent
                    .child_by_field_name("left")
                    .is_some_and(|l| l.id() == cur.id());
            }
            "postfix_unary_expression" | "prefix_unary_expression" => {
                let mut pc = parent.walk();
                return parent
                    .children(&mut pc)
                    .any(|c| matches!(c.kind(), "++" | "--"));
            }
            _ => return false,
        }
    }
    false
}

fn arg_is_string_literal(arg_node: Node<'_>) -> bool {
    let mut cursor = arg_node.walk();
    for ch in arg_node.named_children(&mut cursor) {
        if matches!(
            ch.kind(),
            "string_literal" | "verbatim_string_literal" | "raw_string_literal"
        ) {
            return true;
        }
    }
    false
}

fn is_cs_binding_ident(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    let is_field = |field: &str| parent.child_by_field_name(field).is_some_and(|n| n.id() == node.id());
    match parent.kind() {
        "variable_declarator"
        | "parameter"
        | "declaration_expression"
        | "local_function_statement"
        | "argument"
        | "tuple_pattern" => is_field("name"),
        "foreach_statement" => is_field("left"),
        "lambda_expression" => is_field("parameters"),
        "catch_declaration"
        | "declaration_pattern"
        | "var_pattern"
        | "labeled_statement"
        | "goto_statement"
        | "name_equals"
        | "name_colon" => true,
        _ => false,
    }
}
