use std::collections::{HashMap, HashSet};

use super::graph_edges::{emit_occ_edges, push_dedup_edge};
use super::model::{DefId, DefKind, Occ, OccKind};
use super::{is_stop_name, normalize_ident, FactIndex};
use crate::routing::split_file_symbol;

pub type NodeId = u32;
pub type EdgeId = u32;

pub(super) const VALLEY_PENALTY: f64 = 6.0;
const MAX_KEY_MATCH_PRODUCT: usize = 4_096;
const MAX_CFG_LIT_PRODUCT: usize = 1_024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdgeKind {
    Call,
    FieldRead,
    FieldWrite,
    Construct,
    Pattern,
    TypeUse,
    LiteralSite,
    KeyMatch,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Call => "Call",
            Self::FieldRead => "FieldRead",
            Self::FieldWrite => "FieldWrite",
            Self::Construct => "Construct",
            Self::Pattern => "Pattern",
            Self::TypeUse => "TypeUse",
            Self::LiteralSite => "LiteralSite",
            Self::KeyMatch => "KeyMatch",
        }
    }

    pub fn verb(self, reversed: bool) -> &'static str {
        match (self, reversed) {
            (Self::Call, false) => "calls",
            (Self::Call, true) => "called by",
            (Self::FieldRead, false) => "reads",
            (Self::FieldRead, true) => "read by",
            (Self::FieldWrite, false) => "writes",
            (Self::FieldWrite, true) => "written by",
            (Self::Construct, false) => "constructs",
            (Self::Construct, true) => "constructed by",
            (Self::Pattern, false) => "matches",
            (Self::Pattern, true) => "matched by",
            (Self::TypeUse, false) => "uses",
            (Self::TypeUse, true) => "used by",
            (Self::LiteralSite, false) => "literal",
            (Self::LiteralSite, true) => "in",
            (Self::KeyMatch, _) => "key-match",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeConfidence {
    Proven,
    Syntactic,
    Ambiguous(u32),
    Heuristic,
    Weak,
}

impl EdgeConfidence {
    pub fn label(self) -> String {
        match self {
            Self::Proven => "PROVEN".to_string(),
            Self::Syntactic => "SYNTACTIC".to_string(),
            Self::Ambiguous(k) => format!("AMBIGUOUS({k})"),
            Self::Heuristic => "HEURISTIC".to_string(),
            Self::Weak => "WEAK".to_string(),
        }
    }

    pub fn weight(self) -> f64 {
        match self {
            Self::Proven | Self::Syntactic => 1.0,
            Self::Ambiguous(k) => 1.0 + (k.max(2) as f64).log2(),
            Self::Heuristic => 3.0,
            Self::Weak => 1.0 + VALLEY_PENALTY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Def(DefId),
    ConfigTok(usize),
    LiteralSite,
}

#[derive(Debug, Clone)]
pub struct GraphNode {
    pub id: NodeId,
    pub kind: NodeKind,
    pub name: String,
    pub display_name: String,
    pub container: Option<String>,
    pub kind_label: &'static str,
    pub file: String,
    pub line: usize,
    pub end_line: usize,
    pub is_test: bool,
    pub is_stop: bool,
    pub deg_prod: u32,
    pub deg_all: u32,
    pub hub_deg_prod: u32,
    pub hub_deg_all: u32,
}

impl GraphNode {
    pub fn active_degree(&self, exclude_tests: bool) -> u32 {
        if exclude_tests {
            self.hub_deg_prod
        } else {
            self.hub_deg_all
        }
    }
}

#[derive(Debug, Clone)]
pub struct GraphEdge {
    pub id: EdgeId,
    pub src: NodeId,
    pub dst: NodeId,
    pub kind: EdgeKind,
    pub site_file: String,
    pub site_line: usize,
    pub is_test: bool,
    pub ambig_prod: u32,
    pub ambig_all: u32,
}

impl GraphEdge {
    pub fn confidence(&self, exclude_tests: bool) -> EdgeConfidence {
        if self.kind == EdgeKind::KeyMatch {
            return EdgeConfidence::Heuristic;
        }
        let k = if exclude_tests {
            self.ambig_prod
        } else {
            self.ambig_all
        };
        if k <= 1 {
            EdgeConfidence::Syntactic
        } else {
            EdgeConfidence::Ambiguous(k)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AdjEntry {
    pub edge: EdgeId,
    pub neighbor: NodeId,
}

#[derive(Debug, Default)]
pub struct ConnectGraph {
    pub generation: u64,
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub adj: Vec<Vec<AdjEntry>>,
    cfg_by_norm: HashMap<String, Vec<NodeId>>,
    lit_by_norm: HashMap<String, Vec<NodeId>>,
    defs_by_norm: HashMap<String, Vec<NodeId>>,
    defs_by_name_map: HashMap<String, Vec<NodeId>>,
    defs_by_qual_map: HashMap<String, Vec<NodeId>>,
}

impl ConnectGraph {
    /// Builds an in-memory multi-edge graph from `index` for `connect` queries.
    pub fn build(index: &FactIndex) -> Self {
        let defs = index.defs();
        let config_toks = index.config_toks();
        let occs_by_def = index.occs_by_def();

        let mut nodes = Vec::with_capacity(defs.len() + config_toks.len());
        let mut def_to_node = Vec::with_capacity(defs.len());
        let mut defs_by_norm: HashMap<String, Vec<NodeId>> = HashMap::new();
        let mut defs_by_name_map: HashMap<String, Vec<NodeId>> = HashMap::new();
        let mut defs_by_qual_map: HashMap<String, Vec<NodeId>> = HashMap::new();

        for def in defs {
            let id = nodes.len() as NodeId;
            let is_stop = is_stop_name(&def.name);
            let display_name = def.qualified.clone();
            nodes.push(GraphNode {
                id,
                kind: NodeKind::Def(def.id),
                name: def.name.clone(),
                display_name,
                container: def.container.clone(),
                kind_label: def_kind_label(def.kind),
                file: def.file.clone(),
                line: def.line,
                end_line: def.end_line,
                is_test: def.test,
                is_stop,
                deg_prod: 0,
                deg_all: 0,
                hub_deg_prod: 0,
                hub_deg_all: 0,
            });
            def_to_node.push(id);
            defs_by_name_map.entry(def.name.clone()).or_default().push(id);
            defs_by_qual_map
                .entry(def.qualified.clone())
                .or_default()
                .push(id);
            if let Some(ref c) = def.container {
                let short_q = format!("{c}::{}", def.name);
                if short_q != def.qualified {
                    defs_by_qual_map.entry(short_q).or_default().push(id);
                }
            }
            let norm = normalize_ident(&def.name);
            if norm.len() >= 2 {
                defs_by_norm.entry(norm).or_default().push(id);
            }
        }

        let mut cfg_by_norm: HashMap<String, Vec<NodeId>> = HashMap::new();
        for (idx, ct) in config_toks.iter().enumerate() {
            let id = nodes.len() as NodeId;
            let is_stop = is_stop_name(&ct.token);
            let display_name = if ct.key_path.is_empty() || ct.key_path == ct.token {
                ct.token.clone()
            } else {
                format!("{}:{}", ct.key_path, ct.token)
            };
            nodes.push(GraphNode {
                id,
                kind: NodeKind::ConfigTok(idx),
                name: ct.token.clone(),
                display_name,
                container: None,
                kind_label: "ConfigKey",
                file: ct.file.clone(),
                line: ct.line,
                end_line: ct.line,
                is_test: false,
                is_stop,
                deg_prod: 0,
                deg_all: 0,
                hub_deg_prod: 0,
                hub_deg_all: 0,
            });
            let norm = normalize_ident(&ct.token);
            if norm.len() >= 2 {
                cfg_by_norm.entry(norm).or_default().push(id);
            }
        }

        let mut edges: Vec<GraphEdge> = Vec::new();
        let mut edge_index_by_key: HashMap<(NodeId, NodeId, EdgeKind), EdgeId> = HashMap::new();

        // Group Literal occurrences by `(enclosing_def, normalized_token)`.
        let mut lit_groups: HashMap<(DefId, String), Vec<&Occ>> = HashMap::new();
        for occ_list in occs_by_def {
            for occ in occ_list {
                if occ.kind == OccKind::Literal {
                    let norm = normalize_ident(&occ.name);
                    if norm.len() >= 2 {
                        lit_groups
                            .entry((occ.enclosing_def, norm))
                            .or_default()
                            .push(occ);
                    }
                }
            }
        }

        let mut lit_keys: Vec<(DefId, String)> = lit_groups.keys().cloned().collect();
        lit_keys.sort();
        let mut lit_by_norm: HashMap<String, Vec<NodeId>> = HashMap::new();

        for key in lit_keys {
            let group = &lit_groups[&key];
            let rep = group
                .iter()
                .copied()
                .min_by_key(|o| (!o.key_arg, o.test, o.line))
                .expect("non-empty literal group");
            let enclosing_node = def_to_node[key.0 as usize];
            let all_test = group.iter().all(|o| o.test) || nodes[enclosing_node as usize].is_test;
            let id = nodes.len() as NodeId;
            let is_stop = is_stop_name(&rep.name);
            nodes.push(GraphNode {
                id,
                kind: NodeKind::LiteralSite,
                name: rep.name.clone(),
                display_name: format!("\"{}\"", rep.name),
                container: None,
                kind_label: "Literal",
                file: rep.file.clone(),
                line: rep.line,
                end_line: rep.line,
                is_test: all_test,
                is_stop,
                deg_prod: 0,
                deg_all: 0,
                hub_deg_prod: 0,
                hub_deg_all: 0,
            });
            lit_by_norm.entry(key.1).or_default().push(id);

            push_dedup_edge(
                &mut edges,
                &mut edge_index_by_key,
                enclosing_node,
                id,
                EdgeKind::LiteralSite,
                &rep.file,
                rep.line,
                all_test,
                1,
                1,
            );
        }

        // Syntactic occurrence edges inside each definition body.
        for (def_idx, occ_list) in occs_by_def.iter().enumerate() {
            let Some(enclosing_def) = defs.get(def_idx) else {
                continue;
            };
            let src_node = def_to_node[def_idx];
            for occ in occ_list {
                if occ.kind == OccKind::Literal {
                    continue;
                }
                emit_occ_edges(
                    index,
                    enclosing_def,
                    src_node,
                    occ,
                    &def_to_node,
                    &nodes,
                    &mut edges,
                    &mut edge_index_by_key,
                );
            }
        }

        // Heuristic KeyMatch edges between config tokens / literals and normalized matching defs.
        let mut all_norms: Vec<String> = cfg_by_norm
            .keys()
            .chain(lit_by_norm.keys())
            .cloned()
            .collect();
        all_norms.sort();
        all_norms.dedup();

        for norm in all_norms {
            let cfgs = cfg_by_norm.get(&norm).map(Vec::as_slice).unwrap_or(&[]);
            let lits = lit_by_norm.get(&norm).map(Vec::as_slice).unwrap_or(&[]);
            let def_nodes = defs_by_norm.get(&norm).map(Vec::as_slice).unwrap_or(&[]);

            let tok_count = cfgs.len() + lits.len();
            if !def_nodes.is_empty() && tok_count.saturating_mul(def_nodes.len()) <= MAX_KEY_MATCH_PRODUCT
            {
                for &tok_node in cfgs.iter().chain(lits.iter()) {
                    let tok_file = nodes[tok_node as usize].file.clone();
                    let tok_line = nodes[tok_node as usize].line;
                    let tok_test = nodes[tok_node as usize].is_test;
                    for &def_node in def_nodes {
                        if tok_node == def_node {
                            continue;
                        }
                        let is_test = tok_test || nodes[def_node as usize].is_test;
                        push_dedup_edge(
                            &mut edges,
                            &mut edge_index_by_key,
                            tok_node,
                            def_node,
                            EdgeKind::KeyMatch,
                            &tok_file,
                            tok_line,
                            is_test,
                            0,
                            0,
                        );
                    }
                }
            }

            if !cfgs.is_empty() && !lits.is_empty() && cfgs.len().saturating_mul(lits.len()) <= MAX_CFG_LIT_PRODUCT
            {
                for &cfg_node in cfgs {
                    let cfg_file = nodes[cfg_node as usize].file.clone();
                    let cfg_line = nodes[cfg_node as usize].line;
                    for &lit_node in lits {
                        let is_test = nodes[lit_node as usize].is_test;
                        push_dedup_edge(
                            &mut edges,
                            &mut edge_index_by_key,
                            cfg_node,
                            lit_node,
                            EdgeKind::KeyMatch,
                            &cfg_file,
                            cfg_line,
                            is_test,
                            0,
                            0,
                        );
                    }
                }
            }
        }

        let mut adj = vec![Vec::new(); nodes.len()];
        for edge in &edges {
            adj[edge.src as usize].push(AdjEntry {
                edge: edge.id,
                neighbor: edge.dst,
            });
            adj[edge.dst as usize].push(AdjEntry {
                edge: edge.id,
                neighbor: edge.src,
            });
        }

        // Compute unique-neighbor degrees and hub degrees (`in_deg` for callable/body defs,
        // `total_deg` for data types, fields, variants, and config/literal tokens).
        let mut uniq_all: Vec<NodeId> = Vec::new();
        let mut uniq_prod: Vec<NodeId> = Vec::new();
        let mut in_all: Vec<NodeId> = Vec::new();
        let mut in_prod: Vec<NodeId> = Vec::new();
        for (nid, entries) in adj.iter().enumerate() {
            uniq_all.clear();
            uniq_prod.clear();
            in_all.clear();
            in_prod.clear();
            let nid_u32 = nid as NodeId;
            for entry in entries {
                let edge = &edges[entry.edge as usize];
                uniq_all.push(entry.neighbor);
                if !edge.is_test {
                    uniq_prod.push(entry.neighbor);
                }
                if edge.dst == nid_u32 {
                    in_all.push(entry.neighbor);
                    if !edge.is_test {
                        in_prod.push(entry.neighbor);
                    }
                }
            }
            let deg_all = count_unique_sorted(&mut uniq_all);
            let deg_prod = count_unique_sorted(&mut uniq_prod);
            let in_deg_all = count_unique_sorted(&mut in_all);
            let in_deg_prod = count_unique_sorted(&mut in_prod);
            let is_body_def = matches!(
                nodes[nid].kind_label,
                "Fn" | "Method" | "Macro" | "Property"
            );
            nodes[nid].deg_all = deg_all;
            nodes[nid].deg_prod = deg_prod;
            nodes[nid].hub_deg_all = if is_body_def { in_deg_all } else { deg_all };
            nodes[nid].hub_deg_prod = if is_body_def { in_deg_prod } else { deg_prod };
        }

        Self {
            generation: index.generation(),
            nodes,
            edges,
            adj,
            cfg_by_norm,
            lit_by_norm,
            defs_by_norm,
            defs_by_name_map,
            defs_by_qual_map,
        }
    }

    /// Looks up definition node IDs by bare name or qualified `Type::method` / `Type.Method` name.
    fn lookup_def_nodes(&self, name: &str) -> Vec<NodeId> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if trimmed.contains("::") {
            if let Some(ids) = self.defs_by_qual_map.get(trimmed) {
                return ids.clone();
            }
            if let Some((_, tail)) = trimmed.rsplit_once("::") {
                let prefix_before = &trimmed[..trimmed.len() - tail.len() - 2];
                if let Some((_, ty)) = prefix_before.rsplit_once("::") {
                    let short_q = format!("{ty}::{tail}");
                    if let Some(ids) = self.defs_by_qual_map.get(&short_q) {
                        return ids.clone();
                    }
                }
            }
            return Vec::new();
        }
        if let Some(ids) = self.defs_by_name_map.get(trimmed) {
            return ids.clone();
        }
        if let Some((lhs, rhs)) = trimmed.rsplit_once('.') {
            let q = format!("{lhs}::{rhs}");
            if let Some(ids) = self.defs_by_qual_map.get(&q) {
                return ids.clone();
            }
        }
        Vec::new()
    }

    /// Resolves a connect target string (symbol, `Type::method`, `file::symbol`, `"key"`, or `key:...`).
    pub fn resolve_target(&self, raw: &str, exclude_tests: bool) -> Vec<NodeId> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }

        if let Some(key_inner) = parse_string_key_target(trimmed) {
            let norm = normalize_ident(key_inner);
            if norm.is_empty() {
                return Vec::new();
            }
            let mut cands: Vec<NodeId> = Vec::new();
            if let Some(cfgs) = self.cfg_by_norm.get(&norm) {
                cands.extend_from_slice(cfgs);
            }
            if let Some(lits) = self.lit_by_norm.get(&norm) {
                for &nid in lits {
                    if !exclude_tests || !self.nodes[nid as usize].is_test {
                        cands.push(nid);
                    }
                }
            }
            if !cands.is_empty() {
                dedup_node_ids(&mut cands);
                return cands;
            }
            if let Some(defs) = self.defs_by_norm.get(&norm) {
                for &nid in defs {
                    if !exclude_tests || !self.nodes[nid as usize].is_test {
                        cands.push(nid);
                    }
                }
            }
            dedup_node_ids(&mut cands);
            return cands;
        }

        if let Some((file_part, sym_part)) = split_file_symbol(trimmed) {
            return self.resolve_file_symbol(file_part, sym_part, exclude_tests);
        }

        let mut cands: Vec<NodeId> = self
            .lookup_def_nodes(trimmed)
            .into_iter()
            .filter(|&nid| !exclude_tests || !self.nodes[nid as usize].is_test)
            .collect();

        if cands.is_empty() && trimmed.contains('.') {
            let parts: Vec<&str> = trimmed.split('.').collect();
            if parts.len() >= 2 {
                let tail_q = format!("{}::{}", parts[parts.len() - 2], parts[parts.len() - 1]);
                cands = self
                    .lookup_def_nodes(&tail_q)
                    .into_iter()
                    .filter(|&nid| !exclude_tests || !self.nodes[nid as usize].is_test)
                    .collect();
            }
        }

        if cands.is_empty() && !trimmed.contains("::") {
            let norm = normalize_ident(trimmed);
            if norm.len() >= 2 {
                if let Some(cfgs) = self.cfg_by_norm.get(&norm) {
                    cands.extend(cfgs.iter().copied().take(3));
                }
            }
        }

        dedup_node_ids(&mut cands);
        cands
    }

    fn resolve_file_symbol(
        &self,
        file_part: &str,
        sym_part: &str,
        exclude_tests: bool,
    ) -> Vec<NodeId> {
        let norm_file = file_part.trim().replace('\\', "/");
        let norm_file = norm_file.strip_prefix("./").unwrap_or(&norm_file);
        let sym_colon = sym_part.trim().replace('.', "::");

        let mut exact_file_nodes: Vec<&GraphNode> = Vec::new();
        let mut suffix_file_nodes: Vec<&GraphNode> = Vec::new();
        for node in &self.nodes {
            if !matches!(node.kind, NodeKind::Def(_)) {
                continue;
            }
            if exclude_tests && node.is_test {
                continue;
            }
            if node.file.eq_ignore_ascii_case(norm_file) {
                exact_file_nodes.push(node);
            } else if node
                .file
                .to_ascii_lowercase()
                .ends_with(&format!("/{}", norm_file.to_ascii_lowercase()))
            {
                suffix_file_nodes.push(node);
            }
        }

        let file_nodes = if !exact_file_nodes.is_empty() {
            exact_file_nodes
        } else {
            suffix_file_nodes
        };

        let mut qual_hits: Vec<NodeId> = Vec::new();
        let mut name_hits: Vec<NodeId> = Vec::new();
        for node in file_nodes {
            let short_q = node
                .container
                .as_ref()
                .map(|c| format!("{c}::{}", node.name));
            if node.display_name == sym_part
                || node.display_name == sym_colon
                || short_q.as_deref() == Some(sym_part)
                || short_q.as_deref() == Some(sym_colon.as_str())
            {
                qual_hits.push(node.id);
            } else if node.name == sym_part {
                name_hits.push(node.id);
            }
        }

        let mut cands = if !qual_hits.is_empty() {
            qual_hits
        } else {
            name_hits
        };
        dedup_node_ids(&mut cands);
        cands
    }
}

pub(crate) fn parse_string_key_target(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let after_prefix = if trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("key:") {
        Some(trimmed[4..].trim())
    } else {
        None
    };

    let body = after_prefix.unwrap_or(trimmed);
    if body.len() >= 2
        && ((body.starts_with('"') && body.ends_with('"'))
            || (body.starts_with('\'') && body.ends_with('\'')))
    {
        return Some(&body[1..body.len() - 1]);
    }
    after_prefix.filter(|s| !s.is_empty())
}

fn dedup_node_ids(ids: &mut Vec<NodeId>) {
    let mut seen = HashSet::with_capacity(ids.len());
    ids.retain(|id| seen.insert(*id));
}

fn count_unique_sorted(buf: &mut Vec<NodeId>) -> u32 {
    if buf.len() <= 1 {
        return buf.len() as u32;
    }
    buf.sort_unstable();
    buf.dedup();
    buf.len() as u32
}

fn def_kind_label(kind: DefKind) -> &'static str {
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
