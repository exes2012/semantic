use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser};

use super::model::{DefKind, ExitCounts, LocalDef, LocalImplTrait, LocalOcc, OccKind};
use super::normalize::compact_ws;
use super::resolve::{
    clip_chars, extract_csharp_string_node, extract_syntactic_type_name, find_child_kind,
    first_named_child,
};

pub(super) struct CSharpExtractor<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) defs: Vec<LocalDef>,
    pub(super) occs: Vec<LocalOcc>,
    pub(super) impl_traits: Vec<LocalImplTrait>,
    pub(super) seen_type_uses: HashSet<(usize, usize, String, Option<String>)>,
    pub(super) local_types: HashMap<String, String>,
    pub(super) nested_scope_depth: usize,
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
        local_types: HashMap::new(),
        nested_scope_depth: 0,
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
    pub(super) fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.bytes).unwrap_or("")
    }

    pub(super) fn field_text(&self, node: Node<'_>, field: &str) -> Option<String> {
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
                        value: None,
                        attrs,
                        exits: ExitCounts::default(),
                        test: false,
                        is_pub: is_cs_pub(child, self.bytes),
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
                        value: None,
                        attrs,
                        exits: ExitCounts::default(),
                        test: false,
                        is_pub: is_cs_pub(child, self.bytes),
                    });
                    self.local_types.clear();
                    let saved_depth = self.nested_scope_depth;
                    self.nested_scope_depth = 0;
                    if let Some(c) = container {
                        self.local_types.insert("this".to_string(), c.to_string());
                    }
                    if let Some(plist) = child.child_by_field_name("parameters") {
                        self.bind_cs_params(plist, container);
                    }
                    if let Some(init) = find_child_kind(child, "constructor_initializer") {
                        self.visit_body_node(init, def_idx, container, None, None, false);
                    }
                    if let Some(body) = child.child_by_field_name("body") {
                        self.visit_body_node(body, def_idx, container, None, None, false);
                    }
                    self.nested_scope_depth = saved_depth;
                    self.local_types.clear();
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
                        value: None,
                        attrs,
                        exits: ExitCounts::default(),
                        test: false,
                        is_pub: is_cs_pub(child, self.bytes),
                    });
                    self.local_types.clear();
                    let saved_depth = self.nested_scope_depth;
                    self.nested_scope_depth = 0;
                    if let Some(c) = container {
                        self.local_types.insert("this".to_string(), c.to_string());
                    }
                    if let Some(accessors) = child.child_by_field_name("accessors") {
                        self.visit_body_node(accessors, def_idx, container, None, None, false);
                    }
                    if let Some(val) = child.child_by_field_name("value") {
                        self.visit_body_node(val, def_idx, container, None, None, false);
                    }
                    self.nested_scope_depth = saved_depth;
                    self.local_types.clear();
                }
                "field_declaration" => {
                    let attrs = self.collect_attrs(child);
                    let is_const = has_cs_modifier(child, self.bytes, "const");
                    let is_static_readonly = has_cs_modifier(child, self.bytes, "static")
                        && has_cs_modifier(child, self.bytes, "readonly");
                    let def_kind = if is_const {
                        DefKind::Const
                    } else if is_static_readonly {
                        DefKind::Static
                    } else {
                        DefKind::Field
                    };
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
                        let value = if is_const || is_static_readonly {
                            self.extract_cs_value(vchild)
                        } else {
                            None
                        };
                        let qualified = match container {
                            Some(c) => format!("{c}::{name}"),
                            None => name.clone(),
                        };
                        self.defs.push(LocalDef {
                            kind: def_kind,
                            name,
                            qualified,
                            container: container.map(ToOwned::to_owned),
                            line: child.start_position().row + 1,
                            end_line: child.end_position().row + 1,
                            decl_type: decl_type.clone(),
                            value,
                            attrs: attrs.clone(),
                            exits: ExitCounts::default(),
                            test: false,
                            is_pub: is_cs_pub(child, self.bytes),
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
                    let value = self
                        .field_text(child, "value")
                        .map(|s| clip_chars(&s, 120))
                        .or_else(|| self.extract_cs_value(child));
                    self.defs.push(LocalDef {
                        kind: DefKind::Variant,
                        name,
                        qualified,
                        container: container.map(ToOwned::to_owned),
                        line: child.start_position().row + 1,
                        end_line: child.end_position().row + 1,
                        decl_type: None,
                        value,
                        attrs,
                        exits: ExitCounts::default(),
                        test: false,
                        is_pub: true,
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
                value: None,
                attrs,
                exits: ExitCounts::default(),
                test: false,
                is_pub: true,
            });
        }
    }

    pub(super) fn bind_cs_params(&mut self, plist: Node<'_>, container: Option<&str>) {
        let mut cursor = plist.walk();
        for ch in plist.children(&mut cursor) {
            if ch.kind() != "parameter" {
                continue;
            }
            let Some(name) = self.field_text(ch, "name") else {
                continue;
            };
            if let Some(ty) = ch
                .child_by_field_name("type")
                .and_then(|t| extract_syntactic_type_name(&compact_ws(self.node_text(t)), container))
            {
                self.local_types.insert(name, ty);
            } else {
                self.local_types.remove(&name);
            }
        }
    }

    pub(super) fn collect_initializer_fields(&self, init: Node<'_>) -> Vec<String> {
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

    pub(super) fn infer_implicit_new_type(&self, node: Node<'_>) -> Option<(String, Option<String>)> {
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

    fn extract_cs_value(&self, node: Node<'_>) -> Option<String> {
        let rhs = if let Some(eq) = find_child_kind(node, "equals_value_clause") {
            let mut c = eq.walk();
            let found = eq
                .named_children(&mut c)
                .find(|ch| !matches!(ch.kind(), "comment"))
                .or_else(|| first_named_child(eq));
            found?
        } else {
            let mut c = node.walk();
            let mut saw_eq = false;
            let mut found = None;
            for ch in node.children(&mut c) {
                if ch.kind() == "=" {
                    saw_eq = true;
                } else if saw_eq && ch.is_named() && ch.kind() != "comment" {
                    found = Some(ch);
                    break;
                }
            }
            found?
        };
        let txt = compact_ws(self.node_text(rhs));
        (!txt.is_empty()).then(|| clip_chars(&txt, 120))
    }

    pub(super) fn record_screaming_use(
        &mut self,
        enclosing_def: usize,
        line: usize,
        name: String,
        qualifier: Option<String>,
    ) {
        let key = (enclosing_def, line, name.clone(), qualifier.clone());
        if self.seen_type_uses.insert(key) {
            self.occs.push(LocalOcc::simple(
                OccKind::TypeUse,
                name,
                qualifier,
                line,
                enclosing_def,
                false,
            ));
        }
    }

    pub(super) fn record_csharp_type_use(&mut self, ty_node: Node<'_>, enclosing_def: usize) {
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
            self.occs.push(LocalOcc::simple(
                OccKind::TypeUse,
                name,
                qual,
                line,
                enclosing_def,
                false,
            ));
        }
        self.visit_generic_type_args(ty_node, enclosing_def);
    }

    pub(super) fn visit_generic_type_args(&mut self, node: Node<'_>, enclosing_def: usize) {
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

    pub(super) fn extract_simple_ident(&self, node: Node<'_>) -> String {
        if node.kind() == "generic_name" {
            if let Some(id) = find_child_kind(node, "identifier") {
                return compact_ws(self.node_text(id));
            }
        }
        compact_ws(self.node_text(node))
    }

    pub(super) fn split_csharp_type(&self, node: Node<'_>) -> (String, Option<String>) {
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

    pub(super) fn extract_csharp_string(&self, node: Node<'_>) -> Option<String> {
        extract_csharp_string_node(node, self.bytes)
    }
}

fn is_cs_pub(node: Node<'_>, bytes: &[u8]) -> bool {
    has_cs_modifier(node, bytes, "public") || has_cs_modifier(node, bytes, "internal")
}

fn has_cs_modifier(node: Node<'_>, bytes: &[u8], kw: &str) -> bool {
    let mut c = node.walk();
    let found = node
        .children(&mut c)
        .any(|ch| ch.kind() == "modifier" && compact_ws(ch.utf8_text(bytes).unwrap_or("")) == kw);
    found
}
