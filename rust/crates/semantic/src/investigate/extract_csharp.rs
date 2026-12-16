use std::collections::HashSet;

use tree_sitter::{Node, Parser};

use super::model::{DefKind, LocalDef, LocalImplTrait, LocalOcc, OccKind};
use super::normalize::{clip_qualifier, compact_ws, is_identifier_like_literal};
use super::resolve::{extract_csharp_string_node, find_child_kind};

const KEY_METHODS_CS: &[&str] = &[
    "TryGetValue",
    "ContainsKey",
    "GetValueOrDefault",
    "Remove",
    "Add",
    "TryAdd",
];

struct CSharpExtractor<'a> {
    bytes: &'a [u8],
    defs: Vec<LocalDef>,
    occs: Vec<LocalOcc>,
    impl_traits: Vec<LocalImplTrait>,
    seen_type_uses: HashSet<(usize, usize, String, Option<String>)>,
}

/// Extracts C# definitions, occurrences, and base/interface types using `tree-sitter-c-sharp`.
pub(super) fn extract_csharp_file_full(
    file: &str,
    source: &str,
) -> (Vec<LocalDef>, Vec<LocalOcc>, Vec<LocalImplTrait>, bool) {
    let mut parser = Parser::new();
    if let Err(err) = parser.set_language(&tree_sitter_c_sharp::LANGUAGE.into()) {
        eprintln!("[investigate] tree-sitter-c-sharp init failed for '{file}': {err}");
        return (Vec::new(), Vec::new(), Vec::new(), true);
    }
    let Some(tree) = parser.parse(source, None) else {
        eprintln!("[investigate] tree-sitter-c-sharp parse returned None for '{file}'");
        return (Vec::new(), Vec::new(), Vec::new(), true);
    };

    let root = tree.root_node();
    let had_error = root.has_error();
    let mut ext = CSharpExtractor {
        bytes: source.as_bytes(),
        defs: Vec::new(),
        occs: Vec::new(),
        impl_traits: Vec::new(),
        seen_type_uses: HashSet::new(),
    };
    ext.collect_items(root, None);
    (ext.defs, ext.occs, ext.impl_traits, had_error)
}

#[cfg(test)]
pub(super) fn extract_csharp_file(file: &str, source: &str) -> (Vec<LocalDef>, Vec<LocalOcc>, bool) {
    let (defs, occs, _, had_error) = extract_csharp_file_full(file, source);
    (defs, occs, had_error)
}

impl<'a> CSharpExtractor<'a> {
    fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.bytes).unwrap_or("")
    }

    fn field_text(&self, node: Node<'_>, field: &str) -> Option<String> {
        let child = node.child_by_field_name(field)?;
        let txt = compact_ws(self.node_text(child));
        (!txt.is_empty()).then_some(txt)
    }

    fn collect_attrs(&self, node: Node<'_>) -> Vec<String> {
        let mut attrs = Vec::new();
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            if ch.kind() == "attribute_list" {
                let txt = compact_ws(self.node_text(ch));
                if !txt.is_empty() {
                    attrs.push(txt);
                }
            }
        }
        attrs
    }

    fn collect_items(&mut self, node: Node<'_>, container: Option<&str>) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "preproc_if" | "preproc_elif" | "preproc_else" | "preproc_region" => {
                    self.collect_items(child, container);
                }
                "file_scoped_namespace_declaration" | "namespace_declaration" => {
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_items(body, container);
                    } else {
                        self.collect_items(child, container);
                    }
                }
                "class_declaration"
                | "record_declaration"
                | "struct_declaration"
                | "interface_declaration"
                | "enum_declaration" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let kind = match child.kind() {
                        "class_declaration" => DefKind::Class,
                        "record_declaration" => DefKind::Record,
                        "struct_declaration" => DefKind::Struct,
                        "interface_declaration" => DefKind::Interface,
                        _ => DefKind::Enum,
                    };
                    let qualified = match container {
                        Some(c) => format!("{c}::{name}"),
                        None => name.clone(),
                    };
                    let attrs = self.collect_attrs(child);
                    self.defs.push(LocalDef {
                        kind,
                        name: name.clone(),
                        qualified,
                        container: container.map(ToOwned::to_owned),
                        line: child.start_position().row + 1,
                        end_line: child.end_position().row + 1,
                        decl_type: None,
                        attrs,
                        test: false,
                    });
                    if child.kind() == "record_declaration" {
                        self.collect_record_positional_params(child, &name);
                    }
                    if let Some(bases) = find_child_kind(child, "base_list") {
                        let mut bc = bases.walk();
                        for bchild in bases.named_children(&mut bc) {
                            let ty_node = if bchild.kind() == "primary_constructor_base_type" {
                                bchild.child_by_field_name("type").unwrap_or(bchild)
                            } else {
                                bchild
                            };
                            let (base_name, _) = self.split_csharp_type(ty_node);
                            if !base_name.is_empty() {
                                self.impl_traits.push(LocalImplTrait {
                                    target_type: name.clone(),
                                    trait_name: base_name,
                                    line: child.start_position().row + 1,
                                    test: false,
                                });
                            }
                        }
                    }
                    if let Some(body) = child.child_by_field_name("body") {
                        self.collect_items(body, Some(&name));
                    }
                }
                "method_declaration"
                | "constructor_declaration"
                | "destructor_declaration"
                | "operator_declaration" => {
                    let Some(name) = self
                        .field_text(child, "name")
                        .or_else(|| self.field_text(child, "operator"))
                    else {
                        continue;
                    };
                    let qualified = match container {
                        Some(c) => format!("{c}::{name}"),
                        None => name.clone(),
                    };
                    let attrs = self.collect_attrs(child);
                    let def_idx = self.defs.len();
                    self.defs.push(LocalDef {
                        kind: DefKind::Method,
                        name,
                        qualified,
                        container: container.map(ToOwned::to_owned),
                        line: child.start_position().row + 1,
                        end_line: child.end_position().row + 1,
                        decl_type: self.field_text(child, "returns"),
                        attrs,
                        test: false,
                    });
                    if let Some(init) = find_child_kind(child, "constructor_initializer") {
                        self.visit_body_node(init, def_idx, None, false);
                    }
                    if let Some(body) = child.child_by_field_name("body") {
                        self.visit_body_node(body, def_idx, None, false);
                    }
                }
                "property_declaration" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let qualified = match container {
                        Some(c) => format!("{c}::{name}"),
                        None => name.clone(),
                    };
                    let decl_type = self.field_text(child, "type");
                    let attrs = self.collect_attrs(child);
                    let def_idx = self.defs.len();
                    self.defs.push(LocalDef {
                        kind: DefKind::Property,
                        name,
                        qualified,
                        container: container.map(ToOwned::to_owned),
                        line: child.start_position().row + 1,
                        end_line: child.end_position().row + 1,
                        decl_type,
                        attrs,
                        test: false,
                    });
                    if let Some(accessors) = child.child_by_field_name("accessors") {
                        self.visit_body_node(accessors, def_idx, None, false);
                    }
                    if let Some(val) = child.child_by_field_name("value") {
                        self.visit_body_node(val, def_idx, None, false);
                    }
                }
                "field_declaration" => {
                    let attrs = self.collect_attrs(child);
                    let Some(var_decl) = find_child_kind(child, "variable_declaration") else {
                        continue;
                    };
                    let decl_type = self.field_text(var_decl, "type");
                    let mut vc = var_decl.walk();
                    for vchild in var_decl.children(&mut vc) {
                        if vchild.kind() != "variable_declarator" {
                            continue;
                        }
                        let Some(name) = self.field_text(vchild, "name") else {
                            continue;
                        };
                        let qualified = match container {
                            Some(c) => format!("{c}::{name}"),
                            None => name.clone(),
                        };
                        self.defs.push(LocalDef {
                            kind: DefKind::Field,
                            name,
                            qualified,
                            container: container.map(ToOwned::to_owned),
                            line: child.start_position().row + 1,
                            end_line: child.end_position().row + 1,
                            decl_type: decl_type.clone(),
                            attrs: attrs.clone(),
                            test: false,
                        });
                    }
                }
                "enum_member_declaration" => {
                    let Some(name) = self.field_text(child, "name") else {
                        continue;
                    };
                    let qualified = match container {
                        Some(c) => format!("{c}::{name}"),
                        None => name.clone(),
                    };
                    let attrs = self.collect_attrs(child);
                    self.defs.push(LocalDef {
                        kind: DefKind::Variant,
                        name,
                        qualified,
                        container: container.map(ToOwned::to_owned),
                        line: child.start_position().row + 1,
                        end_line: child.end_position().row + 1,
                        decl_type: None,
                        attrs,
                        test: false,
                    });
                }
                _ => {}
            }
        }
    }

    fn collect_record_positional_params(&mut self, record_node: Node<'_>, record_name: &str) {
        let Some(plist) = find_child_kind(record_node, "parameter_list") else {
            return;
        };
        let mut cursor = plist.walk();
        for ch in plist.children(&mut cursor) {
            if ch.kind() != "parameter" {
                continue;
            }
            let Some(name) = self.field_text(ch, "name") else {
                continue;
            };
            let decl_type = self.field_text(ch, "type");
            let attrs = self.collect_attrs(ch);
            self.defs.push(LocalDef {
                kind: DefKind::Property,
                qualified: format!("{record_name}::{name}"),
                name,
                container: Some(record_name.to_string()),
                line: ch.start_position().row + 1,
                end_line: ch.end_position().row + 1,
                decl_type,
                attrs,
                test: false,
            });
        }
    }

    fn visit_body_node(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        cond_qualifier: Option<&str>,
        is_key_arg: bool,
    ) {
        let line = node.start_position().row + 1;
        match node.kind() {
            "invocation_expression" => {
                self.handle_invocation(node, enclosing_def, cond_qualifier);
                return;
            }
            "conditional_access_expression" => {
                let cond_q = node
                    .child_by_field_name("condition")
                    .map(|c| clip_qualifier(compact_ws(self.node_text(c)), 80));
                if let Some(cond) = node.child_by_field_name("condition") {
                    self.visit_body_node(cond, enclosing_def, None, false);
                }
                let cond_id = node.child_by_field_name("condition").map(|c| c.id());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if Some(ch.id()) != cond_id {
                        self.visit_body_node(ch, enclosing_def, cond_q.as_deref(), false);
                    }
                }
                return;
            }
            "member_binding_expression" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.extract_simple_ident(name_node);
                    if !name.is_empty() {
                        self.occs.push(LocalOcc {
                            kind: OccKind::FieldRead,
                            name,
                            qualifier: cond_qualifier.map(ToOwned::to_owned),
                            key_arg: false,
                            construct_fields: Vec::new(),
                            line,
                            local_enclosing_def: enclosing_def,
                            test: false,
                        });
                    }
                }
                return;
            }
            "member_access_expression" => {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = self.extract_simple_ident(name_node);
                    let qualifier = node
                        .child_by_field_name("expression")
                        .map(|e| clip_qualifier(compact_ws(self.node_text(e)), 80));
                    if !name.is_empty() {
                        let kind = if is_csharp_field_write(node) {
                            OccKind::FieldWrite
                        } else {
                            OccKind::FieldRead
                        };
                        self.occs.push(LocalOcc {
                            kind,
                            name,
                            qualifier,
                            key_arg: false,
                            construct_fields: Vec::new(),
                            line,
                            local_enclosing_def: enclosing_def,
                            test: false,
                        });
                    }
                    self.visit_generic_type_args(name_node, enclosing_def);
                }
                if let Some(expr) = node.child_by_field_name("expression") {
                    self.visit_body_node(expr, enclosing_def, None, false);
                }
                return;
            }
            "element_access_expression" => {
                if let Some(expr) = node.child_by_field_name("expression") {
                    self.visit_body_node(expr, enclosing_def, None, false);
                }
                if let Some(sub) = node.child_by_field_name("subscript") {
                    let mut sc = sub.walk();
                    let mut idx = 0usize;
                    for ch in sub.named_children(&mut sc) {
                        if ch.kind() == "argument" {
                            let mark = idx == 0 && arg_is_string_literal(ch);
                            self.visit_body_node(ch, enclosing_def, None, mark);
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
                    self.occs.push(LocalOcc {
                        kind: OccKind::Construct,
                        name,
                        qualifier: qual,
                        key_arg: false,
                        construct_fields,
                        line,
                        local_enclosing_def: enclosing_def,
                        test: false,
                    });
                }
                if let Some(ty) = node.child_by_field_name("type") {
                    self.visit_generic_type_args(ty, enclosing_def);
                }
                if let Some(args) = node.child_by_field_name("arguments") {
                    self.visit_body_node(args, enclosing_def, None, false);
                }
                if let Some(init) = node.child_by_field_name("initializer") {
                    self.visit_initializer_values(init, enclosing_def);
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
                self.occs.push(LocalOcc {
                    kind: OccKind::Construct,
                    name,
                    qualifier: qual,
                    key_arg: false,
                    construct_fields,
                    line,
                    local_enclosing_def: enclosing_def,
                    test: false,
                });
                if let Some(args) = find_child_kind(node, "argument_list") {
                    self.visit_body_node(args, enclosing_def, None, false);
                }
                if let Some(init) = init_node {
                    self.visit_initializer_values(init, enclosing_def);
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
                        self.occs.push(LocalOcc {
                            kind: OccKind::Pattern,
                            name,
                            qualifier: qual,
                            key_arg: false,
                            construct_fields: fields,
                            line,
                            local_enclosing_def: enclosing_def,
                            test: false,
                        });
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
            }
            "argument" | "parenthesized_expression" => {
                let mut cursor = node.walk();
                for ch in node.children(&mut cursor) {
                    self.visit_body_node(ch, enclosing_def, cond_qualifier, is_key_arg);
                }
                return;
            }
            "string_literal" | "verbatim_string_literal" | "raw_string_literal" => {
                if let Some(val) = self.extract_csharp_string(node) {
                    if is_identifier_like_literal(&val) {
                        self.occs.push(LocalOcc {
                            kind: OccKind::Literal,
                            name: val,
                            qualifier: None,
                            key_arg: is_key_arg,
                            construct_fields: Vec::new(),
                            line,
                            local_enclosing_def: enclosing_def,
                            test: false,
                        });
                    }
                }
                return;
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            self.visit_body_node(ch, enclosing_def, None, false);
        }
    }

    fn handle_invocation(
        &mut self,
        node: Node<'_>,
        enclosing_def: usize,
        cond_qualifier: Option<&str>,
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
                        self.occs.push(LocalOcc {
                            kind: OccKind::Call,
                            name,
                            qualifier,
                            key_arg: false,
                            construct_fields: Vec::new(),
                            line,
                            local_enclosing_def: enclosing_def,
                            test: false,
                        });
                        self.visit_generic_type_args(name_node, enclosing_def);
                    }
                    if let Some(expr) = func.child_by_field_name("expression") {
                        self.visit_body_node(expr, enclosing_def, None, false);
                    }
                }
                "member_binding_expression" => {
                    if let Some(name_node) = func.child_by_field_name("name") {
                        let name = self.extract_simple_ident(name_node);
                        called_name = name.clone();
                        self.occs.push(LocalOcc {
                            kind: OccKind::Call,
                            name,
                            qualifier: cond_qualifier.map(ToOwned::to_owned),
                            key_arg: false,
                            construct_fields: Vec::new(),
                            line,
                            local_enclosing_def: enclosing_def,
                            test: false,
                        });
                        self.visit_generic_type_args(name_node, enclosing_def);
                    }
                }
                "identifier" | "generic_name" => {
                    let name = self.extract_simple_ident(func);
                    called_name = name.clone();
                    self.occs.push(LocalOcc {
                        kind: OccKind::Call,
                        name,
                        qualifier: None,
                        key_arg: false,
                        construct_fields: Vec::new(),
                        line,
                        local_enclosing_def: enclosing_def,
                        test: false,
                    });
                    self.visit_generic_type_args(func, enclosing_def);
                }
                _ => {
                    self.visit_body_node(func, enclosing_def, cond_qualifier, false);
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
                    self.visit_body_node(ch, enclosing_def, None, mark);
                    arg_idx += 1;
                } else {
                    self.visit_body_node(ch, enclosing_def, None, false);
                }
            }
        }
    }

    fn collect_initializer_fields(&self, init: Node<'_>) -> Vec<String> {
        let mut fields = Vec::new();
        let mut cursor = init.walk();
        for ch in init.children(&mut cursor) {
            if ch.kind() == "assignment_expression" {
                if let Some(left) = ch.child_by_field_name("left") {
                    let name = compact_ws(self.node_text(left));
                    if !name.is_empty() {
                        fields.push(name);
                    }
                }
            }
        }
        fields
    }

    fn visit_initializer_values(&mut self, init: Node<'_>, enclosing_def: usize) {
        let mut cursor = init.walk();
        for ch in init.children(&mut cursor) {
            if ch.kind() == "assignment_expression" {
                if let Some(right) = ch.child_by_field_name("right") {
                    self.visit_body_node(right, enclosing_def, None, false);
                }
            } else {
                self.visit_body_node(ch, enclosing_def, None, false);
            }
        }
    }

    fn infer_implicit_new_type(&self, node: Node<'_>) -> Option<(String, Option<String>)> {
        let mut cur = node.parent()?;
        if cur.kind() == "equals_value_clause" {
            cur = cur.parent()?;
        }
        if cur.kind() == "variable_declarator" {
            cur = cur.parent()?;
        }
        if cur.kind() == "variable_declaration" {
            let ty = cur.child_by_field_name("type")?;
            let (name, qual) = self.split_csharp_type(ty);
            if !name.is_empty() && name != "var" {
                return Some((name, qual));
            }
        }
        None
    }

    fn record_csharp_type_use(&mut self, ty_node: Node<'_>, enclosing_def: usize) {
        if matches!(ty_node.kind(), "predefined_type" | "implicit_type") {
            return;
        }
        let (name, qual) = self.split_csharp_type(ty_node);
        if name.is_empty() || name == "var" || name == "dynamic" {
            return;
        }
        let line = ty_node.start_position().row + 1;
        let key = (enclosing_def, line, name.clone(), qual.clone());
        if self.seen_type_uses.insert(key) {
            self.occs.push(LocalOcc {
                kind: OccKind::TypeUse,
                name,
                qualifier: qual,
                key_arg: false,
                construct_fields: Vec::new(),
                line,
                local_enclosing_def: enclosing_def,
                test: false,
            });
        }
        self.visit_generic_type_args(ty_node, enclosing_def);
    }

    fn visit_generic_type_args(&mut self, node: Node<'_>, enclosing_def: usize) {
        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            match ch.kind() {
                "type_argument_list" => {
                    let mut tc = ch.walk();
                    for arg in ch.named_children(&mut tc) {
                        self.record_csharp_type_use(arg, enclosing_def);
                    }
                }
                "generic_name" | "qualified_name" | "nullable_type" | "array_type" => {
                    self.visit_generic_type_args(ch, enclosing_def);
                }
                _ => {}
            }
        }
    }

    fn extract_simple_ident(&self, node: Node<'_>) -> String {
        if node.kind() == "generic_name" {
            if let Some(id) = find_child_kind(node, "identifier") {
                return compact_ws(self.node_text(id));
            }
        }
        compact_ws(self.node_text(node))
    }

    fn split_csharp_type(&self, node: Node<'_>) -> (String, Option<String>) {
        match node.kind() {
            "nullable_type" => {
                let mut c = node.walk();
                if let Some(ch) = node.named_children(&mut c).next() {
                    return self.split_csharp_type(ch);
                }
                (String::new(), None)
            }
            "qualified_name" => {
                let name = node
                    .child_by_field_name("name")
                    .map(|n| self.extract_simple_ident(n))
                    .unwrap_or_default();
                let qual = node
                    .child_by_field_name("qualifier")
                    .map(|q| compact_ws(self.node_text(q)));
                (name, qual)
            }
            "generic_name" | "identifier" => (self.extract_simple_ident(node), None),
            _ => {
                let raw = compact_ws(self.node_text(node));
                let before = raw.split('<').next().unwrap_or(&raw).trim();
                let clean = before.trim_end_matches('?').trim_end_matches("[]");
                if let Some((q, n)) = clean.rsplit_once('.') {
                    (n.to_string(), Some(q.to_string()))
                } else {
                    (clean.to_string(), None)
                }
            }
        }
    }

    fn extract_csharp_string(&self, node: Node<'_>) -> Option<String> {
        extract_csharp_string_node(node, self.bytes)
    }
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
