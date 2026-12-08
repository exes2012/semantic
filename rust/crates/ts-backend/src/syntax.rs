//! Instant `tree-sitter-typescript` AST outliner, skeleton generator, and Angular `.ts` ↔ `.html` companion resolver.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;
use tree_sitter::{Node, Parser};

/// A single extracted TypeScript/Angular declaration for fast outlines, symbol search, and targeted edits.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TsDeclaration {
    pub kind: String,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    /// 1-based column of the identifier token (for `ts:` symbol handles & LSP requests).
    pub name_column: usize,
    pub signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub angular: Option<AngularMeta>,
}

/// Extracted metadata from an Angular `@Component`, `@Directive`, `@Pipe`, `@Injectable`, or `@NgModule` decorator.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AngularMeta {
    pub decorator: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standalone: Option<bool>,
}

/// Resolved companion files for an Angular component (`.component.ts` ↔ `.component.html` / `.scss`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AngularCompanion {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
}

pub fn is_ts_or_js_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
            )
        })
}

pub fn is_tsx_or_jsx_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "tsx" | "jsx"))
}

pub fn is_html_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("html"))
}

pub fn is_ts_test_file(rel: &str) -> bool {
    let lower = rel.replace('\\', "/").to_ascii_lowercase();
    lower.ends_with(".spec.ts")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".spec.tsx")
        || lower.ends_with(".test.tsx")
        || lower.contains("/__tests__/")
        || lower.starts_with("e2e/")
        || lower.contains("/e2e/")
}

pub fn count_ts_prod_lines(rel: &str, content: &str) -> usize {
    if is_ts_test_file(rel) {
        0
    } else {
        content.lines().count()
    }
}

fn parse_ts_tree(source: &str, is_tsx: bool) -> Option<tree_sitter::Tree> {
    let mut parser = Parser::new();
    let lang = if is_tsx {
        tree_sitter_typescript::LANGUAGE_TSX.into()
    } else {
        tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
    };
    parser.set_language(&lang).ok()?;
    parser.parse(source, None)
}

/// Parses all top-level and class/interface member declarations in a TypeScript/JavaScript file.
pub fn parse_ts_declarations(source: &str, is_tsx: bool) -> Vec<TsDeclaration> {
    let Some(tree) = parse_ts_tree(source, is_tsx) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_ts_nodes(tree.root_node(), source, None, &mut out);
    out
}

fn collect_ts_nodes(node: Node, source: &str, container: Option<&str>, out: &mut Vec<TsDeclaration>) {
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match child.kind() {
            "export_statement" => {
                // Attach any decorators sitting directly on the export_statement to its declaration child.
                let export_decs = collect_decorators_text(child, source);
                let mut inner_cur = child.walk();
                for inner in child.children(&mut inner_cur) {
                    handle_decl_node(inner, source, container, &export_decs, out);
                }
            }
            _ => {
                handle_decl_node(child, source, container, &[], out);
            }
        }
    }
}

fn handle_decl_node(
    node: Node,
    source: &str,
    container: Option<&str>,
    outer_decorators: &[String],
    out: &mut Vec<TsDeclaration>,
) {
    match node.kind() {
        "class_declaration" | "abstract_class_declaration" => {
            let Some(name_node) = node.child_by_field_name("name") else {
                return;
            };
            let name = node_text(name_node, source).to_string();
            let mut decs = outer_decorators.to_vec();
            decs.extend(collect_decorators_text(node, source));
            let angular = parse_angular_meta(&decs);
            let members = extract_class_member_summaries(node, source);
            let mut sig = header_before_brace(node, source);
            if let Some(ref ng) = angular {
                let mut tags = vec![format!("@{}", ng.decorator)];
                if let Some(ref sel) = ng.selector {
                    tags.push(format!("selector='{sel}'"));
                }
                if let Some(ref tpl) = ng.template_url {
                    tags.push(format!("template='{tpl}'"));
                }
                sig = format!("[{}] {sig}", tags.join(" "));
            }
            out.push(TsDeclaration {
                kind: "class".to_string(),
                name: name.clone(),
                start_line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                name_column: name_node.start_position().column + 1,
                signature: sig,
                container: container.map(ToString::to_string),
                members: if members.is_empty() { None } else { Some(members) },
                angular,
            });
            if let Some(body) = node.child_by_field_name("body") {
                collect_class_members(body, source, &name, out);
            }
        }
        "interface_declaration" => {
            let Some(name_node) = node.child_by_field_name("name") else {
                return;
            };
            let name = node_text(name_node, source).to_string();
            let members = extract_interface_member_summaries(node, source);
            out.push(TsDeclaration {
                kind: "interface".to_string(),
                name,
                start_line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                name_column: name_node.start_position().column + 1,
                signature: header_before_brace(node, source),
                container: container.map(ToString::to_string),
                members: if members.is_empty() { None } else { Some(members) },
                angular: None,
            });
        }
        "type_alias_declaration" => {
            let Some(name_node) = node.child_by_field_name("name") else {
                return;
            };
            let name = node_text(name_node, source).to_string();
            out.push(TsDeclaration {
                kind: "type".to_string(),
                name,
                start_line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                name_column: name_node.start_position().column + 1,
                signature: compact_ws(node_text(node, source), 140),
                container: container.map(ToString::to_string),
                members: None,
                angular: None,
            });
        }
        "enum_declaration" => {
            let Some(name_node) = node.child_by_field_name("name") else {
                return;
            };
            let name = node_text(name_node, source).to_string();
            let members = extract_enum_members(node, source);
            out.push(TsDeclaration {
                kind: "enum".to_string(),
                name,
                start_line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                name_column: name_node.start_position().column + 1,
                signature: header_before_brace(node, source),
                container: container.map(ToString::to_string),
                members: if members.is_empty() { None } else { Some(members) },
                angular: None,
            });
        }
        "function_declaration" => {
            let Some(name_node) = node.child_by_field_name("name") else {
                return;
            };
            let name = node_text(name_node, source).to_string();
            out.push(TsDeclaration {
                kind: "function".to_string(),
                name,
                start_line: node.start_position().row + 1,
                end_line: node.end_position().row + 1,
                name_column: name_node.start_position().column + 1,
                signature: header_before_brace(node, source),
                container: container.map(ToString::to_string),
                members: None,
                angular: None,
            });
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut cur = node.walk();
            for child in node.children(&mut cur) {
                if child.kind() != "variable_declarator" {
                    continue;
                }
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                if name_node.kind() != "identifier" {
                    continue;
                }
                let name = node_text(name_node, source).to_string();
                let val = child.child_by_field_name("value");
                let kind = match val.map(|v| v.kind()) {
                    Some("arrow_function" | "function_expression") => "function",
                    _ => "const",
                };
                let sig = match val {
                    Some(v) if matches!(v.kind(), "arrow_function" | "function_expression") => {
                        header_before_brace(child, source)
                    }
                    _ => compact_ws(node_text(child, source), 140),
                };
                out.push(TsDeclaration {
                    kind: kind.to_string(),
                    name,
                    start_line: node.start_position().row + 1,
                    end_line: node.end_position().row + 1,
                    name_column: name_node.start_position().column + 1,
                    signature: sig,
                    container: container.map(ToString::to_string),
                    members: None,
                    angular: None,
                });
            }
        }
        "internal_module" | "module" => {
            if let Some(body) = node.child_by_field_name("body") {
                let ns_name = node
                    .child_by_field_name("name")
                    .map(|n| node_text(n, source));
                collect_ts_nodes(body, source, ns_name.or(container), out);
            }
        }
        _ => {}
    }
}

fn collect_class_members(body: Node, source: &str, class_name: &str, out: &mut Vec<TsDeclaration>) {
    let mut cur = body.walk();
    for child in body.children(&mut cur) {
        match child.kind() {
            "method_definition" | "abstract_method_signature" => {
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                let name = node_text(name_node, source).to_string();
                out.push(TsDeclaration {
                    kind: if name == "constructor" {
                        "constructor".to_string()
                    } else {
                        "method".to_string()
                    },
                    name,
                    start_line: child.start_position().row + 1,
                    end_line: child.end_position().row + 1,
                    name_column: name_node.start_position().column + 1,
                    signature: header_before_brace(child, source),
                    container: Some(class_name.to_string()),
                    members: None,
                    angular: None,
                });
            }
            "public_field_definition" => {
                let Some(name_node) = child.child_by_field_name("name") else {
                    continue;
                };
                let name = node_text(name_node, source).to_string();
                let raw = node_text(child, source);
                // Classify Angular signal/DI fields prominently (`input()`, `output()`, `signal()`, `computed()`, `inject()`).
                let kind = if raw.contains("input(") || raw.contains("input.<") || raw.contains("input.required") {
                    "input"
                } else if raw.contains("output(") || raw.contains("output<") {
                    "output"
                } else if raw.contains("computed(") {
                    "computed"
                } else if raw.contains("signal(") || raw.contains("signal<") || raw.contains("model(") {
                    "signal"
                } else if raw.contains("inject(") {
                    "inject"
                } else {
                    "field"
                };
                out.push(TsDeclaration {
                    kind: kind.to_string(),
                    name,
                    start_line: child.start_position().row + 1,
                    end_line: child.end_position().row + 1,
                    name_column: name_node.start_position().column + 1,
                    signature: compact_ws(raw, 130),
                    container: Some(class_name.to_string()),
                    members: None,
                    angular: None,
                });
            }
            _ => {}
        }
    }
}

fn extract_class_member_summaries(class_node: Node, source: &str) -> Vec<String> {
    let mut items = Vec::new();
    let Some(body) = class_node.child_by_field_name("body") else {
        return items;
    };
    let mut cur = body.walk();
    for child in body.children(&mut cur) {
        match child.kind() {
            "method_definition" | "abstract_method_signature" => {
                items.push(header_before_brace(child, source));
            }
            "public_field_definition" => {
                items.push(compact_ws(node_text(child, source), 110));
            }
            _ => {}
        }
        if items.len() >= 60 {
            break;
        }
    }
    items
}

fn extract_interface_member_summaries(iface_node: Node, source: &str) -> Vec<String> {
    let mut items = Vec::new();
    let Some(body) = iface_node.child_by_field_name("body") else {
        return items;
    };
    let mut cur = body.walk();
    for child in body.children(&mut cur) {
        if matches!(
            child.kind(),
            "property_signature" | "method_signature" | "index_signature"
        ) {
            items.push(compact_ws(node_text(child, source), 110));
        }
        if items.len() >= 60 {
            break;
        }
    }
    items
}

fn extract_enum_members(enum_node: Node, source: &str) -> Vec<String> {
    let mut items = Vec::new();
    let Some(body) = enum_node.child_by_field_name("body") else {
        return items;
    };
    let mut cur = body.walk();
    for child in body.children(&mut cur) {
        if matches!(child.kind(), "property_identifier" | "enum_assignment") {
            items.push(compact_ws(node_text(child, source), 90));
        }
        if items.len() >= 60 {
            break;
        }
    }
    items
}

fn collect_decorators_text(node: Node, source: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = node.walk();
    for child in node.children(&mut cur) {
        if child.kind() == "decorator" {
            out.push(node_text(child, source).to_string());
        }
    }
    out
}

fn parse_angular_meta(decorators: &[String]) -> Option<AngularMeta> {
    for raw in decorators {
        let trimmed = raw.trim();
        for kind in ["Component", "Directive", "Pipe", "Injectable", "NgModule"] {
            if trimmed.starts_with(&format!("@{kind}(")) || trimmed == format!("@{kind}") {
                let selector = extract_ts_prop_string(trimmed, "selector");
                let template_url = extract_ts_prop_string(trimmed, "templateUrl");
                let style_url = extract_ts_prop_string(trimmed, "styleUrl")
                    .or_else(|| extract_ts_prop_string(trimmed, "styleUrls"));
                let standalone = if trimmed.contains("standalone: true") || trimmed.contains("standalone:true") {
                    Some(true)
                } else if trimmed.contains("standalone: false") || trimmed.contains("standalone:false") {
                    Some(false)
                } else {
                    None
                };
                return Some(AngularMeta {
                    decorator: kind.to_string(),
                    selector,
                    template_url,
                    style_url,
                    standalone,
                });
            }
        }
    }
    None
}

fn extract_ts_prop_string(decorator_text: &str, prop: &str) -> Option<String> {
    let pattern = format!(r#"\b{prop}\s*:\s*\[?\s*['"]([^'"]+)['"]"#);
    let re = Regex::new(&pattern).ok()?;
    re.captures(decorator_text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Resolves the paired Angular template/component/style files for a `.ts` or `.html` file.
pub fn resolve_angular_companion(path: &Path, content: Option<&str>) -> Option<AngularCompanion> {
    let parent = path.parent()?;
    let file_name = path.file_name()?.to_str()?;

    if is_html_file(path) {
        let stem = file_name.strip_suffix(".html")?;
        let comp_ts = parent.join(format!("{stem}.ts"));
        let style = ["scss", "css", "less"]
            .iter()
            .map(|ext| parent.join(format!("{stem}.{ext}")))
            .find(|p| p.is_file());
        if comp_ts.is_file() {
            let selector = std::fs::read_to_string(&comp_ts)
                .ok()
                .and_then(|s| extract_ts_prop_string(&s, "selector"));
            return Some(AngularCompanion {
                template_path: None,
                component_path: Some(comp_ts),
                style_path: style,
                selector,
            });
        }
        return None;
    }

    if !is_ts_or_js_file(path) {
        return None;
    }

    let text_owned;
    let text = match content {
        Some(c) => c,
        None => {
            text_owned = std::fs::read_to_string(path).ok()?;
            &text_owned
        }
    };

    let selector = extract_ts_prop_string(text, "selector");
    let tpl_rel = extract_ts_prop_string(text, "templateUrl");
    let template_path = tpl_rel
        .as_deref()
        .map(|r| parent.join(r))
        .filter(|p| p.is_file())
        .or_else(|| {
            let stem = file_name.strip_suffix(".ts")?;
            let sibling = parent.join(format!("{stem}.html"));
            sibling.is_file().then_some(sibling)
        });

    let style_rel = extract_ts_prop_string(text, "styleUrl")
        .or_else(|| extract_ts_prop_string(text, "styleUrls"));
    let style_path = style_rel
        .as_deref()
        .map(|r| parent.join(r))
        .filter(|p| p.is_file())
        .or_else(|| {
            let stem = file_name.strip_suffix(".ts")?;
            ["scss", "css", "less"]
                .iter()
                .map(|ext| parent.join(format!("{stem}.{ext}")))
                .find(|p| p.is_file())
        });

    if template_path.is_some() || selector.is_some() {
        Some(AngularCompanion {
            template_path,
            component_path: None,
            style_path,
            selector,
        })
    } else {
        None
    }
}

/// Scans an Angular `.html` template for references to a component member/signal/method name.
/// Returns `(1-based line, trimmed line text)` pairs.
pub fn find_html_member_references(html_content: &str, symbol_name: &str) -> Vec<(usize, String)> {
    let trimmed = symbol_name.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let pattern = format!(r"\b{}\b", regex::escape(trimmed));
    let Ok(re) = Regex::new(&pattern) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    for (idx, line) in html_content.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("<!--") && t.ends_with("-->") {
            continue;
        }
        // Match inside Angular template expressions: `{{ ... }}`, `(...)="..."`, `[...]="..."`, `*ng...="..."`, `@if (...)`, `@for (...)`, `@let ...`
        if re.is_match(t)
            && (t.contains("{{")
                || t.contains("}}")
                || t.contains('(')
                || t.contains('[')
                || t.contains("@if")
                || t.contains("@for")
                || t.contains("@switch")
                || t.contains("@let")
                || t.contains("*ng")
                || t.contains("=\""))
        {
            hits.push((idx + 1, t.chars().take(160).collect()));
        }
    }
    hits
}

/// Generates a compact TypeScript/Angular code skeleton (imports + signatures without method bodies).
pub fn build_ts_skeleton(rel: &str, source: &str, is_tsx: bool) -> String {
    let decls = parse_ts_declarations(source, is_tsx);
    let mut out = format!("// Skeleton: {rel}\n");
    for line in source.lines().take(60) {
        let t = line.trim();
        if t.starts_with("import ") {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push('\n');
    let mut current_container: Option<&str> = None;
    for d in &decls {
        if let Some(ref c) = d.container {
            if current_container != Some(c.as_str()) {
                current_container = Some(c.as_str());
            }
            out.push_str(&format!("  {} // L{}-{}\n", d.signature, d.start_line, d.end_line));
        } else {
            if current_container.is_some() {
                out.push_str("}\n\n");
                current_container = None;
            }
            if d.kind == "class" || d.kind == "interface" || d.kind == "enum" {
                out.push_str(&format!("{} {{ // L{}-{}\n", d.signature, d.start_line, d.end_line));
                if d.kind != "class" {
                    if let Some(ref ms) = d.members {
                        for m in ms {
                            out.push_str(&format!("  {m}\n"));
                        }
                    }
                    out.push_str("}\n\n");
                } else {
                    current_container = Some(d.name.as_str());
                }
            } else {
                out.push_str(&format!("{} // L{}-{}\n", d.signature, d.start_line, d.end_line));
            }
        }
    }
    if current_container.is_some() {
        out.push_str("}\n");
    }
    out
}

/// Outlines an Angular `.html` template: custom component tags (`app-*`, `fc-*`, `opt-*`), control flow blocks, and bindings.
pub fn parse_angular_html_outline(html: &str) -> Vec<TsDeclaration> {
    let tag_re = Regex::new(r"<([a-z][a-z0-9]*(?:-[a-z0-9]+)+)\b").ok();
    let mut out = Vec::new();
    for (idx, line) in html.lines().enumerate() {
        let t = line.trim();
        if t.starts_with("@if") || t.starts_with("@for") || t.starts_with("@switch") || t.starts_with("@defer") {
            let kind = t.split_whitespace().next().unwrap_or("@block").to_string();
            out.push(TsDeclaration {
                kind: "template-block".to_string(),
                name: kind,
                start_line: idx + 1,
                end_line: idx + 1,
                name_column: 1,
                signature: compact_ws(t, 120),
                container: None,
                members: None,
                angular: None,
            });
            continue;
        }
        if let Some(ref re) = tag_re {
            if let Some(cap) = re.captures(t) {
                let tag = cap[1].to_string();
                out.push(TsDeclaration {
                    kind: "component-tag".to_string(),
                    name: tag,
                    start_line: idx + 1,
                    end_line: idx + 1,
                    name_column: 1,
                    signature: compact_ws(t, 120),
                    container: None,
                    members: None,
                    angular: None,
                });
            }
        }
    }
    out
}

fn node_text<'a>(node: Node, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

fn header_before_brace(node: Node, source: &str) -> String {
    let raw = node_text(node, source);
    let cut = raw
        .find('{')
        .unwrap_or(raw.len());
    compact_ws(&raw[..cut], 140)
}

fn compact_ws(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars + 4));
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_angular_22_component_signals_methods_and_html_bindings() {
        let src = r#"
import { Component, computed, inject, input, output, signal } from '@angular/core';
import { OrderService } from './order.service';

@Component({
  selector: 'fc-order-card',
  standalone: true,
  templateUrl: './order-card.component.html',
  styleUrl: './order-card.component.scss',
})
export class OrderCardComponent {
  private readonly orders = inject(OrderService);
  readonly orderId = input.required<string>();
  readonly saved = output<string>();
  readonly loading = signal(false);
  readonly title = computed(() => `Order ${this.orderId()}`);

  async submitOrder(note: string): Promise<void> {
    this.loading.set(true);
    this.saved.emit(note);
  }
}
"#;
        let decls = parse_ts_declarations(src, false);
        let cls = decls.iter().find(|d| d.name == "OrderCardComponent").expect("class");
        assert_eq!(cls.kind, "class");
        let ng = cls.angular.as_ref().expect("angular metadata");
        assert_eq!(ng.decorator, "Component");
        assert_eq!(ng.selector.as_deref(), Some("fc-order-card"));
        assert_eq!(ng.template_url.as_deref(), Some("./order-card.component.html"));
        assert_eq!(ng.standalone, Some(true));

        assert_eq!(
            decls.iter().find(|d| d.name == "orderId").map(|d| d.kind.as_str()),
            Some("input")
        );
        assert_eq!(
            decls.iter().find(|d| d.name == "saved").map(|d| d.kind.as_str()),
            Some("output")
        );
        assert_eq!(
            decls.iter().find(|d| d.name == "loading").map(|d| d.kind.as_str()),
            Some("signal")
        );
        assert_eq!(
            decls.iter().find(|d| d.name == "title").map(|d| d.kind.as_str()),
            Some("computed")
        );
        assert_eq!(
            decls.iter().find(|d| d.name == "orders").map(|d| d.kind.as_str()),
            Some("inject")
        );
        assert_eq!(
            decls.iter().find(|d| d.name == "submitOrder").map(|d| d.kind.as_str()),
            Some("method")
        );

        let html = r#"
@if (loading()) {
  <fc-spinner />
} @else {
  <button (click)="submitOrder('ok')">{{ title() }}</button>
}
"#;
        let hits = find_html_member_references(html, "submitOrder");
        assert_eq!(hits.len(), 1);
        assert!(hits[0].1.contains("submitOrder('ok')"));
        assert_eq!(find_html_member_references(html, "unusedMethod").len(), 0);
    }
}
