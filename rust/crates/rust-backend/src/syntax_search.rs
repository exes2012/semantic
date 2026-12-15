//! Cold syntax-index symbol matching helpers (supports `|` alternation and `impl Type` queries
//! while `rust-analyzer` is warming up in fresh worktrees).

use crate::syntax::RustDeclaration;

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
}
