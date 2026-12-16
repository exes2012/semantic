use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::Value;
use tree_sitter::{Node, Parser};

use crate::routing::split_file_symbol;

use super::model::{Def, DefKind, IndexStats};
use super::normalize::compact_ws;
use super::{normalize_ident, FactIndex};

pub(super) const DEFAULT_BUDGET: usize = 2_000;
pub(super) const MIN_BUDGET: usize = 300;
pub(super) const MAX_BUDGET: usize = 32_000;

pub(super) fn param_usize(params: &Value, key: &str) -> Option<usize> {
    params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)))
        .and_then(|v| {
            v.as_u64()
                .map(|n| n as usize)
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<usize>().ok()))
        })
}

pub(super) fn param_bool(params: &Value, key: &str) -> Option<bool> {
    params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)))
        .and_then(|v| {
            v.as_bool().or_else(|| {
                v.as_str().and_then(|s| match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" => Some(true),
                    "false" | "0" | "no" => Some(false),
                    _ => None,
                })
            })
        })
}

pub(super) fn param_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .or_else(|| {
            params
                .get("arguments")
                .and_then(|a| a.get(key))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn param_string_list(params: &Value, key: &str) -> Option<Vec<String>> {
    let val = params
        .get(key)
        .or_else(|| params.get("arguments").and_then(|a| a.get(key)))?;
    match val {
        Value::Array(arr) => {
            let items: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect();
            Some(items)
        }
        Value::String(s) => {
            let items: Vec<String> = s
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(ToString::to_string)
                .collect();
            Some(items)
        }
        _ => None,
    }
}

pub(super) fn extract_targets_param(
    params: &Value,
    view: &str,
    min: usize,
    max: usize,
    allow_single_target: bool,
) -> Result<Vec<String>, String> {
    if let Some(arr) = params
        .get("targets")
        .or_else(|| params.get("arguments").and_then(|a| a.get("targets")))
        .and_then(Value::as_array)
    {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(format!(
                    "view='{view}' `targets` entries must be non-empty strings."
                ));
            };
            out.push(s.to_string());
        }
        if !(min..=max).contains(&out.len()) {
            return Err(format!(
                "view='{view}' requires {min} to {max} targets (got {}).",
                out.len()
            ));
        }
        return Ok(out);
    }

    if allow_single_target {
        if let Some(single) = param_str(params, "target") {
            return Ok(vec![single.to_string()]);
        }
    }

    Err(format!(
        "view='{view}' requires `targets` array with {min} to {max} items."
    ))
}

pub(super) fn def_kind_label(kind: DefKind) -> &'static str {
    match kind {
        DefKind::Fn => "Fn",
        DefKind::Method => "Method",
        DefKind::Struct => "Struct",
        DefKind::Enum => "Enum",
        DefKind::Union => "Union",
        DefKind::Trait => "Trait",
        DefKind::Class => "Class",
        DefKind::Interface => "Interface",
        DefKind::Record => "Record",
        DefKind::Field => "Field",
        DefKind::Property => "Property",
        DefKind::Variant => "Variant",
        DefKind::Const => "Const",
        DefKind::Static => "Static",
        DefKind::Macro => "Macro",
        DefKind::TypeAlias => "TypeAlias",
    }
}

pub(super) fn is_type_def_kind(kind: DefKind) -> bool {
    matches!(
        kind,
        DefKind::Struct
            | DefKind::Enum
            | DefKind::Union
            | DefKind::Trait
            | DefKind::Class
            | DefKind::Interface
            | DefKind::Record
            | DefKind::TypeAlias
    )
}

pub(super) fn is_callable_def_kind(kind: DefKind) -> bool {
    matches!(kind, DefKind::Fn | DefKind::Method)
}

/// Resolves `raw_target` (`Sym`, `Type::method`, `Type.Method`, or `file::Sym`) against `index`.
pub(super) fn resolve_defs_on_index<'a>(
    index: &'a FactIndex,
    raw_target: &str,
    kind_filter: fn(DefKind) -> bool,
    exclude_tests: bool,
) -> Vec<&'a Def> {
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if let Some((file_part, sym_part)) = split_file_symbol(trimmed) {
        return resolve_file_symbol_defs(index, file_part, sym_part, kind_filter, exclude_tests);
    }

    let mut out: Vec<&Def> = index
        .defs_by_name(trimmed)
        .into_iter()
        .filter(|d| kind_filter(d.kind) && (!exclude_tests || !d.test))
        .collect();

    if out.is_empty() && trimmed.contains('.') {
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() >= 2 {
            let tail_q = format!("{}::{}", parts[parts.len() - 2], parts[parts.len() - 1]);
            out = index
                .defs_by_name(&tail_q)
                .into_iter()
                .filter(|d| kind_filter(d.kind) && (!exclude_tests || !d.test))
                .collect();
        }
    }

    dedup_defs(&mut out);
    out
}

fn resolve_file_symbol_defs<'a>(
    index: &'a FactIndex,
    file_part: &str,
    sym_part: &str,
    kind_filter: fn(DefKind) -> bool,
    exclude_tests: bool,
) -> Vec<&'a Def> {
    let norm_file = file_part.trim().replace('\\', "/");
    let norm_file = norm_file.strip_prefix("./").unwrap_or(&norm_file);
    let sym_trim = sym_part.trim();
    let sym_colon = sym_trim.replace('.', "::");

    let mut exact_file: Vec<&Def> = Vec::new();
    let mut suffix_file: Vec<&Def> = Vec::new();
    for d in index.defs() {
        if !kind_filter(d.kind) || (exclude_tests && d.test) {
            continue;
        }
        if d.file.eq_ignore_ascii_case(norm_file) {
            exact_file.push(d);
        } else if d
            .file
            .to_ascii_lowercase()
            .ends_with(&format!("/{}", norm_file.to_ascii_lowercase()))
        {
            suffix_file.push(d);
        }
    }

    let candidates = if !exact_file.is_empty() {
        exact_file
    } else {
        suffix_file
    };

    let mut qual_hits = Vec::new();
    let mut name_hits = Vec::new();
    for d in candidates {
        let short_q = d.container.as_ref().map(|c| format!("{c}::{}", d.name));
        if d.qualified == sym_trim
            || d.qualified == sym_colon
            || short_q.as_deref() == Some(sym_trim)
            || short_q.as_deref() == Some(sym_colon.as_str())
        {
            qual_hits.push(d);
        } else if d.name == sym_trim {
            name_hits.push(d);
        }
    }

    let mut out = if !qual_hits.is_empty() {
        qual_hits
    } else {
        name_hits
    };
    dedup_defs(&mut out);
    out
}

fn dedup_defs(defs: &mut Vec<&Def>) {
    let mut seen = HashSet::with_capacity(defs.len());
    defs.retain(|d| seen.insert(d.id));
}

/// Returns up to `limit` nearest indexed definition names for "not found" diagnostics.
pub(super) fn suggest_nearest_defs(
    index: &FactIndex,
    raw_target: &str,
    kind_filter: fn(DefKind) -> bool,
    exclude_tests: bool,
    limit: usize,
) -> Vec<String> {
    let sym = match split_file_symbol(raw_target.trim()) {
        Some((_, s)) => s.trim(),
        None => raw_target.trim(),
    };
    let tail = sym
        .rsplit_once("::")
        .or_else(|| sym.rsplit_once('.'))
        .map(|(_, r)| r)
        .unwrap_or(sym);
    if tail.is_empty() {
        return Vec::new();
    }

    let q_lower = tail.to_ascii_lowercase();
    let q_norm = normalize_ident(tail);
    let q_tokens: HashSet<&str> = q_norm.split('_').filter(|t| !t.is_empty()).collect();
    let max_edit = (q_lower.chars().count() / 3).clamp(1, 3);

    let mut scored: Vec<(u8, usize, String, String)> = Vec::new();
    for d in index.defs() {
        if !kind_filter(d.kind) || (exclude_tests && d.test) {
            continue;
        }
        let name_lower = d.name.to_ascii_lowercase();
        let qual_lower = d.qualified.to_ascii_lowercase();
        let norm = normalize_ident(&d.name);

        let dist = levenshtein(&q_lower, &name_lower);
        let tier = if name_lower == q_lower || qual_lower == q_lower {
            0
        } else if !q_norm.is_empty() && norm == q_norm {
            1
        } else if name_lower.starts_with(&q_lower)
            || (!q_norm.is_empty() && norm.starts_with(&q_norm))
        {
            2
        } else if name_lower.contains(&q_lower)
            || q_lower.contains(&name_lower)
            || (!q_norm.is_empty() && (norm.contains(&q_norm) || q_norm.contains(&norm)))
        {
            3
        } else {
            let shared_toks = if !q_tokens.is_empty() {
                norm.split('_')
                    .filter(|t| !t.is_empty() && q_tokens.contains(t))
                    .count()
            } else {
                0
            };
            if shared_toks > 0 || dist <= max_edit {
                4
            } else {
                continue;
            }
        };

        let label = if d.container.is_some() && !is_type_def_kind(d.kind) {
            d.qualified.clone()
        } else {
            d.name.clone()
        };
        scored.push((tier, dist, label.clone(), label));
    }

    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.len().cmp(&b.2.len()))
            .then_with(|| a.2.cmp(&b.2))
    });

    let mut out = Vec::with_capacity(limit);
    let mut seen = HashSet::new();
    for (_, _, _, label) in scored {
        if seen.insert(label.clone()) {
            out.push(label);
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn levenshtein(a: &str, b: &str) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    if ac.is_empty() {
        return bc.len();
    }
    if bc.is_empty() {
        return ac.len();
    }
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut curr = vec![0usize; bc.len() + 1];
    for (i, &ca) in ac.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1)
                .min(curr[j] + 1)
                .min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[bc.len()]
}

pub(super) fn format_index_footer(
    stats: &IndexStats,
    elapsed_ms: u64,
    artifact_handle: Option<&str>,
    artifact_err: Option<&str>,
) -> Vec<String> {
    let ts_skipped = stats.skipped_by_language.get("ts").copied().unwrap_or(0);
    let mut lines = vec![format!(
        "index: {} rust, {} csharp, {} config files; skipped: ts ({}); {} ms",
        stats.rust_files, stats.csharp_files, stats.config_files, ts_skipped, elapsed_ms
    )];
    if let Some(handle) = artifact_handle {
        lines.push(format!("artifact: {handle}"));
    } else if let Some(err) = artifact_err {
        lines.push(format!("artifact error: {err}"));
    }
    lines
}

pub(super) fn clip_chars(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub(super) fn first_named_child(node: Node<'_>) -> Option<Node<'_>> {
    let mut c = node.walk();
    let res = node.named_children(&mut c).next();
    res
}

pub(super) fn find_child_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut c = node.walk();
    let res = node.children(&mut c).find(|ch| ch.kind() == kind);
    res
}

pub(super) fn find_named_child_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut c = node.walk();
    let res = node.named_children(&mut c).find(|ch| ch.kind() == kind);
    res
}

pub(super) fn node_text<'a>(node: Node<'_>, bytes: &'a [u8]) -> &'a str {
    node.utf8_text(bytes).unwrap_or("")
}

pub(super) fn extract_rust_string_or_ref(node: Node<'_>, bytes: &[u8]) -> Option<String> {
    let target = if node.kind() == "reference_expression" {
        node.child_by_field_name("value")?
    } else {
        node
    };
    let raw = node_text(target, bytes);
    match target.kind() {
        "raw_string_literal" => {
            let after_r = raw.strip_prefix('r')?;
            let hashes = after_r.bytes().take_while(|b| *b == b'#').count();
            let inner = after_r.get(hashes + 1..after_r.len().checked_sub(hashes + 1)?)?;
            Some(inner.to_string())
        }
        "string_literal" => raw.strip_prefix('"')?.strip_suffix('"').map(ToString::to_string),
        _ => None,
    }
}

pub(super) fn extract_csharp_string_node(node: Node<'_>, bytes: &[u8]) -> Option<String> {
    let raw = node_text(node, bytes);
    match node.kind() {
        "verbatim_string_literal" => {
            let inner = raw.strip_prefix("@\"")?.strip_suffix('"')?;
            Some(inner.replace("\"\"", "\""))
        }
        "raw_string_literal" => {
            if let Some(content) = find_child_kind(node, "raw_string_content") {
                return Some(node_text(content, bytes).to_string());
            }
            Some(raw.trim_matches('"').to_string())
        }
        "string_literal" => raw.strip_prefix('"')?.strip_suffix('"').map(ToString::to_string),
        _ => None,
    }
}

pub(super) fn extract_csharp_arg_string(arg_node: Node<'_>, bytes: &[u8]) -> Option<String> {
    let mut cursor = arg_node.walk();
    for ch in arg_node.named_children(&mut cursor) {
        if let Some(val) = extract_csharp_string_node(ch, bytes) {
            return Some(val);
        }
    }
    None
}

pub(super) fn extract_pattern_idents(node: Node<'_>, bytes: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if matches!(cur.kind(), "identifier" | "implicit_parameter") {
            let s = compact_ws(node_text(cur, bytes));
            if !s.is_empty() && s != "_" && !s.starts_with(|c: char| c.is_ascii_uppercase()) {
                out.push(s);
            }
            continue;
        }
        if matches!(cur.kind(), "scoped_identifier" | "type_identifier") {
            continue;
        }
        let mut c = cur.walk();
        for ch in cur.children(&mut c) {
            stack.push(ch);
        }
    }
    out
}

pub(super) fn extract_cs_simple_ident(node: Node<'_>, bytes: &[u8]) -> String {
    if node.kind() == "generic_name" {
        if let Some(id) = find_child_kind(node, "identifier") {
            return compact_ws(node_text(id, bytes));
        }
    }
    compact_ws(node_text(node, bytes))
}

/// Reads and parses `def.file` on demand with tree-sitter, locates the AST node for `def`,
/// and runs `f(&source, def_node, is_csharp)`.
pub(super) fn with_parsed_def_node<T>(
    root: &Path,
    def: &Def,
    file_text_cache: &mut HashMap<String, String>,
    f: impl FnOnce(&str, Node<'_>, bool) -> T,
) -> Result<T, String> {
    let rel_norm = def.file.replace('\\', "/");
    if !file_text_cache.contains_key(&rel_norm) {
        let abs = root.join(&rel_norm);
        let text = fs::read_to_string(&abs)
            .map_err(|e| format!("Failed to read '{}' for AST parse: {e}", def.file))?;
        file_text_cache.insert(rel_norm.clone(), text);
    }
    let source = &file_text_cache[&rel_norm];
    let is_csharp = rel_norm.to_ascii_lowercase().ends_with(".cs");

    let mut parser = Parser::new();
    if is_csharp {
        parser
            .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .map_err(|e| format!("Failed to init tree-sitter-c-sharp: {e}"))?;
    } else {
        parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .map_err(|e| format!("Failed to init tree-sitter-rust: {e}"))?;
    }
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| format!("Tree-sitter parse returned None for '{}'", def.file))?;

    let root_node = tree.root_node();
    let fn_node = find_def_ast_node(root_node, def, is_csharp).ok_or_else(|| {
        format!(
            "Could not locate AST body for '{}' at {}:{}",
            def.qualified, def.file, def.line
        )
    })?;
    Ok(f(source, fn_node, is_csharp))
}

fn find_def_ast_node<'a>(root: Node<'a>, def: &Def, is_csharp: bool) -> Option<Node<'a>> {
    let mut best_exact: Option<Node<'a>> = None;
    let mut best_enclosing: Option<(usize, Node<'a>)> = None;
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        let is_target_kind = if is_csharp {
            matches!(
                node.kind(),
                "method_declaration"
                    | "constructor_declaration"
                    | "destructor_declaration"
                    | "operator_declaration"
                    | "property_declaration"
            )
        } else {
            matches!(node.kind(), "function_item" | "function_signature_item")
        };

        if is_target_kind {
            let start = node.start_position().row + 1;
            let end = node.end_position().row + 1;
            if start == def.line && end == def.end_line {
                best_exact = Some(node);
                break;
            }
            if start == def.line {
                best_exact = Some(node);
            } else if start <= def.line && def.line <= end {
                let span = end.saturating_sub(start);
                if best_enclosing.is_none_or(|(best_span, _)| span < best_span) {
                    best_enclosing = Some((span, node));
                }
            }
        }

        let mut cursor = node.walk();
        for ch in node.children(&mut cursor) {
            let cs = ch.start_position().row + 1;
            let ce = ch.end_position().row + 1;
            if cs <= def.end_line && ce >= def.line {
                stack.push(ch);
            }
        }
    }

    best_exact.or_else(|| best_enclosing.map(|(_, n)| n))
}

/// Extracts a nominal type name from a Rust or C# type annotation string, unwrapping
/// references, pointers, lifetimes, Deref/smart-pointer wrappers, and C# nullability.
pub(super) fn extract_syntactic_type_name(raw: &str, impl_type: Option<&str>) -> Option<String> {
    let mut s = raw.trim();
    if s.is_empty() {
        return None;
    }
    loop {
        let trimmed = s.trim();
        let next = if let Some(rest) = trimmed.strip_prefix('&') {
            let rest = rest.trim_start();
            let rest = if rest.starts_with('\'') {
                rest.split_once(char::is_whitespace)
                    .map(|(_, after)| after.trim_start())
                    .unwrap_or("")
            } else {
                rest
            };
            rest.strip_prefix("mut")
                .filter(|after| after.is_empty() || after.starts_with(|c: char| c.is_whitespace()))
                .map(str::trim_start)
                .unwrap_or(rest)
        } else if let Some(rest) = trimmed
            .strip_prefix("*const")
            .or_else(|| trimmed.strip_prefix("*mut"))
        {
            rest.trim_start()
        } else if let Some(inner) = trimmed.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
            inner.trim()
        } else if let Some(inner) = trimmed.strip_suffix('?') {
            inner.trim()
        } else {
            break;
        };
        if next.is_empty() || next == s {
            break;
        }
        s = next;
    }

    if let Some((head, inner)) = split_outer_generic_arg(s) {
        let head_tail = head
            .rsplit("::")
            .next()
            .unwrap_or(head)
            .rsplit('.')
            .next()
            .unwrap_or(head)
            .trim();
        if matches!(
            head_tail,
            "Box"
                | "Arc"
                | "Rc"
                | "Ref"
                | "RefMut"
                | "MutexGuard"
                | "RwLockReadGuard"
                | "RwLockWriteGuard"
                | "Pin"
                | "Cow"
                | "NonNull"
        ) {
            if let Some(arg) = last_generic_type_arg(inner) {
                return extract_syntactic_type_name(arg, impl_type);
            }
        }
        s = head;
    }

    let before_gen = s.split('<').next().unwrap_or(s).trim();
    let tail = before_gen
        .rsplit("::")
        .next()
        .unwrap_or(before_gen)
        .rsplit('.')
        .next()
        .unwrap_or(before_gen)
        .trim();
    if tail.is_empty()
        || tail.chars().any(char::is_whitespace)
        || matches!(
            tail,
            "_" | "var"
                | "dynamic"
                | "object"
                | "string"
                | "bool"
                | "str"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "f32"
                | "f64"
                | "char"
                | "int"
                | "uint"
                | "long"
                | "ulong"
                | "short"
                | "ushort"
                | "byte"
                | "sbyte"
                | "float"
                | "double"
                | "decimal"
                | "void"
        )
    {
        return None;
    }
    if tail == "Self" {
        return impl_type.map(ToString::to_string);
    }
    Some(tail.to_string())
}

fn split_outer_generic_arg(s: &str) -> Option<(&str, &str)> {
    let open = s.find('<')?;
    let close = s.rfind('>')?;
    if close <= open || close + 1 != s.len() {
        return None;
    }
    Some((s[..open].trim(), s[open + 1..close].trim()))
}

fn last_generic_type_arg(inner: &str) -> Option<&str> {
    let mut depth = 0usize;
    let mut last_start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => last_start = idx + 1,
            _ => {}
        }
    }
    let tail = inner[last_start..].trim();
    (!tail.is_empty()).then_some(tail)
}

pub(super) fn finish_receiver_hint(
    base_type: String,
    mut chain_rev: Vec<String>,
) -> super::model::ReceiverHint {
    if chain_rev.is_empty() {
        super::model::ReceiverHint::Exact(base_type)
    } else {
        chain_rev.reverse();
        super::model::ReceiverHint::Chain {
            base_type,
            fields: chain_rev,
        }
    }
}
