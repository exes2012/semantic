use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};

use super::graph::{ConnectGraph, EdgeId, EdgeKind, NodeId, VALLEY_PENALTY};
use super::HIGH_DEGREE_CUTOFF;

const MAX_DIJKSTRA_EXPANDED: usize = 20_000;
const PEAK_RETRY_EXTRA_HOPS: usize = 2;

#[derive(Debug, Default)]
pub(super) struct SteinerResult {
    pub participating_edges: Vec<EdgeId>,
    pub components: Vec<Vec<usize>>,
    pub root_candidates: Vec<Vec<NodeId>>,
    pub weak_edges: HashSet<EdgeId>,
    pub shared_dep_by_edge: HashMap<EdgeId, NodeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum FlowDir {
    Start,
    Up,
    UpFromKey,
    UpViaRead,
    Down,
    DownAfterWrite,
}

type SearchState = (NodeId, FlowDir, bool);

struct DijkstraOutput {
    best_by_node: HashMap<NodeId, (bool, f64, usize, FlowDir)>,
    parent: HashMap<(SearchState, usize), (SearchState, EdgeId, Option<NodeId>)>,
    sources: HashSet<NodeId>,
}

struct ReconstructedPath {
    has_valley: bool,
    cost: f64,
    hops: usize,
    path: Vec<EdgeId>,
    valley_bottoms: Vec<(usize, NodeId)>,
    start_node: NodeId,
    end_node: NodeId,
}

struct ClosureEdge {
    ti: usize,
    tj: usize,
    has_valley: bool,
    cost: f64,
    hops: usize,
    edges: Vec<EdgeId>,
    valley_bottoms: Vec<(usize, NodeId)>,
    start_node: NodeId,
    end_node: NodeId,
}

#[derive(Copy, Clone, PartialEq)]
struct DijkstraState {
    has_valley: bool,
    cost: f64,
    hops: usize,
    node: NodeId,
    dir: FlowDir,
}

impl Eq for DijkstraState {}

impl Ord for DijkstraState {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .has_valley
            .cmp(&self.has_valley)
            .then_with(|| other.cost.total_cmp(&self.cost))
            .then_with(|| other.hops.cmp(&self.hops))
            .then_with(|| other.node.cmp(&self.node))
            .then_with(|| other.dir.cmp(&self.dir))
    }
}

impl PartialOrd for DijkstraState {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) -> bool {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return false;
        }
        self.parent[rb] = ra;
        true
    }
}

impl ConnectGraph {
    /// Computes a direction-aware 2-approx Steiner forest over `terminal_sets` bounded by
    /// `depth` hops (`depth + 2` for peak retry if no non-valley exists within `depth`) and
    /// `MAX_DIJKSTRA_EXPANDED` nodes, skipping `STOP_NAMES` and high-degree intermediates.
    pub(super) fn compute_steiner_tree(
        &self,
        terminal_sets: &[Vec<NodeId>],
        depth: usize,
        exclude_tests: bool,
        blocked_edges: &HashSet<EdgeId>,
    ) -> SteinerResult {
        let t_count = terminal_sets.len();
        if t_count == 0 {
            return SteinerResult::default();
        }

        let searches_within: Vec<DijkstraOutput> = terminal_sets
            .iter()
            .map(|sources| {
                self.bounded_dijkstra(sources, depth, exclude_tests, blocked_edges, true)
            })
            .collect();

        let mut pair_best: Vec<Option<ReconstructedPath>> = Vec::with_capacity(t_count * t_count);
        let mut need_peak_retry = vec![false; t_count];
        let mut retry_pairs: Vec<(usize, usize)> = Vec::new();

        for i in 0..t_count {
            for j in (i + 1)..t_count {
                let best_within = best_symmetric_path(&searches_within[i], &searches_within[j], terminal_sets, i, j);
                let needs_retry = match best_within.as_ref() {
                    None => true,
                    Some(p) => p.has_valley,
                };
                if needs_retry {
                    need_peak_retry[i] = true;
                    need_peak_retry[j] = true;
                    retry_pairs.push((i, j));
                }
                pair_best.push(best_within);
            }
        }

        if !retry_pairs.is_empty() {
            let peak_depth = depth + PEAK_RETRY_EXTRA_HOPS;
            let peak_searches: Vec<Option<DijkstraOutput>> = terminal_sets
                .iter()
                .enumerate()
                .map(|(idx, sources)| {
                    if need_peak_retry[idx] {
                        Some(self.bounded_dijkstra(
                            sources,
                            peak_depth,
                            exclude_tests,
                            blocked_edges,
                            false,
                        ))
                    } else {
                        None
                    }
                })
                .collect();

            let mut pair_cursor = 0usize;
            for i in 0..t_count {
                for j in (i + 1)..t_count {
                    let slot = &mut pair_best[pair_cursor];
                    pair_cursor += 1;
                    let should_check = slot.as_ref().is_none_or(|p| p.has_valley);
                    if !should_check {
                        continue;
                    }
                    if let (Some(si), Some(sj)) = (&peak_searches[i], &peak_searches[j]) {
                        if let Some(deep_peak) = best_symmetric_path(si, sj, terminal_sets, i, j) {
                            if !deep_peak.has_valley {
                                *slot = Some(deep_peak);
                            }
                        }
                    }
                }
            }
        }

        let mut closure_edges: Vec<ClosureEdge> = Vec::new();
        let mut pair_cursor = 0usize;
        for i in 0..t_count {
            for j in (i + 1)..t_count {
                if let Some(p) = pair_best[pair_cursor].take() {
                    closure_edges.push(ClosureEdge {
                        ti: i,
                        tj: j,
                        has_valley: p.has_valley,
                        cost: p.cost,
                        hops: p.hops,
                        edges: p.path,
                        valley_bottoms: p.valley_bottoms,
                        start_node: p.start_node,
                        end_node: p.end_node,
                    });
                }
                pair_cursor += 1;
            }
        }

        closure_edges.sort_by(|a, b| {
            a.has_valley
                .cmp(&b.has_valley)
                .then_with(|| a.cost.total_cmp(&b.cost))
                .then_with(|| a.hops.cmp(&b.hops))
                .then_with(|| a.ti.cmp(&b.ti))
                .then_with(|| a.tj.cmp(&b.tj))
        });

        let mut uf = UnionFind::new(t_count);
        let mut chosen_closure: Vec<ClosureEdge> = Vec::new();
        for ce in closure_edges {
            if uf.union(ce.ti, ce.tj) {
                chosen_closure.push(ce);
            }
        }

        let mut participating_edges: Vec<EdgeId> = Vec::new();
        let mut seen_edges: HashSet<EdgeId> = HashSet::new();
        let mut strong_edges: HashSet<EdgeId> = HashSet::new();
        let mut raw_weak_edges: HashSet<EdgeId> = HashSet::new();
        let mut shared_dep_by_edge: HashMap<EdgeId, NodeId> = HashMap::new();
        let mut root_candidates: Vec<Vec<NodeId>> = vec![Vec::new(); t_count];

        for ce in &chosen_closure {
            if !root_candidates[ce.ti].contains(&ce.start_node) {
                root_candidates[ce.ti].push(ce.start_node);
            }
            if !root_candidates[ce.tj].contains(&ce.end_node) {
                root_candidates[ce.tj].push(ce.end_node);
            }
            for &eid in &ce.edges {
                if seen_edges.insert(eid) {
                    participating_edges.push(eid);
                }
                if ce.has_valley {
                    raw_weak_edges.insert(eid);
                } else {
                    strong_edges.insert(eid);
                }
            }
            if ce.has_valley {
                for &(exit_idx, dep_node) in &ce.valley_bottoms {
                    if let Some(&out_eid) = ce.edges.get(exit_idx) {
                        shared_dep_by_edge.insert(out_eid, dep_node);
                    }
                    if exit_idx > 0 {
                        if let Some(&in_eid) = ce.edges.get(exit_idx - 1) {
                            shared_dep_by_edge.insert(in_eid, dep_node);
                        }
                    }
                }
            }
        }

        let weak_edges: HashSet<EdgeId> = raw_weak_edges
            .into_iter()
            .filter(|eid| !strong_edges.contains(eid))
            .collect();
        shared_dep_by_edge.retain(|eid, _| weak_edges.contains(eid));

        // Connected components of terminals preserving first-seen terminal index order.
        let mut comp_map: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut comp_order: Vec<usize> = Vec::new();
        for i in 0..t_count {
            let root = uf.find(i);
            if !comp_map.contains_key(&root) {
                comp_order.push(root);
            }
            comp_map.entry(root).or_default().push(i);
        }
        let components: Vec<Vec<usize>> = comp_order
            .into_iter()
            .filter_map(|r| comp_map.remove(&r))
            .collect();

        SteinerResult {
            participating_edges,
            components,
            root_candidates,
            weak_edges,
            shared_dep_by_edge,
        }
    }

    fn bounded_dijkstra(
        &self,
        sources: &[NodeId],
        max_hops: usize,
        exclude_tests: bool,
        blocked_edges: &HashSet<EdgeId>,
        allow_valley: bool,
    ) -> DijkstraOutput {
        let mut heap: BinaryHeap<DijkstraState> = BinaryHeap::new();
        let mut best_at_hop: HashMap<(SearchState, usize), f64> = HashMap::new();
        let mut best_by_node: HashMap<NodeId, (bool, f64, usize, FlowDir)> = HashMap::new();
        let mut parent: HashMap<(SearchState, usize), (SearchState, EdgeId, Option<NodeId>)> =
            HashMap::new();
        let mut source_set: HashSet<NodeId> = HashSet::with_capacity(sources.len());

        for &s in sources {
            if exclude_tests && self.nodes[s as usize].is_test {
                continue;
            }
            if source_set.insert(s) {
                let st: SearchState = (s, FlowDir::Start, false);
                best_at_hop.insert((st, 0), 0.0);
                best_by_node.insert(s, (false, 0.0, 0, FlowDir::Start));
                heap.push(DijkstraState {
                    has_valley: false,
                    cost: 0.0,
                    hops: 0,
                    node: s,
                    dir: FlowDir::Start,
                });
            }
        }

        let mut expanded = 0usize;
        let mut min_hops_popped: HashMap<SearchState, usize> = HashMap::new();

        while let Some(cur) = heap.pop() {
            if cur.hops >= max_hops {
                continue;
            }
            let cur_state: SearchState = (cur.node, cur.dir, cur.has_valley);
            if let Some(&recorded) = best_at_hop.get(&(cur_state, cur.hops)) {
                if cur.cost > recorded + 1e-9 {
                    continue;
                }
            }
            if let Some(&prev_min_h) = min_hops_popped.get(&cur_state) {
                if cur.hops >= prev_min_h {
                    continue;
                }
            }
            min_hops_popped.insert(cur_state, cur.hops);

            let node_data = &self.nodes[cur.node as usize];
            if cur.hops > 0
                && (node_data.is_stop
                    || node_data.active_degree(exclude_tests) > HIGH_DEGREE_CUTOFF as u32)
            {
                continue;
            }

            expanded += 1;
            if expanded > MAX_DIJKSTRA_EXPANDED {
                break;
            }

            for entry in &self.adj[cur.node as usize] {
                if blocked_edges.contains(&entry.edge) {
                    continue;
                }
                let edge = &self.edges[entry.edge as usize];
                if exclude_tests && (edge.is_test || self.nodes[entry.neighbor as usize].is_test) {
                    continue;
                }

                let is_forward = edge.src == cur.node;
                let (next_dir, next_valley, penalty, valley_node) =
                    step_transition(cur.node, cur.dir, cur.has_valley, edge.kind, is_forward);

                if !allow_valley && next_valley {
                    continue;
                }

                let next_hops = cur.hops + 1;
                let next_cost = cur.cost + edge.confidence(exclude_tests).weight() + penalty;
                let next_state: SearchState = (entry.neighbor, next_dir, next_valley);

                let better_hop = best_at_hop
                    .get(&(next_state, next_hops))
                    .is_none_or(|&c| next_cost + 1e-9 < c);
                if !better_hop {
                    continue;
                }
                best_at_hop.insert((next_state, next_hops), next_cost);
                parent.insert((next_state, next_hops), (cur_state, entry.edge, valley_node));

                let update_node = best_by_node.get(&entry.neighbor).is_none_or(|&(v, c, h, _)| {
                    (next_valley, next_cost) < (v, c - 1e-9)
                        || (next_valley == v && (next_cost - c).abs() <= 1e-9 && next_hops < h)
                });
                if update_node {
                    best_by_node.insert(entry.neighbor, (next_valley, next_cost, next_hops, next_dir));
                }

                heap.push(DijkstraState {
                    has_valley: next_valley,
                    cost: next_cost,
                    hops: next_hops,
                    node: entry.neighbor,
                    dir: next_dir,
                });
            }
        }

        DijkstraOutput {
            best_by_node,
            parent,
            sources: source_set,
        }
    }
}

fn step_transition(
    cur_node: NodeId,
    cur_dir: FlowDir,
    cur_valley: bool,
    kind: EdgeKind,
    is_forward: bool,
) -> (FlowDir, bool, f64, Option<NodeId>) {
    let valley = |dep_node: NodeId| (FlowDir::Up, true, VALLEY_PENALTY, Some(dep_node));

    match (cur_dir, kind, is_forward) {
        // Forward producing edges -> DownAfterWrite (may feed FieldRead/Pattern reversed without valley)
        (
            FlowDir::Start
            | FlowDir::Up
            | FlowDir::UpFromKey
            | FlowDir::UpViaRead
            | FlowDir::Down
            | FlowDir::DownAfterWrite,
            EdgeKind::FieldWrite | EdgeKind::Construct,
            true,
        ) => (FlowDir::DownAfterWrite, cur_valley, 0.0, None),

        // Forward descending edges -> Down
        (
            FlowDir::Start
            | FlowDir::Up
            | FlowDir::UpFromKey
            | FlowDir::UpViaRead
            | FlowDir::Down
            | FlowDir::DownAfterWrite,
            EdgeKind::Call | EdgeKind::TypeUse | EdgeKind::LiteralSite,
            true,
        ) => (FlowDir::Down, cur_valley, 0.0, None),

        // Def -> ConfigTok/Literal (KeyMatch reversed) is downstream / peak-compatible
        (
            FlowDir::Start
            | FlowDir::Up
            | FlowDir::UpFromKey
            | FlowDir::UpViaRead
            | FlowDir::Down
            | FlowDir::DownAfterWrite,
            EdgeKind::KeyMatch,
            false,
        ) => (FlowDir::Down, cur_valley, 0.0, None),

        // FieldRead / Pattern forward (reader -> field, matcher -> variant):
        // - From Start/Up/UpFromKey/UpViaRead -> UpViaRead (zero-penalty if followed by -> writer/constructor; valley if -> reader2)
        // - From Down/DownAfterWrite -> Down (already committed to descending; any subsequent reversal is a valley)
        (
            FlowDir::Start | FlowDir::Up | FlowDir::UpFromKey | FlowDir::UpViaRead,
            EdgeKind::FieldRead | EdgeKind::Pattern,
            true,
        ) => (FlowDir::UpViaRead, cur_valley, 0.0, None),
        (FlowDir::Down | FlowDir::DownAfterWrite, EdgeKind::FieldRead | EdgeKind::Pattern, true) => {
            (FlowDir::Down, cur_valley, 0.0, None)
        }

        // KeyMatch forward (cfg/lit -> def): upstream into code symbols unless coming from Down/DownAfterWrite/UpViaRead
        (FlowDir::Start | FlowDir::Up | FlowDir::UpFromKey, EdgeKind::KeyMatch, true) => {
            (FlowDir::UpFromKey, cur_valley, 0.0, None)
        }
        (
            FlowDir::Down | FlowDir::DownAfterWrite | FlowDir::UpViaRead,
            EdgeKind::KeyMatch,
            true,
        ) => (FlowDir::UpFromKey, true, VALLEY_PENALTY, Some(cur_node)),

        // Reverse Call / FieldWrite / Construct (callee->caller, field->writer/constructor):
        // Clean Up from Start/Up/UpFromKey/UpViaRead; DOWN->UP VALLEY from Down/DownAfterWrite!
        (
            FlowDir::Start | FlowDir::Up | FlowDir::UpFromKey | FlowDir::UpViaRead,
            EdgeKind::Call | EdgeKind::FieldWrite | EdgeKind::Construct,
            false,
        ) => (FlowDir::Up, cur_valley, 0.0, None),
        (
            FlowDir::Down | FlowDir::DownAfterWrite,
            EdgeKind::Call | EdgeKind::FieldWrite | EdgeKind::Construct,
            false,
        ) => valley(cur_node),

        // Reverse FieldRead / Pattern (`field -> reader`, `variant -> matcher`):
        // - After DownAfterWrite (`writer/constructor -> field -> reader`): DOWN-consistent data flow!
        // - After Start (starting at `field` terminal) or UpFromKey (from config token): clean!
        // - After UpViaRead (`reader1 -> field <- reader2`) or Down: SHARED DEPENDENCY VALLEY!
        (FlowDir::DownAfterWrite | FlowDir::Start, EdgeKind::FieldRead | EdgeKind::Pattern, false) => {
            (FlowDir::Down, cur_valley, 0.0, None)
        }
        (FlowDir::UpFromKey | FlowDir::Up, EdgeKind::FieldRead | EdgeKind::Pattern, false) => {
            (FlowDir::Up, cur_valley, 0.0, None)
        }
        (
            FlowDir::Down | FlowDir::UpViaRead,
            EdgeKind::FieldRead | EdgeKind::Pattern,
            false,
        ) => valley(cur_node),

        // Reverse TypeUse / LiteralSite (`type -> fn`, `lit -> fn`):
        // Clean Up from Start / UpFromKey / Up; VALLEY from Down / DownAfterWrite / UpViaRead!
        (
            FlowDir::Start | FlowDir::UpFromKey | FlowDir::Up,
            EdgeKind::TypeUse | EdgeKind::LiteralSite,
            false,
        ) => (FlowDir::Up, cur_valley, 0.0, None),
        (
            FlowDir::Down | FlowDir::DownAfterWrite | FlowDir::UpViaRead,
            EdgeKind::TypeUse | EdgeKind::LiteralSite,
            false,
        ) => valley(cur_node),
    }
}

fn best_symmetric_path(
    dijk_i: &DijkstraOutput,
    dijk_j: &DijkstraOutput,
    terminal_sets: &[Vec<NodeId>],
    i: usize,
    j: usize,
) -> Option<ReconstructedPath> {
    let cand_ij = best_path_between(dijk_i, &terminal_sets[j]);
    let cand_ji = best_path_between(dijk_j, &terminal_sets[i]).map(|mut p| {
        let len = p.path.len();
        p.path.reverse();
        for (exit_idx, _) in &mut p.valley_bottoms {
            *exit_idx = len.saturating_sub(*exit_idx);
        }
        p.valley_bottoms.reverse();
        std::mem::swap(&mut p.start_node, &mut p.end_node);
        p
    });

    match (cand_ij, cand_ji) {
        (Some(a), Some(b)) => {
            let a_key = (a.has_valley, a.cost, a.hops);
            let b_key = (b.has_valley, b.cost, b.hops);
            if (a_key.0, a_key.1) < (b_key.0, b_key.1 - 1e-9)
                || (a_key.0 == b_key.0 && (a_key.1 - b_key.1).abs() <= 1e-9 && a_key.2 <= b_key.2)
            {
                Some(a)
            } else {
                Some(b)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn best_path_between(dijk: &DijkstraOutput, targets: &[NodeId]) -> Option<ReconstructedPath> {
    let mut best: Option<(NodeId, bool, f64, usize, FlowDir)> = None;
    for &t in targets {
        if let Some(&(has_valley, cost, hops, dir)) = dijk.best_by_node.get(&t) {
            let is_better = match best {
                None => true,
                Some((bn, bv, bc, bh, _)) => {
                    (has_valley, cost) < (bv, bc - 1e-9)
                        || (has_valley == bv && (cost - bc).abs() <= 1e-9 && (hops, t) < (bh, bn))
                }
            };
            if is_better {
                best = Some((t, has_valley, cost, hops, dir));
            }
        }
    }

    let (end_node, has_valley, cost, hops, end_dir) = best?;
    let mut path = Vec::with_capacity(hops);
    let mut valley_bottoms: Vec<(usize, NodeId)> = Vec::new();
    let mut cur_state: SearchState = (end_node, end_dir, has_valley);
    let mut rem_hops = hops;

    while rem_hops > 0 {
        let &(prev_state, edge_id, valley_node) = dijk.parent.get(&(cur_state, rem_hops))?;
        path.push(edge_id);
        if let Some(vn) = valley_node {
            // Reversed index for now; converted below after `path.reverse()`.
            valley_bottoms.push((path.len() - 1, vn));
        }
        cur_state = prev_state;
        rem_hops -= 1;
    }
    debug_assert!(dijk.sources.contains(&cur_state.0));
    path.reverse();
    let total = path.len();
    for (rev_idx, _) in &mut valley_bottoms {
        *rev_idx = total - 1 - *rev_idx;
    }
    valley_bottoms.reverse();

    Some(ReconstructedPath {
        has_valley,
        cost,
        hops,
        path,
        valley_bottoms,
        start_node: cur_state.0,
        end_node,
    })
}

/// Picks the common ancestor peak root for a component when one reaches all component terminals
/// strictly downward, otherwise keeping `comp[0]`.
pub(super) fn pick_component_root(
    graph: &ConnectGraph,
    comp: &[usize],
    steiner: &SteinerResult,
    resolved_targets: &[(String, Vec<NodeId>)],
    tree_adj: &HashMap<NodeId, Vec<(EdgeId, NodeId, bool)>>,
) -> Option<NodeId> {
    let default_root = steiner
        .root_candidates
        .get(comp[0])
        .and_then(|cands| cands.first().copied())
        .or_else(|| {
            resolved_targets
                .get(comp[0])
                .and_then(|(_, c)| c.first().copied())
        })?;

    if !tree_adj.contains_key(&default_root) {
        return Some(default_root);
    }

    let mut comp_nodes: Vec<NodeId> = Vec::new();
    let mut seen: HashSet<NodeId> = HashSet::new();
    let mut queue = VecDeque::new();
    seen.insert(default_root);
    queue.push_back(default_root);
    while let Some(cur) = queue.pop_front() {
        comp_nodes.push(cur);
        if let Some(nbrs) = tree_adj.get(&cur) {
            for &(_, nxt, _) in nbrs {
                if seen.insert(nxt) {
                    queue.push_back(nxt);
                }
            }
        }
    }

    let term_sets: Vec<HashSet<NodeId>> = comp
        .iter()
        .map(|&ti| {
            let mut s: HashSet<NodeId> = HashSet::new();
            if let Some(rc) = steiner.root_candidates.get(ti) {
                for &id in rc {
                    s.insert(id);
                }
            }
            if s.is_empty() {
                if let Some((_, cands)) = resolved_targets.get(ti) {
                    for &id in cands {
                        s.insert(id);
                    }
                }
            }
            s
        })
        .collect();

    let mut default_qualifies = false;
    let mut best_root: Option<((usize, usize, NodeId), NodeId)> = None;

    for &cand in &comp_nodes {
        if let Some((max_d, sum_d)) = downward_cover_score(graph, cand, &term_sets, tree_adj) {
            if cand == default_root {
                default_qualifies = true;
            }
            let score = (max_d, sum_d, cand);
            if best_root.as_ref().is_none_or(|(best_score, _)| score < *best_score) {
                best_root = Some((score, cand));
            }
        }
    }

    if default_qualifies {
        Some(default_root)
    } else {
        Some(best_root.map_or(default_root, |(_, root)| root))
    }
}

fn downward_cover_score(
    graph: &ConnectGraph,
    start: NodeId,
    term_sets: &[HashSet<NodeId>],
    tree_adj: &HashMap<NodeId, Vec<(EdgeId, NodeId, bool)>>,
) -> Option<(usize, usize)> {
    let mut best_dist: HashMap<NodeId, usize> = HashMap::new();
    let mut visited_states: HashSet<(NodeId, bool)> = HashSet::new();
    let mut queue = VecDeque::new();
    best_dist.insert(start, 0);
    visited_states.insert((start, false));
    queue.push_back((start, 0usize, false));

    while let Some((node, dist, after_write)) = queue.pop_front() {
        let Some(nbrs) = tree_adj.get(&node) else {
            continue;
        };
        for &(eid, nxt, reversed) in nbrs {
            let kind = graph.edges[eid as usize].kind;
            let next_after_write = match (reversed, kind) {
                (false, EdgeKind::FieldWrite | EdgeKind::Construct) => Some(true),
                (false, EdgeKind::Call | EdgeKind::TypeUse | EdgeKind::LiteralSite) => Some(false),
                (true, EdgeKind::KeyMatch) => Some(false),
                (true, EdgeKind::FieldRead | EdgeKind::Pattern) if after_write || dist == 0 => {
                    Some(false)
                }
                _ => None,
            };
            let Some(nxt_aw) = next_after_write else {
                continue;
            };
            let next_dist = dist + 1;
            best_dist.entry(nxt).or_insert(next_dist);
            if visited_states.insert((nxt, nxt_aw)) {
                queue.push_back((nxt, next_dist, nxt_aw));
            }
        }
    }

    let mut max_d = 0usize;
    let mut sum_d = 0usize;
    for ts in term_sets {
        let d = ts.iter().filter_map(|t| best_dist.get(t).copied()).min()?;
        max_d = max_d.max(d);
        sum_d += d;
    }
    Some((max_d, sum_d))
}
