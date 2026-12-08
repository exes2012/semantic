use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::syntax::{parse_declarations, RustDeclaration};
use crate::uri::{enumerate_workspace_files, relative_path};

const MAX_HINTS: usize = 6;
const MAX_MEMBERS_PER_HINT: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LookupRequest {
    TypeMembers {
        type_name: String,
        missing_member: String,
        want_fields: bool,
    },
    SymbolMatch {
        name: String,
    },
    CallSignature {
        func_name: String,
    },
}

fn re_no_method() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"no (?:method|associated item) named `([^`]+)` found for (?:struct|enum|trait|type|reference|mutable reference) `([^`]+)`")
            .expect("valid E0599 regex")
    })
}

fn re_no_field() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"no field `([^`]+)` on type `([^`]+)`").expect("valid E0609 regex")
    })
}

fn re_cannot_find() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"cannot find (?:value|type|function|struct|enum|trait|constant|macro) `([^`]+)`")
            .expect("valid E0425 regex")
    })
}

fn re_call_ident() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"([A-Za-z_][A-Za-z0-9_]*)\s*\(").expect("valid call ident regex")
    })
}

/// Inspects error diagnostics (from `rust-analyzer` or `cargo check`) and attaches compact
/// real signatures / members / similar symbols from the workspace so agents fix API errors in 1 turn.
pub fn enrich_rust_diagnostics(workspace_root: &Path, items: &[Value]) -> Vec<String> {
    let requests = extract_lookup_requests(workspace_root, items);
    if requests.is_empty() {
        return Vec::new();
    }

    let wanted_types: HashSet<String> = requests
        .iter()
        .filter_map(|r| match r {
            LookupRequest::TypeMembers { type_name, .. } => Some(type_name.to_ascii_lowercase()),
            _ => None,
        })
        .collect();
    let wanted_symbols: HashSet<String> = requests
        .iter()
        .filter_map(|r| match r {
            LookupRequest::SymbolMatch { name } | LookupRequest::CallSignature { func_name: name } => {
                Some(name.to_ascii_lowercase())
            }
            _ => None,
        })
        .collect();

    // Scan workspace `.rs` files once, parsing only files mentioning at least one target token.
    let mut parsed_decls: Vec<(String, RustDeclaration)> = Vec::new();
    let needles: Vec<String> = wanted_types
        .iter()
        .chain(wanted_symbols.iter())
        .cloned()
        .collect();

    for file in enumerate_workspace_files(workspace_root, workspace_root, &["rs"]) {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let lower = content.to_ascii_lowercase();
        let relevant = needles.iter().any(|n| {
            lower.contains(n) || (n.len() >= 5 && lower.contains(&n[..n.len().min(5)]))
        });
        if !relevant {
            continue;
        }
        let rel = relative_path(workspace_root, &file);
        for decl in parse_declarations(&content) {
            parsed_decls.push((rel.clone(), decl));
        }
    }

    let mut hints = Vec::new();
    for req in requests.into_iter().take(MAX_HINTS) {
        if let Some(hint) = resolve_hint(&req, &parsed_decls) {
            hints.push(hint);
        }
    }
    hints
}

fn extract_lookup_requests(workspace_root: &Path, items: &[Value]) -> Vec<LookupRequest> {
    let mut seen = HashSet::new();
    let mut requests = Vec::new();

    for item in items {
        let severity = item.get("severity").and_then(Value::as_str).unwrap_or("");
        if !severity.eq_ignore_ascii_case("error") {
            continue;
        }
        let msg = item.get("message").and_then(Value::as_str).unwrap_or("");
        let code = item.get("code").and_then(Value::as_str).unwrap_or("");

        if let Some(caps) = re_no_method().captures(msg) {
            let missing = caps[1].to_string();
            let ty = normalize_rust_type_name(&caps[2]);
            if !ty.is_empty() {
                let req = LookupRequest::TypeMembers {
                    type_name: ty,
                    missing_member: missing,
                    want_fields: false,
                };
                if seen.insert(req.clone()) {
                    requests.push(req);
                }
            }
            continue;
        }

        if let Some(caps) = re_no_field().captures(msg) {
            let missing = caps[1].to_string();
            let ty = normalize_rust_type_name(&caps[2]);
            if !ty.is_empty() {
                let req = LookupRequest::TypeMembers {
                    type_name: ty,
                    missing_member: missing,
                    want_fields: true,
                };
                if seen.insert(req.clone()) {
                    requests.push(req);
                }
            }
            continue;
        }

        if let Some(caps) = re_cannot_find().captures(msg) {
            let name = caps[1].trim().to_string();
            if name.len() >= 2 {
                let req = LookupRequest::SymbolMatch { name };
                if seen.insert(req.clone()) {
                    requests.push(req);
                }
            }
            continue;
        }

        if code.eq_ignore_ascii_case("E0061")
            || msg.contains("takes ") && msg.contains("argument")
            || msg.contains("expected ") && msg.contains("arguments, found")
        {
            if let Some(func_name) = extract_called_name_from_site(workspace_root, item) {
                let req = LookupRequest::CallSignature { func_name };
                if seen.insert(req.clone()) {
                    requests.push(req);
                }
            }
        }

        if requests.len() >= MAX_HINTS {
            break;
        }
    }

    requests
}

fn extract_called_name_from_site(workspace_root: &Path, item: &Value) -> Option<String> {
    let rel = item.get("file").and_then(Value::as_str)?;
    let line_num = item.get("line").and_then(Value::as_u64)? as usize;
    if line_num == 0 {
        return None;
    }
    let full = workspace_root.join(rel);
    let content = std::fs::read_to_string(&full).ok()?;
    let line = content.lines().nth(line_num - 1)?;
    let col = item
        .get("col")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .saturating_sub(1) as usize;
    let slice = if col < line.len() && line.is_char_boundary(col) {
        &line[col..]
    } else {
        line
    };
    re_call_ident()
        .captures(slice)
        .or_else(|| re_call_ident().captures(line))
        .map(|c| c[1].to_string())
}

fn resolve_hint(req: &LookupRequest, decls: &[(String, RustDeclaration)]) -> Option<String> {
    match req {
        LookupRequest::TypeMembers {
            type_name,
            missing_member,
            want_fields,
        } => {
            let type_decl = decls.iter().find(|(_, d)| {
                d.name == *type_name && matches!(d.kind.as_str(), "struct" | "enum" | "trait")
            });
            let mut methods: Vec<&RustDeclaration> = decls
                .iter()
                .filter(|(_, d)| {
                    d.kind == "fn"
                        && d.container.as_deref().is_some_and(|c| {
                            c == *type_name || c.ends_with(&format!("::{type_name}"))
                        })
                })
                .map(|(_, d)| d)
                .collect();

            // Prioritize members sharing prefix or substring with the missing member.
            let miss_lower = missing_member.to_ascii_lowercase();
            methods.sort_by_key(|d| {
                let nl = d.name.to_ascii_lowercase();
                let score = if nl.contains(&miss_lower) || miss_lower.contains(&nl) {
                    0
                } else if common_prefix_len(&nl, &miss_lower) >= 3 {
                    1
                } else {
                    2
                };
                (score, d.start_line)
            });

            let mut parts = Vec::new();
            if let Some((rel, td)) = type_decl {
                parts.push(format!("{type_name} ({rel}:{})", td.start_line));
                if *want_fields {
                    if let Some(ref fields) = td.members {
                        let shown: Vec<&str> =
                            fields.iter().take(MAX_MEMBERS_PER_HINT).map(String::as_str).collect();
                        if !shown.is_empty() {
                            parts.push(format!("fields: {}", shown.join(", ")));
                        }
                    }
                }
            } else if !methods.is_empty() {
                parts.push(type_name.clone());
            }

            if !*want_fields && !methods.is_empty() {
                let shown: Vec<&str> = methods
                    .iter()
                    .take(MAX_MEMBERS_PER_HINT)
                    .map(|d| d.signature.as_str())
                    .collect();
                parts.push(format!("methods: {}", shown.join(" | ")));
            } else if *want_fields && parts.len() <= 1 {
                if let Some((_, td)) = type_decl {
                    parts.push(td.signature.clone());
                }
            }

            (!parts.is_empty() && (parts.len() > 1 || type_decl.is_some()))
                .then(|| parts.join(" -> "))
        }
        LookupRequest::SymbolMatch { name } => {
            let needle = name.to_ascii_lowercase();
            let mut matches: Vec<(u8, &str, &RustDeclaration)> = decls
                .iter()
                .filter(|(_, d)| d.kind != "impl")
                .filter_map(|(rel, d)| {
                    let dl = d.name.to_ascii_lowercase();
                    let rank = if d.name == *name {
                        0
                    } else if dl == needle {
                        1
                    } else if dl.contains(&needle) || needle.contains(&dl) {
                        2
                    } else if common_prefix_len(&dl, &needle) >= 4 {
                        3
                    } else {
                        return None;
                    };
                    Some((rank, rel.as_str(), d))
                })
                .collect();
            matches.sort_by_key(|(r, rel, d)| (*r, *rel, d.start_line));
            if matches.is_empty() {
                return None;
            }
            let rendered: Vec<String> = matches
                .into_iter()
                .take(4)
                .map(|(_, rel, d)| format!("{} ({rel}:{})", d.signature, d.start_line))
                .collect();
            Some(format!("'{name}' candidates: {}", rendered.join(" | ")))
        }
        LookupRequest::CallSignature { func_name } => {
            let matches: Vec<String> = decls
                .iter()
                .filter(|(_, d)| d.kind == "fn" && d.name == *func_name)
                .take(4)
                .map(|(rel, d)| format!("{} ({rel}:{})", d.signature, d.start_line))
                .collect();
            (!matches.is_empty()).then(|| format!("'{func_name}' signature: {}", matches.join(" | ")))
        }
    }
}

fn normalize_rust_type_name(raw: &str) -> String {
    let mut s = raw.trim();
    while let Some(rest) = s.strip_prefix('&') {
        s = rest.trim_start();
        if s.starts_with('\'') {
            if let Some(sp) = s.find(char::is_whitespace) {
                s = s[sp..].trim_start();
            }
        }
        if let Some(rest) = s.strip_prefix("mut ") {
            s = rest.trim_start();
        }
    }
    if let Some(pos) = s.find('<') {
        s = &s[..pos];
    }
    s.rsplit("::").next().unwrap_or(s).trim().to_string()
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(ca, cb)| ca == cb)
        .count()
}
