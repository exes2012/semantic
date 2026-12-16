//! Workspace-wide caller discovery, prefix spelling, and code/macro path rewriting for `move_items`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::uri::enumerate_workspace_files;

use super::plan::{format_mod_path, is_ident_byte, rust_module_segments, same_path_ci, strip_prefix_ci};
use super::use_ast::{collect_use_declarations, rewrite_use_declaration, UseDeclSpan};

/// Planned reference rewrite for one caller file across the workspace.
#[derive(Debug, Clone)]
pub(crate) struct CallerRewrite {
    pub(crate) path: PathBuf,
    pub(crate) rel_path: String,
    pub(crate) original: String,
    pub(crate) rewritten: String,
    pub(crate) is_external: bool,
    pub(crate) caller_mod_segs: Option<Vec<String>>,
}

/// Aggregated workspace reference update plan.
pub(crate) struct WorkspaceRefPlan {
    pub(crate) rewrites: Vec<CallerRewrite>,
    pub(crate) warnings: Vec<String>,
}

/// Scans ALL `.rs` files across `workspace_root` (including sibling workspace crates and
/// `tests/*.rs`) to plan reference updates for moved symbols.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn plan_workspace_reference_updates(
    workspace_root: &Path,
    crate_root: &Path,
    crate_ident: Option<&str>,
    src_path: &Path,
    dst_path: &Path,
    src_mod_segs: &[String],
    dst_mod_segs: &[String],
    moved_symbol_names: &[String],
    moved_name_set: &HashSet<String>,
    staged_files: &[(PathBuf, String)],
    rel_fn: impl Fn(&Path) -> String,
) -> WorkspaceRefPlan {
    let mut rewrites = Vec::new();
    let mut warnings = Vec::new();
    if src_mod_segs == dst_mod_segs || moved_name_set.is_empty() {
        return WorkspaceRefPlan { rewrites, warnings };
    }

    let all_rs = enumerate_workspace_files(workspace_root, workspace_root, &["rs"]);
    let crate_src_dir = crate_root.join("src");
    let src_leaf = src_mod_segs.last().map(String::as_str).unwrap_or("");

    for fpath in all_rs {
        if same_path_ci(&fpath, src_path) || same_path_ci(&fpath, dst_path) {
            continue;
        }
        let current_text = if let Some((_, staged)) =
            staged_files.iter().find(|(p, _)| same_path_ci(p, &fpath))
        {
            staged.clone()
        } else {
            match tokio::fs::read_to_string(&fpath).await {
                Ok(s) => s,
                Err(_) => continue,
            }
        };

        let mentions_symbol = moved_symbol_names
            .iter()
            .any(|n| current_text.contains(n.as_str()));
        let mentions_glob = !src_leaf.is_empty()
            && current_text.contains(src_leaf)
            && current_text.contains("::*");
        if !mentions_symbol && !mentions_glob {
            continue;
        }

        let is_inside_owning_src = strip_prefix_ci(&crate_src_dir, &fpath).is_some();
        let f_mod_segs = if is_inside_owning_src {
            rust_module_segments(crate_root, &fpath)
        } else {
            None
        };
        let is_external = !is_inside_owning_src;

        let prefixes = compute_src_prefixes_for_file(
            src_mod_segs,
            dst_mod_segs,
            f_mod_segs.as_deref(),
            crate_ident,
            is_external,
        );
        if prefixes.is_empty() {
            continue;
        }

        let line_ending = if current_text.contains("\r\n") { "\r\n" } else { "\n" };
        let mut rewritten = current_text.clone();
        for (src_pref, dst_pref) in &prefixes {
            rewritten = rewrite_references_in_file(
                &rewritten,
                src_pref,
                dst_pref,
                moved_name_set,
                line_ending,
                false,
            );
        }

        if rewritten != current_text {
            let rel_path = rel_fn(&fpath);
            for (src_pref, _) in &prefixes {
                for (ln, sym) in find_residual_macro_refs(&rewritten, src_pref, moved_name_set) {
                    warnings.push(format!(
                        "Macro invocation at '{rel_path}:{ln}' still mentions '{src_pref}::{sym}'; inspect manually."
                    ));
                }
            }
            rewrites.push(CallerRewrite {
                path: fpath,
                rel_path,
                original: current_text,
                rewritten,
                is_external,
                caller_mod_segs: f_mod_segs,
            });
        }
    }

    WorkspaceRefPlan { rewrites, warnings }
}

/// Computes all `(src_prefix, dst_prefix)` spelling pairs valid inside `caller_file`.
pub(crate) fn compute_src_prefixes_for_file(
    src_segs: &[String],
    dst_segs: &[String],
    caller_segs: Option<&[String]>,
    crate_ident: Option<&str>,
    is_external_target: bool,
) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut push_pair = |a: String, b: String| {
        if a != b && seen.insert((a.clone(), b.clone())) {
            pairs.push((a, b));
        }
    };

    if !is_external_target {
        push_pair(format_mod_path(src_segs), format_mod_path(dst_segs));
    }

    if let Some(c_segs) = caller_segs {
        // Parent / ancestor module (`lib.rs`, `sub/mod.rs`): both `self::<child>` and bare `<child>`.
        if src_segs.len() > c_segs.len()
            && dst_segs.len() > c_segs.len()
            && src_segs[..c_segs.len()] == *c_segs
            && dst_segs[..c_segs.len()] == *c_segs
        {
            let rel_src = src_segs[c_segs.len()..].join("::");
            let rel_dst = dst_segs[c_segs.len()..].join("::");
            push_pair(format!("self::{rel_src}"), format!("self::{rel_dst}"));
            push_pair(rel_src, rel_dst);
        }

        // Sibling relative `super::<src_leaf>` -> `super::<dst_leaf>`, plus child-of-src `super::` -> `super::<dst_leaf>`.
        if !c_segs.is_empty() && !dst_segs.is_empty() {
            if !src_segs.is_empty() {
                let c_parent = &c_segs[..c_segs.len() - 1];
                let s_parent = &src_segs[..src_segs.len() - 1];
                let d_parent = &dst_segs[..dst_segs.len() - 1];
                if c_parent == s_parent && s_parent == d_parent {
                    push_pair(
                        format!("super::{}", src_segs.last().unwrap()),
                        format!("super::{}", dst_segs.last().unwrap()),
                    );
                }
            }
            if c_segs.len() == src_segs.len() + 1
                && c_segs[..src_segs.len()] == *src_segs
                && dst_segs.len() == src_segs.len() + 1
                && dst_segs[..src_segs.len()] == *src_segs
            {
                push_pair(
                    "super".to_string(),
                    format!("super::{}", dst_segs.last().unwrap()),
                );
            }
        }
    }

    // External callers (`tests/*.rs` or sibling workspace crates): `<crate_ident>::alpha` -> `<crate_ident>::beta`.
    if is_external_target {
        if let Some(ident) = crate_ident {
            let s = if src_segs.is_empty() {
                ident.to_string()
            } else {
                format!("{ident}::{}", src_segs.join("::"))
            };
            let d = if dst_segs.is_empty() {
                ident.to_string()
            } else {
                format!("{ident}::{}", dst_segs.join("::"))
            };
            push_pair(s, d);
        }
    }

    pairs
}

/// Strips stale `use <src_prefix>::<MovedSym>;` imports inside the destination file itself
/// and replaces `<src_prefix>::<MovedSym>` calls with bare `<MovedSym>`.
pub(crate) fn strip_moved_imports_and_qualifiers_in_dst(
    source: &str,
    src_prefix: &str,
    moved: &HashSet<String>,
    line_ending: &str,
) -> String {
    rewrite_references_in_file(source, src_prefix, "", moved, line_ending, true)
}

/// Rewrites AST `use_declaration` spans and qualified code/macro paths in one Rust file.
pub(crate) fn rewrite_references_in_file(
    source: &str,
    src_prefix: &str,
    dst_prefix: &str,
    moved: &HashSet<String>,
    line_ending: &str,
    drop_moved_in_dst: bool,
) -> String {
    let src_segs: Vec<String> = src_prefix.split("::").map(ToString::to_string).collect();
    let dst_segs: Vec<String> = if dst_prefix.is_empty() {
        Vec::new()
    } else {
        dst_prefix.split("::").map(ToString::to_string).collect()
    };

    let use_decls = collect_use_declarations(source);
    let body_without_uses = build_body_excluding_spans(source, &use_decls);

    let mut use_edits: Vec<(usize, usize, String)> = Vec::new();
    for decl in &use_decls {
        if let Some(replacement) = rewrite_use_declaration(
            decl,
            &src_segs,
            &dst_segs,
            moved,
            &body_without_uses,
            line_ending,
            drop_moved_in_dst,
        ) {
            use_edits.push((decl.full_start, decl.end, replacement));
        }
    }

    let mut out = String::with_capacity(source.len() + 64);
    let mut cursor = 0usize;
    for decl in &use_decls {
        if decl.full_start > cursor {
            let chunk = &source[cursor..decl.full_start];
            out.push_str(&rewrite_code_chunk(
                chunk,
                src_prefix,
                dst_prefix,
                moved,
                drop_moved_in_dst,
            ));
        }
        if let Some((_, _, repl)) = use_edits
            .iter()
            .find(|(s, e, _)| *s == decl.full_start && *e == decl.end)
        {
            if repl.is_empty() {
                let mut next = decl.end;
                if source[next..].starts_with("\r\n") {
                    next += 2;
                } else if source[next..].starts_with('\n') {
                    next += 1;
                }
                cursor = next;
                continue;
            }
            out.push_str(repl);
        } else {
            out.push_str(&source[decl.full_start..decl.end]);
        }
        cursor = decl.end;
    }

    if cursor < source.len() {
        out.push_str(&rewrite_code_chunk(
            &source[cursor..],
            src_prefix,
            dst_prefix,
            moved,
            drop_moved_in_dst,
        ));
    }

    out
}

fn rewrite_code_chunk(
    chunk: &str,
    src_prefix: &str,
    dst_prefix: &str,
    moved: &HashSet<String>,
    drop_moved_in_dst: bool,
) -> String {
    let mut updated = chunk.to_string();
    for sym in moved {
        let needle = format!("{src_prefix}::{sym}");
        let repl = if drop_moved_in_dst {
            sym.clone()
        } else {
            format!("{dst_prefix}::{sym}")
        };
        updated = replace_qualified_ident(&updated, &needle, &repl);
    }
    updated
}

fn replace_qualified_ident(text: &str, needle: &str, replacement: &str) -> String {
    if !text.contains(needle) {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let nlen = needle.len();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(rel_pos) = text[cursor..].find(needle) {
        let abs = cursor + rel_pos;
        let left_ok = abs == 0 || !(is_ident_byte(bytes[abs - 1]) || bytes[abs - 1] == b':');
        let right_ok = abs + nlen >= bytes.len() || !is_ident_byte(bytes[abs + nlen]);
        if left_ok && right_ok {
            out.push_str(&text[cursor..abs]);
            out.push_str(replacement);
            cursor = abs + nlen;
        } else {
            out.push_str(&text[cursor..abs + 1]);
            cursor = abs + 1;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn build_body_excluding_spans(source: &str, decls: &[UseDeclSpan]) -> String {
    if decls.is_empty() {
        return source.to_string();
    }
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0usize;
    for d in decls {
        if d.full_start > cursor {
            out.push_str(&source[cursor..d.full_start]);
        }
        cursor = cursor.max(d.end);
    }
    if cursor < source.len() {
        out.push_str(&source[cursor..]);
    }
    out
}

fn find_residual_macro_refs(
    source: &str,
    src_prefix: &str,
    moved: &HashSet<String>,
) -> Vec<(usize, String)> {
    let mut parser = tree_sitter::Parser::new();
    let lang: tree_sitter::Language = tree_sitter_rust::LANGUAGE.into();
    if parser.set_language(&lang).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        if node.kind() == "macro_invocation" {
            let txt = &source[node.start_byte()..node.end_byte()];
            for sym in moved {
                let needle = format!("{src_prefix}::{sym}");
                if txt.contains(&needle) {
                    hits.push((node.start_position().row + 1, sym.clone()));
                }
            }
            continue;
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            stack.push(ch);
        }
    }
    hits
}
