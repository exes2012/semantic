use std::collections::HashMap;
use std::fs;
use std::path::Path;

use tree_sitter::{Node, Parser};

use super::extract_ts::unwrap_ts_expr;
use super::model::{Def, FileLang};

/// Reads and parses `def.file` on demand with tree-sitter, locates the AST node for `def`,
/// and runs `f(&source, def_node, lang)`.
pub(super) fn with_parsed_def_node<T>(
    root: &Path,
    def: &Def,
    file_text_cache: &mut HashMap<String, String>,
    f: impl FnOnce(&str, Node<'_>, FileLang) -> T,
) -> Result<T, String> {
    let rel_norm = def.file.replace('\\', "/");
    if !file_text_cache.contains_key(&rel_norm) {
        let abs = root.join(&rel_norm);
        let text = fs::read_to_string(&abs)
            .map_err(|e| format!("Failed to read '{}' for AST parse: {e}", def.file))?;
        file_text_cache.insert(rel_norm.clone(), text);
    }
    let source = &file_text_cache[&rel_norm];
    let lang = detect_code_lang(&rel_norm);

    let mut parser = Parser::new();
    match lang {
        FileLang::CSharp => parser
            .set_language(&tree_sitter_c_sharp::LANGUAGE.into())
            .map_err(|e| format!("Failed to init tree-sitter-c-sharp: {e}"))?,
        FileLang::Ts => parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .map_err(|e| format!("Failed to init tree-sitter-typescript: {e}"))?,
        FileLang::Tsx => parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
            .map_err(|e| format!("Failed to init tree-sitter-tsx: {e}"))?,
        _ => parser
            .set_language(&tree_sitter_rust::LANGUAGE.into())
            .map_err(|e| format!("Failed to init tree-sitter-rust: {e}"))?,
    }
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| format!("Tree-sitter parse returned None for '{}'", def.file))?;

    let root_node = tree.root_node();
    let fn_node = find_def_ast_node(root_node, def, lang).ok_or_else(|| {
        format!(
            "Could not locate AST body for '{}' at {}:{}",
            def.qualified, def.file, def.line
        )
    })?;
    Ok(f(source, fn_node, lang))
}

fn detect_code_lang(rel_norm: &str) -> FileLang {
    let ext = rel_norm
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "cs" => FileLang::CSharp,
        "ts" | "mts" | "cts" => FileLang::Ts,
        "tsx" | "js" | "jsx" | "mjs" | "cjs" => FileLang::Tsx,
        _ => FileLang::Rust,
    }
}

fn find_def_ast_node<'a>(root: Node<'a>, def: &Def, lang: FileLang) -> Option<Node<'a>> {
    let mut best_exact: Option<Node<'a>> = None;
    let mut best_enclosing: Option<(usize, Node<'a>)> = None;
    let mut stack = vec![root];

    while let Some(node) = stack.pop() {
        let resolved_node = match lang {
            FileLang::CSharp => matches!(
                node.kind(),
                "method_declaration"
                    | "constructor_declaration"
                    | "destructor_declaration"
                    | "operator_declaration"
                    | "property_declaration"
            )
            .then_some(node),
            FileLang::Ts | FileLang::Tsx => match node.kind() {
                "function_declaration"
                | "generator_function_declaration"
                | "method_definition"
                | "abstract_method_signature"
                | "method_signature"
                | "arrow_function"
                | "function_expression"
                | "generator_function" => Some(node),
                "variable_declarator" | "public_field_definition" => {
                    node.child_by_field_name("value").and_then(|v| {
                        let inner = unwrap_ts_expr(v);
                        matches!(
                            inner.kind(),
                            "arrow_function" | "function_expression" | "generator_function"
                        )
                        .then_some(inner)
                    })
                }
                _ => None,
            },
            _ => matches!(node.kind(), "function_item" | "function_signature_item").then_some(node),
        };

        if let Some(target_node) = resolved_node {
            let start = node.start_position().row + 1;
            let end = node.end_position().row + 1;
            if start == def.line && end == def.end_line {
                best_exact = Some(target_node);
                break;
            }
            if start == def.line {
                best_exact = Some(target_node);
            } else if start <= def.line && def.line <= end {
                let span = end.saturating_sub(start);
                if best_enclosing.is_none_or(|(best_span, _)| span < best_span) {
                    best_enclosing = Some((span, target_node));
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
