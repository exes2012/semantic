use std::collections::HashSet;
use std::path::Path;

use rust_backend::syntax::parse_declarations;
use serde_json::{json, Value};

use crate::fast_search::run_fast_search;
use crate::routing::resolve_target_path;
use crate::types::{relative_forward, AgentResult, AgentResultExt, WorkspaceUnit};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResolvedSearchKind {
    Symbol,
    Text,
    Regex,
}

impl ResolvedSearchKind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Symbol => "symbol",
            Self::Text => "text",
            Self::Regex => "regex",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AutoKindDecision {
    pub kind: ResolvedSearchKind,
    pub effective_query: String,
    pub reason: String,
    pub allow_text_fallback: bool,
    pub stripped_keyword: bool,
}

impl AutoKindDecision {
    pub(super) fn auto_line(&self, is_fallback: bool) -> String {
        if is_fallback {
            format!("auto: text (no symbol '{}'; wholeWord fallback)", self.effective_query)
        } else {
            format!("auto: {} ({})", self.kind.as_str(), self.reason)
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct BatchSearchQuery {
    pub(super) query: String,
    pub(super) kind: Option<String>,
    pub(super) scope: Option<String>,
}

const SYMBOL_ONLY_FILTER_KEYS: &[&str] = &[
    "symbolKinds",
    "implements",
    "inherits",
    "withAttribute",
    "accessibility",
];

const DECL_KEYWORDS: &[&str] = &[
    "fn", "struct", "enum", "trait", "impl", "mod", "class", "record", "interface", "const",
    "static", "type", "def", "function",
];

pub(super) fn has_symbol_only_filters(params: &Value) -> bool {
    let args = params.get("arguments");
    SYMBOL_ONLY_FILTER_KEYS.iter().any(|key| {
        let val = args.and_then(|a| a.get(*key)).or_else(|| params.get(*key));
        match val {
            Some(Value::String(s)) => !s.trim().is_empty(),
            Some(Value::Array(arr)) => !arr.is_empty(),
            Some(Value::Bool(true)) => true,
            _ => false,
        }
    })
}

/// Classifies an incoming search query when `kind` is omitted.
pub(super) fn classify_search_query(raw_query: &str, params: &Value) -> AutoKindDecision {
    let q = raw_query.trim();
    let symbol_filters = has_symbol_only_filters(params);

    if q.is_empty() || q == "*" {
        return AutoKindDecision {
            kind: ResolvedSearchKind::Symbol,
            effective_query: q.to_string(),
            reason: if symbol_filters { "symbol filters provided" } else { "wildcard query" }.into(),
            allow_text_fallback: false,
            stripped_keyword: false,
        };
    }

    if let Some((prefix, ident)) = strip_leading_decl_keyword(q) {
        return AutoKindDecision {
            kind: ResolvedSearchKind::Symbol,
            effective_query: ident.to_string(),
            reason: format!("stripped '{prefix}' -> '{ident}'"),
            allow_text_fallback: !symbol_filters,
            stripped_keyword: true,
        };
    }

    if symbol_filters {
        return AutoKindDecision {
            kind: ResolvedSearchKind::Symbol,
            effective_query: q.to_string(),
            reason: "symbol filters provided".to_string(),
            allow_text_fallback: false,
            stripped_keyword: false,
        };
    }

    let is_symbol_chars = q.chars().all(is_symbol_query_char)
        && q.chars().any(|c| c.is_ascii_alphanumeric() || c == '_');
    if is_symbol_chars {
        let reason = if q.contains("::") || q.contains('.') {
            "qualified symbol"
        } else {
            "identifier query"
        };
        return AutoKindDecision {
            kind: ResolvedSearchKind::Symbol,
            effective_query: q.to_string(),
            reason: reason.to_string(),
            allow_text_fallback: true,
            stripped_keyword: false,
        };
    }

    if let Some(regex_reason) = detect_regex_reason(q) {
        if grep_regex::RegexMatcherBuilder::new()
            .fixed_strings(false)
            .build(q)
            .is_ok()
        {
            return AutoKindDecision {
                kind: ResolvedSearchKind::Regex,
                effective_query: q.to_string(),
                reason: regex_reason.to_string(),
                allow_text_fallback: false,
                stripped_keyword: false,
            };
        }
    }

    let text_reason = if q.contains('"') || q.contains('\'') || q.contains('`') {
        "query has quotes"
    } else if q.chars().any(char::is_whitespace) {
        "query has spaces"
    } else {
        "query has non-symbol characters"
    };
    AutoKindDecision {
        kind: ResolvedSearchKind::Text,
        effective_query: q.to_string(),
        reason: text_reason.to_string(),
        allow_text_fallback: false,
        stripped_keyword: false,
    }
}

pub(super) fn annotate_auto_result(res: &mut AgentResult, auto_line: &str, kind_str: &str) {
    if !res.summary.starts_with(auto_line) {
        res.summary = if res.summary.is_empty() {
            auto_line.to_string()
        } else {
            format!("{auto_line}\n{}", res.summary)
        };
    }
    if let Some(Value::Object(ref mut map)) = res.data {
        map.insert("kind".to_string(), json!(kind_str));
        map.insert("autoKind".to_string(), json!(true));
        map.insert("autoNote".to_string(), json!(auto_line));
    }
}

/// Returns prepared `run_fast_search` parameters + optional `(auto_line, kind)` annotation
/// when a `search` call can run on the sync fast-path.
pub(super) fn prepare_sync_fast_search(params: &Value) -> Option<(Value, Option<(String, String)>)> {
    if let Some(explicit) = super::str_param(params, "kind") {
        let lower = explicit.to_ascii_lowercase();
        return matches!(lower.as_str(), "text" | "regex" | "file").then(|| (params.clone(), None));
    }
    let raw_query = super::str_param(params, "query")
        .or_else(|| super::str_param(params, "target"))
        .unwrap_or("");
    let decision = classify_search_query(raw_query, params);
    if matches!(decision.kind, ResolvedSearchKind::Text | ResolvedSearchKind::Regex) {
        let mut fast = params.clone();
        if let Some(map) = fast.as_object_mut() {
            map.insert("kind".to_string(), json!(decision.kind.as_str()));
            map.insert("query".to_string(), json!(decision.effective_query));
        }
        return Some((
            fast,
            Some((decision.auto_line(false), decision.kind.as_str().to_string())),
        ));
    }
    None
}

/// Parses an optional leading `symbol:` | `text:` | `regex:` | `file:` kind prefix
/// (case-insensitive, exact word) from a batch search query string.
/// Trims at most one leading space after `:`. Never treats `std::fs`, `Type::method`,
/// `regex::Regex`, or Windows drive paths (`C:/x`) as a kind prefix.
pub(super) fn parse_batch_query_prefix(raw: &str) -> (Option<String>, &str) {
    let trimmed = raw.trim();
    for (prefix, kind) in [
        ("symbol:", "symbol"),
        ("text:", "text"),
        ("regex:", "regex"),
        ("file:", "file"),
    ] {
        if let Some(head) = trimmed.get(..prefix.len()) {
            if head.eq_ignore_ascii_case(prefix) {
                let after = &trimmed[prefix.len()..];
                if after.starts_with(':') {
                    return (None, trimmed);
                }
                let q = after.strip_prefix(' ').unwrap_or(after);
                if !q.trim().is_empty() {
                    return (Some(kind.to_string()), q);
                }
                return (None, trimmed);
            }
        }
    }
    (None, trimmed)
}

pub(super) fn extract_batch_queries(params: &Value) -> Option<Vec<BatchSearchQuery>> {
    let arr = params
        .get("queries")
        .or_else(|| params.get("arguments").and_then(|a| a.get("queries")))
        .and_then(Value::as_array)?;
    let mut list = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            let (kind, query) = parse_batch_query_prefix(s);
            list.push(BatchSearchQuery {
                query: query.to_string(),
                kind,
                scope: None,
            });
        } else if let Some(obj) = item.as_object() {
            let Some(q) = obj
                .get("query")
                .or_else(|| obj.get("target"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let explicit_kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_ascii_lowercase);
            let (kind, query) = if explicit_kind.is_some() {
                (explicit_kind, q)
            } else {
                parse_batch_query_prefix(q)
            };
            let scope = obj
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            list.push(BatchSearchQuery {
                query: query.to_string(),
                kind,
                scope,
            });
        }
    }
    (!list.is_empty()).then_some(list)
}

pub(super) fn count_result_items(res: &AgentResult) -> usize {
    res.data
        .as_ref()
        .and_then(|d| d.get("items"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

pub(super) fn is_rust_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else { return false; };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(super) fn symbol_kinds_allows_module(params: &Value) -> bool {
    let val = params
        .get("arguments")
        .and_then(|a| a.get("symbolKinds"))
        .or_else(|| params.get("symbolKinds"));
    let Some(val) = val else { return true; };
    match val {
        Value::String(s) if !s.trim().is_empty() => {
            matches!(s.trim().to_ascii_lowercase().as_str(), "mod" | "module")
        }
        Value::Array(arr) if !arr.is_empty() => arr.iter().any(|item| {
            item.as_str()
                .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "mod" | "module"))
        }),
        _ => true,
    }
}

pub(super) fn lookup_rust_module_items(
    anchor_root: &Path,
    units: &[WorkspaceUnit],
    params: &Value,
    raw_query: &str,
    mod_name: &str,
    exclude_tests: bool,
) -> Vec<Value> {
    let mut base_args = serde_json::Map::new();
    base_args.insert("extensions".to_string(), json!(["rs"]));
    base_args.insert("excludeTests".to_string(), json!(exclude_tests));
    base_args.insert("wholeWord".to_string(), json!(false));
    base_args.insert("ignoreCase".to_string(), json!(true));
    base_args.insert("maxPerFile".to_string(), json!(5));
    if let Some(p) = params
        .get("arguments")
        .and_then(|a| a.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        base_args.insert("path".to_string(), json!(p));
    }

    let scope = super::str_param(params, "scope");
    let owner_filter = raw_query
        .rsplit_once("::")
        .map(|(o, _)| o.trim().replace("::", "/").to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut decl_params = json!({
        "query": format!(r"\bmod\s+{}\b", regex::escape(mod_name)),
        "kind": "regex",
        "limit": 40,
        "arguments": Value::Object(base_args.clone()),
    });
    if let Some(sc) = scope {
        decl_params["scope"] = json!(sc);
    }

    let decl_res = run_fast_search(anchor_root, units, &decl_params);
    let mut out = Vec::new();
    let mut seen_files = HashSet::new();

    if let Some(hits) = decl_res.data.as_ref().and_then(|d| d.get("items")).and_then(Value::as_array) {
        for h in hits {
            let Some(rel) = h.get("file").and_then(Value::as_str) else { continue; };
            if !seen_files.insert(rel.to_string()) || seen_files.len() > 25 { continue; }
            let Some(full) = resolve_target_path(units, anchor_root, rel) else { continue; };
            let Ok(content) = std::fs::read_to_string(&full) else { continue; };
            let test_ranges = if exclude_tests { rust_backend::reads::rust_cfg_test_ranges(&content) } else { Vec::new() };
            for decl in parse_declarations(&content) {
                if decl.kind != "mod" || !decl.name.eq_ignore_ascii_case(mod_name) { continue; }
                if exclude_tests && test_ranges.iter().any(|&(s, e)| decl.start_line >= s && decl.start_line <= e) { continue; }
                if let Some(ref owner) = owner_filter {
                    let rel_l = rel.to_ascii_lowercase();
                    let cont_l = decl.container.as_deref().unwrap_or("").to_ascii_lowercase();
                    if !rel_l.contains(owner) && !cont_l.contains(owner) { continue; }
                }
                let display_name = decl.container.as_ref().map_or_else(|| decl.name.clone(), |c| format!("{c}::{}", decl.name));
                let mut item = json!({
                    "id": format!("rs:{}:{}:{}:{}", rel, decl.start_line, decl.name_column, decl.name),
                    "name": display_name,
                    "shortName": decl.name,
                    "kind": "module",
                    "file": rel,
                    "line": decl.start_line,
                    "endLine": decl.end_line,
                    "signature": decl.signature,
                });
                if let Some(mod_file) = resolve_companion_module_file(anchor_root, &full, &decl.name) {
                    item["moduleFile"] = json!(mod_file);
                }
                out.push(item);
            }
        }
    }

    let mut file_params = json!({
        "query": mod_name,
        "kind": "file",
        "limit": 40,
        "arguments": Value::Object(base_args),
    });
    if let Some(sc) = scope {
        file_params["scope"] = json!(sc);
    }
    let file_res = run_fast_search(anchor_root, units, &file_params);
    let mod_lower = mod_name.to_ascii_lowercase();
    let suffix_rs = format!("/{mod_lower}.rs");
    let suffix_mod_rs = format!("/{mod_lower}/mod.rs");
    let exact_rs = format!("{mod_lower}.rs");
    let exact_mod_rs = format!("{mod_lower}/mod.rs");

    if let Some(files) = file_res
        .data
        .as_ref()
        .and_then(|d| d.get("items"))
        .and_then(Value::as_array)
    {
        for fval in files {
            let Some(rel) = fval.as_str() else { continue; };
            let norm = rel.replace('\\', "/").to_ascii_lowercase();
            let is_mod_file = norm == exact_rs
                || norm.ends_with(&suffix_rs)
                || norm == exact_mod_rs
                || norm.ends_with(&suffix_mod_rs);
            if !is_mod_file || owner_filter.as_ref().is_some_and(|o| !norm.contains(o)) {
                continue;
            }
            out.push(json!({
                "id": format!("rs:{rel}:1:0:{mod_name}"),
                "name": mod_name,
                "shortName": mod_name,
                "kind": "module",
                "file": rel,
                "line": 1,
                "endLine": 1,
                "signature": format!("mod {mod_name} ({rel})"),
            }));
        }
    }
    out
}

pub(super) fn merge_module_items_into_result(
    params: &Value,
    mut res: AgentResult,
    raw_query: &str,
    found_modules: Vec<Value>,
) -> AgentResult {
    if found_modules.is_empty() {
        return res;
    }
    let Some(Value::Object(ref mut data)) = res.data else {
        return res;
    };
    let mut items = match data.remove("items") {
        Some(Value::Array(arr)) => arr,
        _ => Vec::new(),
    };
    let prev_total = data.get("total").and_then(Value::as_u64).unwrap_or(0);
    let mut seen: HashSet<(String, u64)> = items
        .iter()
        .map(|it| {
            (
                it.get("file").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase(),
                it.get("line").and_then(Value::as_u64).unwrap_or(0),
            )
        })
        .collect();
    let mut added = 0usize;
    for m in found_modules {
        let key = (
            m.get("file").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase(),
            m.get("line").and_then(Value::as_u64).unwrap_or(0),
        );
        if seen.insert(key) {
            items.push(m);
            added += 1;
        }
    }
    if added == 0 {
        data.insert("items".to_string(), Value::Array(items));
        return res;
    }

    let q_lower = raw_query.to_ascii_lowercase();
    items.sort_by(|a, b| {
        super::search_ops::symbol_match_rank(b, &q_lower)
            .cmp(&super::search_ops::symbol_match_rank(a, &q_lower))
    });
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(30)
        .clamp(1, 2000) as usize;
    let total = (prev_total as usize) + added;
    if items.len() > limit {
        items.truncate(limit);
    }
    let returned = items.len();
    data.insert("returned".to_string(), json!(returned));
    data.insert("total".to_string(), json!(total));
    data.insert("truncated".to_string(), json!(returned < total));
    data.insert("items".to_string(), Value::Array(items));

    if prev_total == 0 {
        for key in ["macroBlind", "macroTextHits", "degradedReasons", "checksSkipped"] {
            data.remove(key);
        }
        res.next = None;
        let note = if res.degraded { " (syntax index; rust-analyzer warming)" } else { "" };
        res.summary = format!("{returned} of {total} Rust symbol match(es) for '{raw_query}'{note}.");
    } else {
        res.summary = format!(
            "{} (+{added} module hit(s); {total} total).",
            res.summary.trim_end_matches('.')
        );
    }
    res
}

pub(super) fn append_explicit_symbol_miss_hint(res: &mut AgentResult, raw_query: &str) {
    if res.is_error() || count_result_items(res) != 0 {
        return;
    }
    res.summary.push_str(
        "\nhint: 0 symbol matches; try kind=\"text\" or omit kind for auto text fallback.",
    );
    if !res
        .next
        .as_ref()
        .is_some_and(|n| n.iter().any(|s| s.contains("kind=\"text\"")))
    {
        let mut next = res.next.take().unwrap_or_default();
        next.push(format!("search(query=\"{raw_query}\", kind=\"text\")"));
        res.next = Some(next);
    }
}

fn resolve_companion_module_file(anchor_root: &Path, decl_file: &Path, mod_name: &str) -> Option<String> {
    let parent_dir = decl_file.parent()?;
    let stem = decl_file.file_stem()?.to_str().unwrap_or("");
    let base_dir = if matches!(stem, "lib" | "main" | "mod") {
        parent_dir.to_path_buf()
    } else {
        parent_dir.join(stem)
    };
    let sibling_rs = base_dir.join(format!("{mod_name}.rs"));
    if sibling_rs.is_file() {
        return Some(relative_forward(anchor_root, &sibling_rs));
    }
    let sub_mod_rs = base_dir.join(mod_name).join("mod.rs");
    sub_mod_rs
        .is_file()
        .then(|| relative_forward(anchor_root, &sub_mod_rs))
}

fn is_symbol_query_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '<' | '>' | '$' | '@' | '-')
}

fn strip_leading_decl_keyword(q: &str) -> Option<(&str, &str)> {
    let trimmed = q.trim();
    let mut rest = trimmed;
    if let Some(after_vis) = strip_visibility_prefix(rest) {
        rest = after_vis;
    }
    rest = strip_secondary_modifier(rest);
    for &kw in DECL_KEYWORDS {
        if let Some(after_kw) = rest.strip_prefix(kw) {
            if after_kw.starts_with(|c: char| c.is_ascii_whitespace()) {
                let ident = after_kw.trim();
                if is_single_decl_identifier(ident) {
                    let prefix_len = trimmed.len() - after_kw.len();
                    return Some((trimmed[..prefix_len].trim_end(), ident));
                }
            }
        }
    }
    None
}

fn strip_visibility_prefix(s: &str) -> Option<&str> {
    if let Some(after_pub) = s.strip_prefix("pub") {
        if after_pub.starts_with('(') {
            let close = after_pub.find(')')?;
            if after_pub[1..close].contains(['"', '\'', '\n', '{', '}']) {
                return None;
            }
            let tail = &after_pub[close + 1..];
            return tail.starts_with(|c: char| c.is_ascii_whitespace()).then(|| tail.trim_start());
        }
        if after_pub.starts_with(|c: char| c.is_ascii_whitespace()) {
            return Some(after_pub.trim_start());
        }
    }
    for vis in ["export", "public", "internal", "private", "protected"] {
        if let Some(after) = s.strip_prefix(vis) {
            if after.starts_with(|c: char| c.is_ascii_whitespace()) {
                return Some(after.trim_start());
            }
        }
    }
    None
}

fn strip_secondary_modifier(mut s: &str) -> &str {
    loop {
        let mut advanced = false;
        for modifier in ["async", "unsafe", "abstract", "sealed", "partial", "default"] {
            if let Some(after) = s.strip_prefix(modifier) {
                if after.starts_with(|c: char| c.is_ascii_whitespace())
                    && starts_with_decl_keyword(after.trim_start())
                {
                    s = after.trim_start();
                    advanced = true;
                    break;
                }
            }
        }
        if !advanced {
            if let Some(after) = s.strip_prefix("const") {
                if after.starts_with(|c: char| c.is_ascii_whitespace())
                    && after
                        .trim_start()
                        .strip_prefix("fn")
                        .is_some_and(|t| t.starts_with(|c: char| c.is_ascii_whitespace()))
                {
                    s = after.trim_start();
                    advanced = true;
                }
            }
        }
        if !advanced {
            break;
        }
    }
    s
}

fn starts_with_decl_keyword(s: &str) -> bool {
    DECL_KEYWORDS
        .iter()
        .any(|&kw| s.strip_prefix(kw).is_some_and(|t| t.starts_with(|c: char| c.is_ascii_whitespace())))
}

fn is_single_decl_identifier(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.contains("::") {
        return s.split("::").all(is_ident_segment);
    }
    if s.contains('.') {
        return s.split('.').all(is_ident_segment);
    }
    is_ident_segment(s)
}

fn is_ident_segment(seg: &str) -> bool {
    let mut chars = seg.chars();
    let Some(first) = chars.next() else { return false; };
    (first.is_ascii_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn detect_regex_reason(q: &str) -> Option<&'static str> {
    let bytes = q.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 < bytes.len()
                && matches!(
                    bytes[i + 1],
                    b'b' | b'B' | b'd' | b'D' | b'w' | b'W' | b's' | b'S'
                        | b'(' | b')' | b'[' | b']' | b'{' | b'}'
                        | b'+' | b'*' | b'?' | b'.' | b'^' | b'$'
                )
            {
                return Some("regex escape");
            }
            i += 2;
            continue;
        }
        match bytes[i] {
            b'|' => return Some("unescaped '|'"),
            b'.' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'*' | b'+' | b'?') => {
                return Some("regex quantifier");
            }
            b'[' if i == 0 || bytes[i - 1] != b'#' => {
                if let Some((close_idx, inner)) = find_bracket_close(q, i + 1) {
                    if looks_like_regex_char_class(inner, bytes.get(close_idx + 1).copied()) {
                        return Some("regex character class");
                    }
                }
            }
            b')' if i + 1 < bytes.len() && matches!(bytes[i + 1], b'*' | b'+' | b'?') => {
                return Some("regex group quantifier");
            }
            b'{' if i > 0 => {
                if let Some(close_rel) = bytes[i + 1..].iter().position(|&b| b == b'}') {
                    if is_brace_quantifier(&bytes[i + 1..i + 1 + close_rel]) {
                        return Some("regex quantifier");
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    (q.starts_with('^')
        && bytes
            .get(1)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'[' | b'(' | b'.')))
    .then_some("regex start anchor")
}

fn find_bracket_close(q: &str, start: usize) -> Option<(usize, &str)> {
    let bytes = q.as_bytes();
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == b'\\' {
            j += 2;
            continue;
        }
        if bytes[j] == b']' {
            return Some((j, &q[start..j]));
        }
        j += 1;
    }
    None
}

fn looks_like_regex_char_class(inner: &str, after_close: Option<u8>) -> bool {
    if inner.is_empty() || inner.starts_with('"') || inner.starts_with('\'') {
        return false;
    }
    if inner.starts_with('^') || matches!(after_close, Some(b'*' | b'+' | b'?' | b'{')) {
        return true;
    }
    inner.as_bytes().windows(3).any(|w| {
        w[1] == b'-' && w[0].is_ascii_alphanumeric() && w[2].is_ascii_alphanumeric() && w[0] <= w[2]
    })
}

fn is_brace_quantifier(inner: &[u8]) -> bool {
    if inner.is_empty() {
        return false;
    }
    if let Some(comma) = inner.iter().position(|&b| b == b',') {
        let (left, right) = (&inner[..comma], &inner[comma + 1..]);
        !left.is_empty()
            && left.iter().all(u8::is_ascii_digit)
            && right.iter().all(u8::is_ascii_digit)
    } else {
        inner.iter().all(u8::is_ascii_digit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_declaration_keywords_to_symbol() {
        let empty = json!({});
        let cases = [
            ("fn handle_workspace", "handle_workspace"),
            ("pub fn serve_stdio", "serve_stdio"),
            ("pub(crate) fn extract_batch_queries", "extract_batch_queries"),
            ("async fn call_unit", "call_unit"),
            ("struct WorkspaceContext", "WorkspaceContext"),
            ("enum RouteDecision", "RouteDecision"),
            ("trait AgentResultExt", "AgentResultExt"),
            ("impl WorkspaceContext", "WorkspaceContext"),
            ("mod search_ops", "search_ops"),
            ("class WorkspaceHost", "WorkspaceHost"),
            ("record InvoiceItem", "InvoiceItem"),
            ("interface IUserService", "IUserService"),
            ("const DEFAULT_MAX", "DEFAULT_MAX"),
            ("static GLOBAL_STATE", "GLOBAL_STATE"),
            ("type AppResult", "AppResult"),
            ("def process_batch", "process_batch"),
            ("function createApp", "createApp"),
        ];
        for (raw, expected) in cases {
            let d = classify_search_query(raw, &empty);
            assert_eq!(d.kind, ResolvedSearchKind::Symbol, "failed for {raw}");
            assert_eq!(d.effective_query, expected, "failed for {raw}");
            assert!(d.stripped_keyword);
            assert!(d.allow_text_fallback);
        }
        assert_eq!(classify_search_query("impl Display for Foo", &empty).kind, ResolvedSearchKind::Text);
        assert_eq!(classify_search_query("fn foo(x: i32)", &empty).kind, ResolvedSearchKind::Text);
    }

    #[test]
    fn classifies_text_regex_and_identifier_queries() {
        let empty = json!({});
        assert_eq!(classify_search_query("\"partial\"", &empty).kind, ResolvedSearchKind::Text);
        let spaced = classify_search_query("query has spaces", &empty);
        assert_eq!(spaced.kind, ResolvedSearchKind::Text);
        assert_eq!(spaced.auto_line(false), "auto: text (query has spaces)");
        assert_eq!(classify_search_query("#[cfg(test)]", &empty).kind, ResolvedSearchKind::Text);
        assert_eq!(classify_search_query("a|b", &empty).kind, ResolvedSearchKind::Regex);
        assert_eq!(classify_search_query(r"\bfoo\b", &empty).kind, ResolvedSearchKind::Regex);
        assert_eq!(classify_search_query("foo.*bar", &empty).kind, ResolvedSearchKind::Regex);
        assert_eq!(classify_search_query("item_[0-9]+", &empty).kind, ResolvedSearchKind::Regex);
        let ident = classify_search_query("BSRA_MCP_NAMESPACE", &empty);
        assert_eq!(ident.kind, ResolvedSearchKind::Symbol);
        assert_eq!(ident.effective_query, "BSRA_MCP_NAMESPACE");
        assert!(ident.allow_text_fallback);
        assert_eq!(classify_search_query("Vec<String>", &empty).kind, ResolvedSearchKind::Symbol);
    }

    #[test]
    fn batch_query_prefix_parsing_handles_four_kinds_case_and_false_positives() {
        let cases = [
            ("symbol:Foo", Some("symbol"), "Foo"),
            ("text:HasExited", Some("text"), "HasExited"),
            ("regex:a|b", Some("regex"), "a|b"),
            ("file:*.rs", Some("file"), "*.rs"),
            ("TEXT: foo", Some("text"), "foo"),
            ("Symbol: Type::method", Some("symbol"), "Type::method"),
            ("ReGeX:\\bfoo\\b", Some("regex"), "\\bfoo\\b"),
            ("FiLe: src/*.rs", Some("file"), "src/*.rs"),
            ("text:  indented", Some("text"), " indented"),
            ("std::fs", None, "std::fs"),
            ("Type::method", None, "Type::method"),
            (r"C:\path\to\file.rs", None, r"C:\path\to\file.rs"),
            ("C:/x", None, "C:/x"),
            ("regex::Regex", None, "regex::Regex"),
            ("text_extra:foo", None, "text_extra:foo"),
            ("text:", None, "text:"),
        ];
        for (input, expected_kind, expected_query) in cases {
            let (kind, query) = parse_batch_query_prefix(input);
            assert_eq!(kind.as_deref(), expected_kind, "kind mismatch for {input:?}");
            assert_eq!(query, expected_query, "query mismatch for {input:?}");
        }
    }

    #[test]
    fn extract_batch_queries_parses_prefixes_and_keeps_object_items() {
        let params = json!({
            "queries": [
                "text:HasExited",
                "Symbol: Foo",
                "std::fs",
                { "query": "Bar", "kind": "regex", "scope": "src" },
                { "query": "file:*.rs" }
            ]
        });
        let parsed = extract_batch_queries(&params).expect("expected parsed batch queries");
        assert_eq!(parsed.len(), 5);
        assert_eq!(parsed[0].query, "HasExited");
        assert_eq!(parsed[0].kind.as_deref(), Some("text"));
        assert_eq!(parsed[1].query, "Foo");
        assert_eq!(parsed[1].kind.as_deref(), Some("symbol"));
        assert_eq!(parsed[2].query, "std::fs");
        assert_eq!(parsed[2].kind, None);
        assert_eq!(parsed[3].query, "Bar");
        assert_eq!(parsed[3].kind.as_deref(), Some("regex"));
        assert_eq!(parsed[3].scope.as_deref(), Some("src"));
        assert_eq!(parsed[4].query, "*.rs");
        assert_eq!(parsed[4].kind.as_deref(), Some("file"));
    }
}
