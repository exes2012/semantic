use std::collections::{HashMap, HashSet};

use tree_sitter::{Node, Parser};

use super::model::{DefKind, ExitCounts, LocalDef, LocalImplTrait, LocalOcc};
use super::normalize::{compact_ws, is_screaming_case};
use super::resolve::{clip_chars, extract_syntactic_type_name, find_child_kind, first_named_child};

pub(super) struct TsExtractor<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) file_test: bool,
    pub(super) defs: Vec<LocalDef>,
    pub(super) occs: Vec<LocalOcc>,
    pub(super) impl_traits: Vec<LocalImplTrait>,
    pub(super) seen_type_uses: HashSet<(usize, usize, String, Option<String>)>,
    pub(super) local_types: HashMap<String, String>,
    pub(super) class_field_types: HashMap<(String, String), String>,
    pub(super) nested_scope_depth: usize,
}

/// Extracts TypeScript/JavaScript definitions, occurrences, and heritage impls using `tree-sitter-typescript`.
/// Returns `(defs, occs, impl_traits, had_parse_error)`.
pub(super) fn extract_ts_file_full(
    file: &str,
    source: &str,
    is_tsx: bool,
) -> (Vec<LocalDef>, Vec<LocalOcc>, Vec<LocalImplTrait>, bool) {
    let mut parser = Parser::new();
    let lang = if is_tsx {
        tree_sitter_typescript::LANGUAGE_TSX.into()
    } else {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
    };
    if let Err(err) = parser.set_language(&lang) {
        eprintln!("[investigate] tree-sitter-typescript init failed for '{file}': {err}");
        return (Vec::new(), Vec::new(), Vec::new(), true);
    }
    let Some(tree) = parser.parse(source, None) else {
        eprintln!("[investigate] tree-sitter-typescript parse returned None for '{file}'");
        return (Vec::new(), Vec::new(), Vec::new(), true);
    };

    let root = tree.root_node();
    let had_error = root.has_error();
    let mut ext = TsExtractor {
        bytes: source.as_bytes(),
        file_test: is_ts_test_file(file),
        defs: Vec::new(),
        occs: Vec::new(),
        impl_traits: Vec::new(),
        seen_type_uses: HashSet::new(),
        local_types: HashMap::new(),
        class_field_types: HashMap::new(),
        nested_scope_depth: 0,
    };
    ext.collect_items(root, None, false, &[]);
    (ext.defs, ext.occs, ext.impl_traits, had_error)
}

/// Returns `true` when `rel_path` is a TypeScript/JavaScript test file or under a test directory.
pub(super) fn is_ts_test_file(rel_path: &str) -> bool {
    let lower = rel_path.replace('\\', "/").to_ascii_lowercase();
    let file_name = lower.rsplit('/').next().unwrap_or(&lower);
    let stem = file_name
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(file_name);
    if stem.ends_with(".spec") || stem.ends_with(".test") {
        return true;
    }
    lower.split('/').any(|seg| {
        matches!(
            seg,
            "test" | "tests" | "__tests__" | "__mocks__" | "spec" | "specs" | "e2e"
        )
    })
}

pub(super) fn unwrap_ts_expr(mut node: Node<'_>) -> Node<'_> {
    while matches!(
        node.kind(),
        "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression"
            | "type_assertion"
    ) {
        if let Some(inner) = first_named_child(node) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

pub(super) fn extract_ts_string_node(node: Node<'_>, bytes: &[u8]) -> Option<String> {
    let raw = node.utf8_text(bytes).ok()?;
    match node.kind() {
        "string" => {
            if raw.len() >= 2
                && ((raw.starts_with('"') && raw.ends_with('"'))
                    || (raw.starts_with('\'') && raw.ends_with('\'')))
            {
                Some(raw[1..raw.len() - 1].to_string())
            } else {
                None
            }
        }
        "template_string" => {
            let mut c = node.walk();
            let has_sub = node
                .children(&mut c)
                .any(|ch| ch.kind() == "template_substitution");
            if has_sub || raw.len() < 2 || !raw.starts_with('`') || !raw.ends_with('`') {
                return None;
            }
            Some(raw[1..raw.len() - 1].to_string())
        }
        _ => None,
    }
}

impl<'a> TsExtractor<'a> {
    pub(super) fn node_text(&self, node: Node<'_>) -> &'a str {
        node.utf8_text(self.bytes).unwrap_or("")
    }

    pub(super) fn field_text(&self, node: Node<'_>, field: &str) -> Option<String> {
        let child = node.child_by_field_name(field)?;
        let txt = compact_ws(self.node_text(child));
        (!txt.is_empty()).then_some(txt)
    }

    pub(super) fn extract_type_annotation(&self, node: Node<'_>, field: &str) -> Option<String> {
        let raw = self.field_text(node, field)?;
        let clean = raw.strip_prefix(':').unwrap_or(&raw).trim();
        (!clean.is_empty()).then(|| clean.to_string())
    }

    fn collect_child_decorators(&self, node: Node<'_>) -> Vec<String> {
        let mut out = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "decorator" {
                let txt = compact_ws(self.node_text(ch));
                if !txt.is_empty() {
                    out.push(txt);
                }
            }
        }
        out
    }

    fn extract_prop_name(&self, node: Node<'_>) -> Option<String> {
        let name_node = node.child_by_field_name("name")?;
        let raw = compact_ws(self.node_text(name_node));
        if raw.is_empty() {
            return None;
        }
        if name_node.kind() == "string" {
            return extract_ts_string_node(name_node, self.bytes).filter(|s| !s.is_empty());
        }
        Some(raw)
    }

    #[allow(clippy::too_many_arguments)]
    fn push_def(
        &mut self,
        kind: DefKind,
        name: String,
        container: Option<&str>,
        line: usize,
        end_line: usize,
        decl_type: Option<String>,
        value: Option<String>,
        attrs: Vec<String>,
        is_pub: bool,
    ) -> usize {
        let qualified = match container {
            Some(c) => format!("{c}::{name}"),
            None => name.clone(),
        };
        let idx = self.defs.len();
        self.defs.push(LocalDef {
            kind,
            name,
            qualified,
            container: container.map(ToOwned::to_owned),
            line,
            end_line,
            decl_type,
            value,
            attrs,
            exits: ExitCounts::default(),
            test: self.file_test,
            is_pub,
        });
        idx
    }

    fn collect_items(
        &mut self,
        parent_node: Node<'_>,
        container: Option<&str>,
        is_exported: bool,
        inherited_decorators: &[String],
    ) {
        let mut cursor = parent_node.walk();
        let mut pending_decorators: Vec<String> = inherited_decorators.to_vec();

        for child in parent_node.children(&mut cursor) {
            if !child.is_named() {
                continue;
            }
            match child.kind() {
                "decorator" => {
                    let txt = compact_ws(self.node_text(child));
                    if !txt.is_empty() {
                        pending_decorators.push(txt);
                    }
                    continue;
                }
                "comment" | "hash_bang_line" => continue,
                _ => {}
            }

            let decs = std::mem::take(&mut pending_decorators);
            self.handle_item(child, container, is_exported, decs);
        }
    }

    fn handle_item(
        &mut self,
        child: Node<'_>,
        container: Option<&str>,
        is_exported: bool,
        mut decs: Vec<String>,
    ) {
        match child.kind() {
            "export_statement" => {
                self.collect_items(child, container, true, &decs);
            }
            "ambient_declaration" => {
                self.collect_items(child, container, is_exported, &decs);
            }
            "internal_module" | "module" => {
                if let Some(body) = child.child_by_field_name("body") {
                    self.collect_items(body, container, is_exported, &[]);
                }
            }
            "class_declaration" | "abstract_class_declaration" => {
                let Some(name) = self.field_text(child, "name") else {
                    return;
                };
                decs.extend(self.collect_child_decorators(child));
                self.push_def(
                    DefKind::Class,
                    name.clone(),
                    container,
                    child.start_position().row + 1,
                    child.end_position().row + 1,
                    None,
                    None,
                    decs,
                    is_exported,
                );
                self.collect_class_heritage(child, &name);
                if let Some(body) = child.child_by_field_name("body") {
                    self.collect_class_members(body, &name, is_exported);
                }
            }
            "interface_declaration" => {
                let Some(name) = self.field_text(child, "name") else {
                    return;
                };
                self.push_def(
                    DefKind::Interface,
                    name.clone(),
                    container,
                    child.start_position().row + 1,
                    child.end_position().row + 1,
                    None,
                    None,
                    decs,
                    is_exported,
                );
                if let Some(ext) = find_child_kind(child, "extends_type_clause") {
                    self.record_heritage_types(ext, &name);
                }
                if let Some(body) = child.child_by_field_name("body") {
                    self.collect_object_type_members(body, &name, is_exported);
                }
            }
            "type_alias_declaration" => {
                let Some(name) = self.field_text(child, "name") else {
                    return;
                };
                let val_node = child.child_by_field_name("value");
                let decl_type = val_node
                    .filter(|v| v.kind() != "object_type")
                    .map(|v| clip_chars(&compact_ws(self.node_text(v)), 120));
                self.push_def(
                    DefKind::TypeAlias,
                    name.clone(),
                    container,
                    child.start_position().row + 1,
                    child.end_position().row + 1,
                    decl_type,
                    None,
                    decs,
                    is_exported,
                );
                if let Some(v) = val_node.filter(|n| n.kind() == "object_type") {
                    self.collect_object_type_members(v, &name, is_exported);
                }
            }
            "enum_declaration" => {
                let Some(name) = self.field_text(child, "name") else {
                    return;
                };
                self.push_def(
                    DefKind::Enum,
                    name.clone(),
                    container,
                    child.start_position().row + 1,
                    child.end_position().row + 1,
                    None,
                    None,
                    decs,
                    is_exported,
                );
                if let Some(body) = child.child_by_field_name("body") {
                    self.collect_enum_members(body, &name, is_exported);
                }
            }
            "function_declaration" | "generator_function_declaration" => {
                let Some(name) = self.field_text(child, "name") else {
                    return;
                };
                let decl_type = self.extract_type_annotation(child, "return_type");
                let def_idx = self.push_def(
                    DefKind::Fn,
                    name,
                    container,
                    child.start_position().row + 1,
                    child.end_position().row + 1,
                    decl_type,
                    None,
                    decs,
                    is_exported,
                );
                self.extract_callable_body(child, child, def_idx, container);
            }
            "lexical_declaration" | "variable_declaration" => {
                self.collect_top_level_vars(child, container, is_exported);
            }
            _ => {}
        }
    }

    fn collect_top_level_vars(
        &mut self,
        decl_node: Node<'_>,
        container: Option<&str>,
        is_exported: bool,
    ) {
        let is_const =
            decl_node.kind() == "lexical_declaration" && has_ts_token(decl_node, "const");
        let mut c = decl_node.walk();
        for ch in decl_node.children(&mut c) {
            if ch.kind() != "variable_declarator" {
                continue;
            }
            let Some(name_node) = ch.child_by_field_name("name") else {
                continue;
            };
            if name_node.kind() != "identifier" {
                continue;
            }
            let name = compact_ws(self.node_text(name_node));
            if name.is_empty() {
                continue;
            }

            let val_node = ch.child_by_field_name("value").map(unwrap_ts_expr);
            if let Some(fn_node) = val_node.filter(|v| {
                matches!(
                    v.kind(),
                    "arrow_function" | "function_expression" | "generator_function"
                )
            }) {
                let decl_type = self
                    .extract_type_annotation(fn_node, "return_type")
                    .or_else(|| self.extract_type_annotation(ch, "type"));
                let def_idx = self.push_def(
                    DefKind::Fn,
                    name,
                    container,
                    ch.start_position().row + 1,
                    fn_node.end_position().row + 1,
                    decl_type,
                    None,
                    Vec::new(),
                    is_exported,
                );
                self.extract_callable_body(fn_node, fn_node, def_idx, container);
                continue;
            }

            if is_screaming_case(&name) || (is_exported && is_const) {
                let decl_type = self.extract_type_annotation(ch, "type");
                let value = self
                    .field_text(ch, "value")
                    .map(|s| clip_chars(&s, 60));
                let kind = if is_const {
                    DefKind::Const
                } else {
                    DefKind::Static
                };
                self.push_def(
                    kind,
                    name,
                    container,
                    ch.start_position().row + 1,
                    ch.end_position().row + 1,
                    decl_type,
                    value,
                    Vec::new(),
                    is_exported,
                );
            }
        }
    }

    fn collect_class_members(&mut self, body: Node<'_>, class_name: &str, class_exported: bool) {
        let mut cursor = body.walk();
        let mut pending_decorators: Vec<String> = Vec::new();

        for child in body.children(&mut cursor) {
            if !child.is_named() {
                continue;
            }
            match child.kind() {
                "decorator" => {
                    let txt = compact_ws(self.node_text(child));
                    if !txt.is_empty() {
                        pending_decorators.push(txt);
                    }
                    continue;
                }
                "comment" => continue,
                _ => {}
            }

            let mut attrs = std::mem::take(&mut pending_decorators);
            match child.kind() {
                "public_field_definition" => {
                    attrs.extend(self.collect_child_decorators(child));
                    let Some(name) = self.extract_prop_name(child) else {
                        continue;
                    };
                    let val_node = child.child_by_field_name("value").map(unwrap_ts_expr);
                    if let Some(fn_node) = val_node.filter(|v| {
                        matches!(
                            v.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                    }) {
                        let decl_type = self
                            .extract_type_annotation(fn_node, "return_type")
                            .or_else(|| self.extract_type_annotation(child, "type"));
                        let member_pub =
                            class_exported && !has_ts_private_or_protected(child, self.bytes);
                        let def_idx = self.push_def(
                            DefKind::Method,
                            name,
                            Some(class_name),
                            child.start_position().row + 1,
                            fn_node.end_position().row + 1,
                            decl_type,
                            None,
                            attrs,
                            member_pub,
                        );
                        self.extract_callable_body(fn_node, fn_node, def_idx, Some(class_name));
                        continue;
                    }

                    let decl_type = self.extract_type_annotation(child, "type");
                    if let Some(base) = decl_type
                        .as_deref()
                        .and_then(|dt| extract_syntactic_type_name(dt, Some(class_name)))
                        .or_else(|| val_node.and_then(|v| self.infer_init_type_name(v, Some(class_name))))
                    {
                        self.class_field_types
                            .insert((class_name.to_string(), name.clone()), base);
                    }
                    let member_pub =
                        class_exported && !has_ts_private_or_protected(child, self.bytes);
                    self.push_def(
                        DefKind::Field,
                        name,
                        Some(class_name),
                        child.start_position().row + 1,
                        child.end_position().row + 1,
                        decl_type,
                        None,
                        attrs,
                        member_pub,
                    );
                }
                "method_definition" | "abstract_method_signature" | "method_signature" => {
                    attrs.extend(self.collect_child_decorators(child));
                    let Some(name) = self.extract_prop_name(child) else {
                        continue;
                    };
                    let decl_type = self.extract_type_annotation(child, "return_type");
                    let member_pub =
                        class_exported && !has_ts_private_or_protected(child, self.bytes);
                    let def_idx = self.push_def(
                        DefKind::Method,
                        name.clone(),
                        Some(class_name),
                        child.start_position().row + 1,
                        child.end_position().row + 1,
                        decl_type,
                        None,
                        attrs,
                        member_pub,
                    );
                    if name == "constructor" {
                        if let Some(plist) = child.child_by_field_name("parameters") {
                            self.collect_ctor_param_fields(plist, class_name, class_exported);
                        }
                    }
                    self.extract_callable_body(child, child, def_idx, Some(class_name));
                }
                _ => {}
            }
        }
    }

    fn collect_ctor_param_fields(
        &mut self,
        plist: Node<'_>,
        class_name: &str,
        class_exported: bool,
    ) {
        let mut c = plist.walk();
        for ch in plist.children(&mut c) {
            if !matches!(ch.kind(), "required_parameter" | "optional_parameter") {
                continue;
            }
            let has_prop_mod = find_child_kind(ch, "accessibility_modifier").is_some()
                || has_ts_token(ch, "readonly");
            if !has_prop_mod {
                continue;
            }
            let Some(pat) = ch
                .child_by_field_name("pattern")
                .or_else(|| ch.child_by_field_name("name"))
            else {
                continue;
            };
            if pat.kind() != "identifier" {
                continue;
            }
            let name = compact_ws(self.node_text(pat));
            if name.is_empty() {
                continue;
            }
            let decl_type = self.extract_type_annotation(ch, "type");
            let attrs = self.collect_child_decorators(ch);
            if let Some(base) = decl_type
                .as_deref()
                .and_then(|dt| extract_syntactic_type_name(dt, Some(class_name)))
            {
                self.class_field_types
                    .insert((class_name.to_string(), name.clone()), base);
            }
            let member_pub = class_exported && !has_ts_private_or_protected(ch, self.bytes);
            self.push_def(
                DefKind::Field,
                name,
                Some(class_name),
                ch.start_position().row + 1,
                ch.end_position().row + 1,
                decl_type,
                None,
                attrs,
                member_pub,
            );
        }
    }

    fn collect_object_type_members(&mut self, body: Node<'_>, owner: &str, owner_exported: bool) {
        let mut c = body.walk();
        for child in body.children(&mut c) {
            match child.kind() {
                "property_signature" => {
                    let Some(name) = self.extract_prop_name(child) else {
                        continue;
                    };
                    let decl_type = self.extract_type_annotation(child, "type");
                    self.push_def(
                        DefKind::Field,
                        name,
                        Some(owner),
                        child.start_position().row + 1,
                        child.end_position().row + 1,
                        decl_type,
                        None,
                        Vec::new(),
                        owner_exported,
                    );
                }
                "method_signature" => {
                    let Some(name) = self.extract_prop_name(child) else {
                        continue;
                    };
                    let decl_type = self.extract_type_annotation(child, "return_type");
                    self.push_def(
                        DefKind::Method,
                        name,
                        Some(owner),
                        child.start_position().row + 1,
                        child.end_position().row + 1,
                        decl_type,
                        None,
                        Vec::new(),
                        owner_exported,
                    );
                }
                _ => {}
            }
        }
    }

    fn collect_enum_members(&mut self, body: Node<'_>, enum_name: &str, enum_exported: bool) {
        let mut c = body.walk();
        for child in body.children(&mut c) {
            match child.kind() {
                "property_identifier" => {
                    let name = compact_ws(self.node_text(child));
                    if !name.is_empty() {
                        self.push_def(
                            DefKind::Variant,
                            name,
                            Some(enum_name),
                            child.start_position().row + 1,
                            child.end_position().row + 1,
                            None,
                            None,
                            Vec::new(),
                            enum_exported,
                        );
                    }
                }
                "enum_assignment" => {
                    let Some(name) = self.extract_prop_name(child) else {
                        continue;
                    };
                    let value = self.field_text(child, "value").map(|s| clip_chars(&s, 120));
                    self.push_def(
                        DefKind::Variant,
                        name,
                        Some(enum_name),
                        child.start_position().row + 1,
                        child.end_position().row + 1,
                        None,
                        value,
                        Vec::new(),
                        enum_exported,
                    );
                }
                _ => {}
            }
        }
    }

    fn collect_class_heritage(&mut self, class_node: Node<'_>, class_name: &str) {
        let Some(heritage) = find_child_kind(class_node, "class_heritage") else {
            return;
        };
        let mut hc = heritage.walk();
        for ch in heritage.children(&mut hc) {
            if matches!(ch.kind(), "extends_clause" | "implements_clause") {
                self.record_heritage_types(ch, class_name);
            }
        }
    }

    fn record_heritage_types(&mut self, clause: Node<'_>, target_type: &str) {
        let line = clause.start_position().row + 1;
        let mut c = clause.walk();
        for ch in clause.named_children(&mut c) {
            if ch.kind() == "type_arguments" {
                continue;
            }
            let (trait_name, _) = self.split_ts_type_node(ch);
            if !trait_name.is_empty() {
                self.impl_traits.push(LocalImplTrait {
                    target_type: target_type.to_string(),
                    trait_name,
                    line,
                    test: self.file_test,
                });
            }
        }
    }

    fn extract_callable_body(
        &mut self,
        sig_node: Node<'_>,
        body_owner: Node<'_>,
        def_idx: usize,
        container: Option<&str>,
    ) {
        let saved_locals = std::mem::take(&mut self.local_types);
        let saved_depth = self.nested_scope_depth;
        self.nested_scope_depth = 0;

        if let Some(c) = container {
            self.local_types.insert("this".to_string(), c.to_string());
        }
        if let Some(plist) = sig_node.child_by_field_name("parameters") {
            self.bind_ts_params(plist, container);
            self.record_ts_type_uses_in(plist, def_idx);
        } else if let Some(single) = sig_node.child_by_field_name("parameter") {
            let ident = compact_ws(self.node_text(single));
            if !ident.is_empty() {
                self.local_types.remove(&ident);
            }
        }
        if let Some(ret) = sig_node.child_by_field_name("return_type") {
            self.record_ts_type_uses_in(ret, def_idx);
        }
        if let Some(body) = body_owner.child_by_field_name("body") {
            self.visit_body_node(body, def_idx, container, false);
        }

        self.nested_scope_depth = saved_depth;
        self.local_types = saved_locals;
    }

    pub(super) fn bind_ts_params(&mut self, plist: Node<'_>, container: Option<&str>) {
        let mut c = plist.walk();
        for ch in plist.children(&mut c) {
            if !matches!(ch.kind(), "required_parameter" | "optional_parameter") {
                continue;
            }
            let Some(pat) = ch
                .child_by_field_name("pattern")
                .or_else(|| ch.child_by_field_name("name"))
            else {
                continue;
            };
            if pat.kind() != "identifier" {
                continue;
            }
            let ident = compact_ws(self.node_text(pat));
            if ident.is_empty() {
                continue;
            }
            if let Some(ty) = self
                .extract_type_annotation(ch, "type")
                .and_then(|dt| extract_syntactic_type_name(&dt, container))
            {
                self.local_types.insert(ident, ty);
            } else {
                self.local_types.remove(&ident);
            }
        }
    }
}

fn has_ts_private_or_protected(node: Node<'_>, bytes: &[u8]) -> bool {
    let mut c = node.walk();
    let found = node.children(&mut c).any(|ch| {
        ch.kind() == "accessibility_modifier"
            && matches!(
                compact_ws(ch.utf8_text(bytes).unwrap_or("")).as_str(),
                "private" | "protected"
            )
    });
    found
}

fn has_ts_token(node: Node<'_>, tok: &str) -> bool {
    let mut c = node.walk();
    let found = node.children(&mut c).any(|ch| ch.kind() == tok);
    found
}
