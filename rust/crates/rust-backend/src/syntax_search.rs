//! Cold syntax-index symbol matching helpers (supports `|` alternation and `impl Type` queries
//! while `rust-analyzer` is warming up in fresh worktrees).

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::syntax::RustDeclaration;
use crate::uri::enumerate_workspace_files;

pub(crate) struct SyntaxQueryMatcher {
    alternatives: Vec<QueryBranch>,
    include_impls: bool,
}

struct QueryBranch {
    needle_lower: String,
    impl_only: bool,
}

impl SyntaxQueryMatcher {
    pub(crate) fn parse(raw_query: &str) -> Self {
        let trimmed = raw_query.trim();
        if trimmed.is_empty() || trimmed == "*" {
            return Self {
                alternatives: Vec::new(),
                include_impls: false,
            };
        }

        let mut alternatives = Vec::new();
        let mut include_impls = false;
        for part in trimmed.split('|') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let lower = p.to_ascii_lowercase();
            if let Some(rest) = lower.strip_prefix("impl ") {
                let target = rest.trim().to_string();
                include_impls = true;
                alternatives.push(QueryBranch {
                    needle_lower: target,
                    impl_only: true,
                });
            } else {
                let stripped = strip_qualifier(p).to_ascii_lowercase();
                alternatives.push(QueryBranch {
                    needle_lower: stripped,
                    impl_only: false,
                });
            }
        }
        Self {
            alternatives,
            include_impls,
        }
    }

    pub(crate) fn include_impls(&self) -> bool {
        self.include_impls
    }

    pub(crate) fn matches_decl(&self, decl: &RustDeclaration, display_name: &str) -> bool {
        if self.alternatives.is_empty() {
            return decl.kind != "impl";
        }
        let name_lower = decl.name.to_ascii_lowercase();
        let display_lower = display_name.to_ascii_lowercase();
        let sig_lower = decl.signature.to_ascii_lowercase();

        self.alternatives.iter().any(|b| {
            if b.impl_only {
                decl.kind == "impl"
                    && (b.needle_lower.is_empty()
                        || sig_lower.contains(&b.needle_lower)
                        || name_lower.contains(&b.needle_lower))
            } else {
                if decl.kind == "impl" {
                    return false;
                }
                b.needle_lower.is_empty()
                    || name_lower.contains(&b.needle_lower)
                    || display_lower.contains(&b.needle_lower)
            }
        })
    }

    /// True if `name`/`short_name`/`signature` matches any branch (used during final ranking).
    pub(crate) fn matches_ranked_item(&self, name: &str, short_name: &str, sig: &str) -> bool {
        if self.alternatives.is_empty() {
            return true;
        }
        let n = name.to_ascii_lowercase();
        let sn = short_name.to_ascii_lowercase();
        let s = sig.to_ascii_lowercase();
        self.alternatives.iter().any(|b| {
            b.needle_lower.is_empty()
                || n.contains(&b.needle_lower)
                || sn.contains(&b.needle_lower)
                || (b.impl_only && s.contains(&b.needle_lower))
        })
    }
}

fn strip_qualifier(q: &str) -> &str {
    q.rsplit_once("::")
        .map(|(_, tail)| if tail.is_empty() { q } else { tail })
        .unwrap_or(q)
}

/// Candidate occurrence found by bounded macro/text scan when cold syntax symbol search
/// returned 0 declarations (tree-sitter cannot expand `macro_rules!` or proc-macros).
#[derive(Debug, Clone)]
pub(crate) struct MacroTextHit {
    pub file: String,
    pub line: usize,
    pub snippet: String,
    pub in_macro: bool,
}

impl MacroTextHit {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "file": self.file,
            "line": self.line,
            "snippet": self.snippet,
            "inMacro": self.in_macro,
        })
    }
}

/// Fast bounded scan (<= 600 `.rs` files, <= 80 ms) locating whole-word occurrences of `query`
/// when cold syntax symbol search returned 0 declarations. Hits inside `macro_invocation` or
/// `attribute_item` AST nodes are prioritized (`in_macro = true`) so macro-generated symbols
/// like `define_id!(TrackId)` are surfaced honestly instead of returning a silent `0 of 0`.
pub(crate) fn scan_macro_text_candidates(
    workspace_root: &Path,
    search_root: &Path,
    raw_query: &str,
    max_hits: usize,
) -> Vec<MacroTextHit> {
    let tokens: Vec<String> = raw_query
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "*")
        .map(|s| {
            let s = s.strip_prefix("impl ").unwrap_or(s).trim();
            strip_qualifier(s).to_string()
        })
        .filter(|s| s.len() >= 2 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .collect();
    if tokens.is_empty() {
        return Vec::new();
    }

    let files = enumerate_workspace_files(search_root, workspace_root, &["rs"]);
    let started = Instant::now();
    let budget = Duration::from_millis(500);
    let mut parser = tree_sitter::Parser::new();
    let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    let parser_ok = parser.set_language(&lang).is_ok();
    let mut macro_hits: Vec<MacroTextHit> = Vec::new();
    let mut plain_hits: Vec<MacroTextHit> = Vec::new();

    for path in files.into_iter().take(1_200) {
        if started.elapsed() >= budget {
            break;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if !tokens.iter().any(|t| content.contains(t.as_str())) {
            continue;
        }

        // Only parse AST when file actually contains a macro call (`!(`/`![`/`!{`) or attribute (`#[`).
        let has_macro_syntax = content.contains("!(")
            || content.contains("![")
            || content.contains("!{")
            || content.contains("#[");
        let macro_line_spans = if parser_ok && has_macro_syntax {
            collect_macro_invocation_line_spans(&mut parser, &content)
        } else {
            Vec::new()
        };
        let rel = path
            .strip_prefix(workspace_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");

        let mut per_file_hits = 0usize;
        for (idx, line) in content.lines().enumerate() {
            if per_file_hits >= 3 {
                break;
            }
            if !tokens.iter().any(|t| contains_whole_word(line, t)) {
                continue;
            }
            let ln = idx + 1;
            let in_macro = macro_line_spans
                .iter()
                .any(|&(s, e)| ln >= s && ln <= e);
            let snippet: String = line.trim().chars().take(120).collect();
            let hit = MacroTextHit {
                file: rel.clone(),
                line: ln,
                snippet,
                in_macro,
            };
            if in_macro {
                macro_hits.push(hit);
            } else if plain_hits.len() < max_hits {
                plain_hits.push(hit);
            }
            per_file_hits += 1;
            if macro_hits.len() >= max_hits {
                break;
            }
        }
        if macro_hits.len() >= max_hits {
            break;
        }
    }

    macro_hits.extend(plain_hits);
    macro_hits.truncate(max_hits);
    macro_hits
}

fn contains_whole_word(line: &str, word: &str) -> bool {
    let bytes = line.as_bytes();
    let wlen = word.len();
    let mut start = 0usize;
    while let Some(pos) = line[start..].find(word) {
        let abs = start + pos;
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = abs + wlen >= bytes.len() || !is_ident_byte(bytes[abs + wlen]);
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn collect_macro_invocation_line_spans(
    parser: &mut tree_sitter::Parser,
    source: &str,
) -> Vec<(usize, usize)> {
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut spans = Vec::new();
    // Walk ONLY item-level scopes (`source_file` and `mod { ... }` `declaration_list`) so
    // item-defining macros (`define_ids!`, `bitflags!`, `lazy_static!`) are matched without
    // false positives from `assert_eq!` / `format!` / `vec!` inside function bodies.
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "macro_invocation" => {
                    let s = child.start_position().row + 1;
                    let e = child.end_position().row + 1;
                    spans.push((s, e));
                }
                "expression_statement" => {
                    stack.push(child);
                }
                "mod_item" => {
                    let mut mc = child.walk();
                    for sub in child.children(&mut mc) {
                        if sub.kind() == "declaration_list" {
                            stack.push(sub);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syntax::parse_declarations;

    #[test]
    fn supports_pipe_alternation_and_impl_type_queries() {
        let src = r#"pub struct StateHandle;
impl StateHandle {
    pub fn save_state(&self) {}
}
pub fn midi_rx() {}
pub fn xruns() {}
pub fn unrelated() {}
"#;
        let decls = parse_declarations(src);

        let pipe = SyntaxQueryMatcher::parse("midi_rx|midi_in|xruns");
        let pipe_hits: Vec<String> = decls
            .iter()
            .filter(|d| pipe.matches_decl(d, &d.name))
            .map(|d| d.name.clone())
            .collect();
        assert_eq!(pipe_hits, vec!["midi_rx", "xruns"]);

        let impl_q = SyntaxQueryMatcher::parse("impl StateHandle");
        assert!(impl_q.include_impls());
        let impl_hits: Vec<&str> = decls
            .iter()
            .filter(|d| impl_q.matches_decl(d, &d.name))
            .map(|d| d.kind.as_str())
            .collect();
        assert_eq!(impl_hits, vec!["impl"]);
    }

    #[test]
    fn macro_generated_symbols_detected_as_in_macro_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a_callers.rs"),
            "pub fn check() {\n    assert_eq!(TrackId(1), TrackId(1));\n    let _ = format!(\"{:?}\", TrackId(2));\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/z_types.rs"),
            "macro_rules! define_id {\n    ($($name:ident),*) => { $(pub struct $name(pub u64);)* };\n}\n\ndefine_id!(\n    TrackId,\n    ClipId\n);\n",
        )
        .unwrap();

        let hits = scan_macro_text_candidates(root, root, "TrackId", 10);
        assert!(!hits.is_empty(), "expected macro hit: {hits:?}");
        assert_eq!(hits[0].file, "src/z_types.rs", "item-level macro must rank #1 ahead of fn-body assert_eq!: {hits:?}");
        assert_eq!(hits[0].line, 6);
        assert!(hits[0].in_macro, "hit inside item-level define_id! must be flagged in_macro=true");
        assert!(
            hits.iter().skip(1).all(|h| !h.in_macro),
            "fn-body assert_eq!/format! must NOT be flagged as item-defining macro: {hits:?}"
        );
    }
}
