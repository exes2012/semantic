use std::collections::HashMap;

use super::graph::{EdgeId, EdgeKind, GraphEdge, GraphNode, NodeId};
use super::model::{Def, DefKind, Occ, OccKind};
use super::FactIndex;

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_occ_edges(
    index: &FactIndex,
    enclosing_def: &Def,
    src_node: NodeId,
    occ: &Occ,
    def_to_node: &[NodeId],
    nodes: &[GraphNode],
    edges: &mut Vec<GraphEdge>,
    edge_index_by_key: &mut HashMap<(NodeId, NodeId, EdgeKind), EdgeId>,
) {
    match occ.kind {
        OccKind::Call => {
            let raw_cands: Vec<&Def> = if let Some(macro_name) = occ.name.strip_suffix('!') {
                index
                    .defs_by_name(macro_name)
                    .into_iter()
                    .filter(|d| d.kind == DefKind::Macro)
                    .collect()
            } else {
                index
                    .defs_by_name(&occ.name)
                    .into_iter()
                    .filter(|d| {
                        matches!(
                            d.kind,
                            DefKind::Fn | DefKind::Method | DefKind::Macro | DefKind::Variant
                        )
                    })
                    .collect()
            };
            let narrowed = narrow_by_qualifier(raw_cands, occ, enclosing_def);
            add_target_edges(
                src_node,
                &narrowed,
                EdgeKind::Call,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
        }
        OccKind::FieldRead | OccKind::FieldWrite => {
            let kind = if occ.kind == OccKind::FieldRead {
                EdgeKind::FieldRead
            } else {
                EdgeKind::FieldWrite
            };
            let raw_cands: Vec<&Def> = index
                .defs_by_name(&occ.name)
                .into_iter()
                .filter(|d| {
                    matches!(d.kind, DefKind::Field | DefKind::Property)
                        || (occ.kind == OccKind::FieldRead
                            && matches!(d.kind, DefKind::Const | DefKind::Static))
                })
                .collect();
            let narrowed = narrow_by_qualifier(raw_cands, occ, enclosing_def);
            add_target_edges(
                src_node,
                &narrowed,
                kind,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
        }
        OccKind::Construct => {
            let raw_types: Vec<&Def> = index
                .defs_by_name(&occ.name)
                .into_iter()
                .filter(|d| {
                    matches!(
                        d.kind,
                        DefKind::Struct
                            | DefKind::Class
                            | DefKind::Record
                            | DefKind::Union
                            | DefKind::Variant
                            | DefKind::TypeAlias
                            | DefKind::Enum
                    )
                })
                .collect();
            let narrowed_types = narrow_by_qualifier(raw_types, occ, enclosing_def);
            add_target_edges(
                src_node,
                &narrowed_types,
                EdgeKind::Construct,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
            emit_field_list_edges(
                index,
                src_node,
                &narrowed_types,
                &occ.construct_fields,
                EdgeKind::Construct,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
        }
        OccKind::Pattern => {
            let raw_types: Vec<&Def> = index
                .defs_by_name(&occ.name)
                .into_iter()
                .filter(|d| {
                    matches!(
                        d.kind,
                        DefKind::Variant
                            | DefKind::Struct
                            | DefKind::Class
                            | DefKind::Record
                            | DefKind::Enum
                            | DefKind::TypeAlias
                            | DefKind::Const
                            | DefKind::Static
                    )
                })
                .collect();
            let narrowed_types = narrow_by_qualifier(raw_types, occ, enclosing_def);
            add_target_edges(
                src_node,
                &narrowed_types,
                EdgeKind::Pattern,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
            emit_field_list_edges(
                index,
                src_node,
                &narrowed_types,
                &occ.construct_fields,
                EdgeKind::Pattern,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
        }
        OccKind::TypeUse => {
            let raw_types: Vec<&Def> = index
                .defs_by_name(&occ.name)
                .into_iter()
                .filter(|d| {
                    matches!(
                        d.kind,
                        DefKind::Struct
                            | DefKind::Enum
                            | DefKind::Union
                            | DefKind::Trait
                            | DefKind::Class
                            | DefKind::Interface
                            | DefKind::Record
                            | DefKind::TypeAlias
                            | DefKind::Variant
                            | DefKind::Const
                            | DefKind::Static
                    )
                })
                .collect();
            let narrowed = narrow_by_qualifier(raw_types, occ, enclosing_def);
            add_target_edges(
                src_node,
                &narrowed,
                EdgeKind::TypeUse,
                occ,
                def_to_node,
                nodes,
                edges,
                edge_index_by_key,
            );
        }
        OccKind::Literal => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_field_list_edges(
    index: &FactIndex,
    src_node: NodeId,
    container_defs: &[&Def],
    fields: &[String],
    kind: EdgeKind,
    occ: &Occ,
    def_to_node: &[NodeId],
    nodes: &[GraphNode],
    edges: &mut Vec<GraphEdge>,
    edge_index_by_key: &mut HashMap<(NodeId, NodeId, EdgeKind), EdgeId>,
) {
    if fields.is_empty() {
        return;
    }
    let container_names: Vec<&str> = container_defs.iter().map(|d| d.name.as_str()).collect();
    for fname in fields {
        let all_fields: Vec<&Def> = index
            .defs_by_name(fname)
            .into_iter()
            .filter(|d| matches!(d.kind, DefKind::Field | DefKind::Property))
            .collect();
        if all_fields.is_empty() {
            continue;
        }
        let narrowed: Vec<&Def> = if !container_names.is_empty() {
            let filtered: Vec<&Def> = all_fields
                .iter()
                .copied()
                .filter(|d| {
                    d.container
                        .as_deref()
                        .is_some_and(|c| container_names.contains(&c))
                })
                .collect();
            if filtered.is_empty() {
                all_fields
            } else {
                filtered
            }
        } else {
            all_fields
        };
        add_target_edges(
            src_node,
            &narrowed,
            kind,
            occ,
            def_to_node,
            nodes,
            edges,
            edge_index_by_key,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn add_target_edges(
    src_node: NodeId,
    cands: &[&Def],
    kind: EdgeKind,
    occ: &Occ,
    def_to_node: &[NodeId],
    nodes: &[GraphNode],
    edges: &mut Vec<GraphEdge>,
    edge_index_by_key: &mut HashMap<(NodeId, NodeId, EdgeKind), EdgeId>,
) {
    if cands.is_empty() {
        return;
    }
    let ambig_all = cands.len() as u32;
    let ambig_prod = (cands.iter().filter(|d| !d.test).count() as u32).max(1);
    let src_is_test = nodes[src_node as usize].is_test;

    for def in cands {
        let dst_node = def_to_node[def.id as usize];
        if src_node == dst_node {
            continue;
        }
        let is_test = occ.test || src_is_test || def.test;
        push_dedup_edge(
            edges,
            edge_index_by_key,
            src_node,
            dst_node,
            kind,
            &occ.file,
            occ.line,
            is_test,
            ambig_prod,
            ambig_all,
        );
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push_dedup_edge(
    edges: &mut Vec<GraphEdge>,
    edge_index_by_key: &mut HashMap<(NodeId, NodeId, EdgeKind), EdgeId>,
    src: NodeId,
    dst: NodeId,
    kind: EdgeKind,
    site_file: &str,
    site_line: usize,
    is_test: bool,
    ambig_prod: u32,
    ambig_all: u32,
) {
    let key = (src, dst, kind);
    if let Some(&existing_id) = edge_index_by_key.get(&key) {
        let existing = &mut edges[existing_id as usize];
        if existing.is_test && !is_test {
            existing.is_test = false;
            existing.site_file = site_file.to_string();
            existing.site_line = site_line;
        }
        if ambig_prod > 0 {
            existing.ambig_prod = existing.ambig_prod.min(ambig_prod);
        }
        if ambig_all > 0 {
            existing.ambig_all = existing.ambig_all.min(ambig_all);
        }
        return;
    }
    let id = edges.len() as EdgeId;
    edge_index_by_key.insert(key, id);
    edges.push(GraphEdge {
        id,
        src,
        dst,
        kind,
        site_file: site_file.to_string(),
        site_line,
        is_test,
        ambig_prod,
        ambig_all,
    });
}

fn narrow_by_qualifier<'a>(defs: Vec<&'a Def>, occ: &Occ, enclosing_def: &Def) -> Vec<&'a Def> {
    if defs.len() <= 1 {
        return defs;
    }
    let Some(ref raw_qual) = occ.qualifier else {
        return defs;
    };
    let qual = raw_qual.trim();
    if qual.is_empty() {
        return defs;
    }

    if qual == "self" || qual == "this" {
        if let Some(ref container) = enclosing_def.container {
            let narrowed: Vec<&'a Def> = defs
                .iter()
                .copied()
                .filter(|d| d.container.as_deref() == Some(container.as_str()))
                .collect();
            if !narrowed.is_empty() {
                return narrowed;
            }
        }
        return defs;
    }

    let q_clean = qual.split('<').next().unwrap_or(qual).trim();
    let last = q_clean
        .rsplit("::")
        .next()
        .unwrap_or(q_clean)
        .rsplit('.')
        .next()
        .unwrap_or(q_clean)
        .trim();
    if last.is_empty() {
        return defs;
    }

    let full_q = format!("{q_clean}::{}", occ.name);
    let last_q = format!("{last}::{}", occ.name);
    let tail_q = format!("::{last}::{}", occ.name);

    let narrowed: Vec<&'a Def> = defs
        .iter()
        .copied()
        .filter(|d| {
            d.container.as_deref() == Some(last)
                || d.qualified == full_q
                || d.qualified == last_q
                || d.qualified.ends_with(&tail_q)
        })
        .collect();

    if narrowed.is_empty() {
        defs
    } else {
        narrowed
    }
}
