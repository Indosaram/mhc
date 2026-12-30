//! Derived graph data (spec §1.2): waves, edges, critical path and bottlenecks of a valid
//! definition.
use crate::definition::WorkflowDefinition;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bottleneck {
    pub id: String,
    /// Number of transitive dependents.
    pub dependents: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphInfo {
    /// Node ids by wave (wave 1 first); ids inside a wave sorted.
    pub waves: Vec<Vec<String>>,
    pub edges: Vec<Edge>,
    pub critical_path: Vec<String>,
    pub bottlenecks: Vec<Bottleneck>,
}

/// Dependencies of each node (deduplicated, known ids only, no self edges).
pub fn dependency_map(definition: &WorkflowDefinition) -> BTreeMap<String, BTreeSet<String>> {
    let ids: BTreeSet<&str> = definition.nodes.iter().map(|n| n.id.as_str()).collect();
    definition
        .nodes
        .iter()
        .map(|node| {
            let deps = node
                .depends_on
                .iter()
                .filter(|dep| *dep != &node.id && ids.contains(dep.as_str()))
                .cloned()
                .collect();
            (node.id.clone(), deps)
        })
        .collect()
}

/// Every node that depends on one of `roots`, directly or transitively (roots excluded).
// PERF-DIVERGENCE(docs/cleanroom/specs/workflow-dag.md §1.2): previous implementation scanned all N
// dependency sets per popped node (O(N^2 log D)); this maps sorted node ids to dense `0..N` indices
// and runs O(N + E) BFS over reverse edges (`dep -> dependent`). Output is identical, including on
// cycles, disconnected components, and roots outside `deps`.
pub fn downstream(
    deps: &BTreeMap<String, BTreeSet<String>>,
    roots: &BTreeSet<String>,
) -> BTreeSet<String> {
    if deps.is_empty() || roots.is_empty() {
        return BTreeSet::new();
    }
    let n = deps.len();
    let ids: Vec<&str> = deps.keys().map(String::as_str).collect();
    let id_to_idx: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();

    let mut is_root = vec![false; n];
    let mut visited = vec![false; n];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for root in roots {
        if let Some(&idx) = id_to_idx.get(root.as_str()) {
            is_root[idx] = true;
            queue.push_back(idx);
        }
    }

    let mut rev: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, (_, node_deps)) in deps.iter().enumerate() {
        for dep in node_deps {
            if let Some(&v) = id_to_idx.get(dep.as_str()) {
                rev[v].push(u);
            } else if roots.contains(dep) && !is_root[u] && !visited[u] {
                visited[u] = true;
                queue.push_back(u);
            }
        }
    }

    while let Some(current) = queue.pop_front() {
        for &next in &rev[current] {
            if !is_root[next] && !visited[next] {
                visited[next] = true;
                queue.push_back(next);
            }
        }
    }

    ids.iter()
        .enumerate()
        .filter(|&(u, _)| visited[u])
        .map(|(_, &id)| id.to_owned())
        .collect()
}

/// Wave number (1-based) of each node.
// PERF-DIVERGENCE(docs/cleanroom/specs/workflow-dag.md §1.2): previous implementation used O(N^2)
// repeated relaxation; this runs O(N + E) Kahn's topological sort over dense `0..N` indices and
// reverse edges. Nodes in cycles or with unsatisfied/unknown dependencies retain `in_degree > 0`
// and are omitted identically.
pub fn wave_numbers(deps: &BTreeMap<String, BTreeSet<String>>) -> BTreeMap<String, usize> {
    if deps.is_empty() {
        return BTreeMap::new();
    }
    let n = deps.len();
    let ids: Vec<&str> = deps.keys().map(String::as_str).collect();
    let id_to_idx: HashMap<&str, usize> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();

    let mut in_degree: Vec<usize> = vec![0; n];
    let mut rev: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (u, (_, node_deps)) in deps.iter().enumerate() {
        in_degree[u] = node_deps.len();
        for dep in node_deps {
            if let Some(&v) = id_to_idx.get(dep.as_str()) {
                rev[v].push(u);
            }
        }
    }

    let mut wave: Vec<usize> = vec![0; n];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for (u, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            wave[u] = 1;
            queue.push_back(u);
        }
    }

    while let Some(v) = queue.pop_front() {
        let next_wave = wave[v] + 1;
        for &u in &rev[v] {
            if next_wave > wave[u] {
                wave[u] = next_wave;
            }
            in_degree[u] -= 1;
            if in_degree[u] == 0 {
                queue.push_back(u);
            }
        }
    }

    let mut result = BTreeMap::new();
    for (u, (&w, &deg)) in wave.iter().zip(in_degree.iter()).enumerate() {
        if deg == 0 && w > 0 {
            result.insert(ids[u].to_owned(), w);
        }
    }
    result
}

impl GraphInfo {
    // PERF-DIVERGENCE(docs/cleanroom/specs/workflow-dag.md §1.2): previous implementation called
    // O(N^2 log D) `downstream()` per node (O(N^3 log D)), O(N^2) wave relaxation, and cloned full
    // `Vec<String>` paths per node; this maps sorted ids to dense `0..N` indices, runs O(N + E)
    // Kahn's sort for waves, wave-ranked parent-pointer DP for `critical_path` (materializing only
    // the winning path with exact lexicographical tie-breaking), and a reverse-topological flat
    // `Vec<u64>` bitset closure with `count_ones()` for `bottlenecks` (with a dense-BFS fallback
    // for malformed cyclic graphs). Output is identical.
    pub fn of(definition: &WorkflowDefinition) -> Self {
        if definition.nodes.is_empty() {
            return Self::default();
        }

        let mut ids: Vec<&str> = definition.nodes.iter().map(|n| n.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        let n = ids.len();
        let id_to_idx: HashMap<&str, usize> =
            ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();

        // Forward (`node -> deps`) adjacency list; last-wins on duplicate node ids matches
        // `dependency_map`'s `BTreeMap::from_iter`.
        let mut deps_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for node in &definition.nodes {
            if let Some(&u) = id_to_idx.get(node.id.as_str()) {
                let d = &mut deps_adj[u];
                d.clear();
                for dep in &node.depends_on {
                    if dep != &node.id
                        && let Some(&v) = id_to_idx.get(dep.as_str())
                    {
                        d.push(v);
                    }
                }
                d.sort_unstable();
                d.dedup();
            }
        }

        // Reverse (`dep -> dependents`) adjacency list and in-degrees.
        let mut rev_adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut in_degree: Vec<usize> = vec![0; n];
        let mut edge_count = 0usize;
        for (u, deps) in deps_adj.iter().enumerate() {
            in_degree[u] = deps.len();
            edge_count += deps.len();
            for &v in deps {
                rev_adj[v].push(u);
            }
        }

        // Preserve exact edge order: definition node order outer, sorted dep id inner.
        let mut edges = Vec::with_capacity(edge_count);
        for node in &definition.nodes {
            if let Some(&u) = id_to_idx.get(node.id.as_str()) {
                for &dep in &deps_adj[u] {
                    edges.push(Edge {
                        from: ids[dep].to_owned(),
                        to: node.id.clone(),
                    });
                }
            }
        }

        // O(N + E) Kahn's topological sort for wave numbers.
        let mut wave_of: Vec<usize> = vec![0; n];
        let mut queue: VecDeque<usize> = VecDeque::new();
        for (u, &deg) in in_degree.iter().enumerate() {
            if deg == 0 {
                wave_of[u] = 1;
                queue.push_back(u);
            }
        }

        let mut topo: Vec<usize> = Vec::with_capacity(n);
        let mut max_wave = 0usize;
        while let Some(v) = queue.pop_front() {
            topo.push(v);
            let w = wave_of[v];
            if w > max_wave {
                max_wave = w;
            }
            let next_w = w + 1;
            for &u in &rev_adj[v] {
                if next_w > wave_of[u] {
                    wave_of[u] = next_w;
                }
                in_degree[u] -= 1;
                if in_degree[u] == 0 {
                    queue.push_back(u);
                }
            }
        }

        let mut waves: Vec<Vec<String>> = vec![Vec::new(); max_wave];
        let mut wave_buckets: Vec<Vec<usize>> = vec![Vec::new(); max_wave];
        for (u, (&w, &deg)) in wave_of.iter().zip(in_degree.iter()).enumerate() {
            if deg == 0 && w > 0 {
                waves[w - 1].push(ids[u].to_owned());
                wave_buckets[w - 1].push(u);
            }
        }

        // Wave DP with parent pointers and wave-local lexicographical ranks so that equal-length
        // paths compare from the root in O(1) without materializing intermediate paths.
        let critical_path = if max_wave == 0 {
            Vec::new()
        } else {
            let mut parent: Vec<Option<usize>> = vec![None; n];
            let mut rank: Vec<usize> = vec![0; n];
            for (w_idx, bucket) in wave_buckets.iter_mut().enumerate() {
                if w_idx == 0 {
                    for (pos, &u) in bucket.iter().enumerate() {
                        rank[u] = pos;
                    }
                } else {
                    let prev_wave = w_idx;
                    for &u in bucket.iter() {
                        let mut best_dep: Option<usize> = None;
                        let mut best_rank = usize::MAX;
                        for &dep in &deps_adj[u] {
                            if in_degree[dep] == 0
                                && wave_of[dep] == prev_wave
                                && rank[dep] < best_rank
                            {
                                best_rank = rank[dep];
                                best_dep = Some(dep);
                            }
                        }
                        parent[u] = best_dep;
                    }
                    if bucket.len() > 1 {
                        bucket.sort_unstable_by_key(|&u| {
                            (parent[u].map_or(usize::MAX, |p| rank[p]), u)
                        });
                    }
                    for (pos, &u) in bucket.iter().enumerate() {
                        rank[u] = pos;
                    }
                }
            }
            let mut cur = wave_buckets.last().and_then(|b| b.first().copied());
            let mut path_indices: Vec<usize> = Vec::with_capacity(max_wave);
            while let Some(u) = cur {
                path_indices.push(u);
                cur = parent[u];
            }
            path_indices.reverse();
            path_indices
                .into_iter()
                .map(|u| ids[u].to_owned())
                .collect()
        };

        // Transitive dependent counts for bottlenecks.
        let mut dependents: Vec<usize> = vec![0; n];
        if topo.len() == n {
            let words = n.div_ceil(64);
            let mut bits: Vec<u64> = vec![0u64; n * words];
            for &u in topo.iter().rev() {
                let u_base = u * words;
                for &v in &rev_adj[u] {
                    bits[u_base + (v / 64)] |= 1u64 << (v % 64);
                    let v_base = v * words;
                    for w in 0..words {
                        let vw = bits[v_base + w];
                        bits[u_base + w] |= vw;
                    }
                }
                dependents[u] = bits[u_base..u_base + words]
                    .iter()
                    .map(|word| word.count_ones() as usize)
                    .sum();
            }
        } else {
            // Malformed cyclic graph fallback: dense BFS per node over `rev_adj` matches
            // `downstream(&deps, {u}).len()` exactly even across cycles.
            let mut stamp: Vec<usize> = vec![0; n];
            let mut bfs: VecDeque<usize> = VecDeque::new();
            for (u, dep_count) in dependents.iter_mut().enumerate() {
                let mark = u + 1;
                stamp[u] = mark;
                bfs.clear();
                bfs.push_back(u);
                let mut count = 0usize;
                while let Some(curr) = bfs.pop_front() {
                    for &next in &rev_adj[curr] {
                        if stamp[next] != mark {
                            stamp[next] = mark;
                            count += 1;
                            bfs.push_back(next);
                        }
                    }
                }
                *dep_count = count;
            }
        }

        let mut bottlenecks: Vec<Bottleneck> = (0..n)
            .map(|u| Bottleneck {
                id: ids[u].to_owned(),
                dependents: dependents[u],
            })
            .collect();
        bottlenecks.sort_by(|a, b| {
            b.dependents
                .cmp(&a.dependents)
                .then_with(|| a.id.cmp(&b.id))
        });

        Self {
            waves,
            edges,
            critical_path,
            bottlenecks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{WorkflowNode, node};

    fn def(nodes: Vec<WorkflowNode>) -> WorkflowDefinition {
        WorkflowDefinition {
            key: "k".into(),
            name: "n".into(),
            nodes,
        }
    }

    // Verbatim pre-optimization reference implementations for parity testing.
    fn ref_downstream(
        deps: &BTreeMap<String, BTreeSet<String>>,
        roots: &BTreeSet<String>,
    ) -> BTreeSet<String> {
        let mut found: BTreeSet<String> = BTreeSet::new();
        let mut frontier: Vec<String> = roots.iter().cloned().collect();
        while let Some(current) = frontier.pop() {
            for (id, node_deps) in deps {
                if node_deps.contains(&current) && !roots.contains(id) && found.insert(id.clone()) {
                    frontier.push(id.clone());
                }
            }
        }
        found
    }

    fn ref_wave_numbers(deps: &BTreeMap<String, BTreeSet<String>>) -> BTreeMap<String, usize> {
        let mut waves: BTreeMap<String, usize> = BTreeMap::new();
        for _ in 0..=deps.len() {
            let mut changed = false;
            for (id, node_deps) in deps {
                if waves.contains_key(id) {
                    continue;
                }
                if node_deps.iter().all(|dep| waves.contains_key(dep)) {
                    let wave = node_deps
                        .iter()
                        .filter_map(|dep| waves.get(dep))
                        .max()
                        .copied()
                        .unwrap_or(0)
                        + 1;
                    waves.insert(id.clone(), wave);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        waves
    }

    fn ref_better(candidate: &[String], current: &[String]) -> bool {
        candidate.len() > current.len() || (candidate.len() == current.len() && candidate < current)
    }

    fn ref_graph_info(definition: &WorkflowDefinition) -> GraphInfo {
        let deps = dependency_map(definition);
        let numbers = ref_wave_numbers(&deps);
        let count = numbers.values().max().copied().unwrap_or(0);
        let mut waves: Vec<Vec<String>> = vec![Vec::new(); count];
        for (id, wave) in &numbers {
            waves[wave - 1].push(id.clone());
        }
        let edges = definition
            .nodes
            .iter()
            .flat_map(|node| {
                deps.get(&node.id).into_iter().flatten().map(|dep| Edge {
                    from: dep.clone(),
                    to: node.id.clone(),
                })
            })
            .collect();
        let mut best: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for wave in &waves {
            for id in wave {
                let mut chain: Vec<String> = Vec::new();
                for dep in deps.get(id).into_iter().flatten() {
                    if let Some(candidate) = best.get(dep)
                        && (chain.is_empty() || ref_better(candidate, &chain))
                    {
                        chain.clone_from(candidate);
                    }
                }
                chain.push(id.clone());
                best.insert(id.clone(), chain);
            }
        }
        let mut critical_path: Vec<String> = Vec::new();
        for chain in best.values() {
            if critical_path.is_empty() || ref_better(chain, &critical_path) {
                critical_path.clone_from(chain);
            }
        }
        let mut bottlenecks: Vec<Bottleneck> = deps
            .keys()
            .map(|id| Bottleneck {
                id: id.clone(),
                dependents: ref_downstream(&deps, &BTreeSet::from([id.clone()])).len(),
            })
            .collect();
        bottlenecks.sort_by(|a, b| b.dependents.cmp(&a.dependents).then(a.id.cmp(&b.id)));
        GraphInfo {
            waves,
            edges,
            critical_path,
            bottlenecks,
        }
    }

    fn diamond_dag(n: usize) -> WorkflowDefinition {
        let mut nodes = Vec::with_capacity(n);
        let width = 4;
        for i in 0..n {
            let id = format!("n{i:04}");
            let layer = i / width;
            let deps: Vec<String> = if layer == 0 {
                Vec::new()
            } else {
                let prev_start = (layer - 1) * width;
                let prev_end = prev_start + width;
                (prev_start..prev_end).map(|j| format!("n{j:04}")).collect()
            };
            let dep_refs: Vec<&str> = deps.iter().map(String::as_str).collect();
            nodes.push(node(&id, &dep_refs));
        }
        def(nodes)
    }

    fn chain_dag(n: usize) -> WorkflowDefinition {
        let mut nodes = Vec::with_capacity(n);
        for i in 0..n {
            let id = format!("c{i:04}");
            if i == 0 {
                nodes.push(node(&id, &[]));
            } else {
                let prev = format!("c{:04}", i - 1);
                nodes.push(node(&id, &[prev.as_str()]));
            }
        }
        def(nodes)
    }

    fn assert_full_parity(d: &WorkflowDefinition) {
        let deps = dependency_map(d);
        assert_eq!(wave_numbers(&deps), ref_wave_numbers(&deps));
        for id in deps.keys() {
            let roots = BTreeSet::from([id.clone()]);
            assert_eq!(downstream(&deps, &roots), ref_downstream(&deps, &roots));
        }
        let actual = GraphInfo::of(d);
        let expected = ref_graph_info(d);
        assert_eq!(actual.waves, expected.waves);
        assert_eq!(actual.edges, expected.edges);
        assert_eq!(actual.critical_path, expected.critical_path);
        assert_eq!(actual.bottlenecks, expected.bottlenecks);
    }

    #[test]
    fn waves_edges_path_bottlenecks() {
        let d = def(vec![
            node("d", &["b1", "b2", "b3"]),
            node("a", &[]),
            node("b2", &["a"]),
            node("b1", &["a"]),
            node("b3", &["a"]),
            node("solo", &[]),
        ]);
        let info = GraphInfo::of(&d);
        assert_eq!(
            info.waves,
            vec![
                vec!["a".to_owned(), "solo".into()],
                vec!["b1".into(), "b2".into(), "b3".into()],
                vec!["d".into()]
            ]
        );
        assert_eq!(info.edges.len(), 6);
        assert_eq!(info.critical_path, ["a", "b1", "d"]);
        assert_eq!(
            info.bottlenecks[0],
            Bottleneck {
                id: "a".into(),
                dependents: 4
            }
        );
        assert_eq!(info.bottlenecks[1].id, "b1");
        assert_eq!(info.bottlenecks.last().map(|b| b.id.as_str()), Some("solo"));
        assert_full_parity(&d);
    }

    #[test]
    fn empty_and_single_node_parity() {
        assert_full_parity(&def(vec![]));
        assert_full_parity(&def(vec![node("only", &[])]));
        assert_full_parity(&def(vec![node("only", &["only", "missing"])]));
    }

    #[test]
    fn disconnected_components_parity() {
        let d = def(vec![
            node("c2", &["c1"]),
            node("a3", &["a2"]),
            node("solo_z", &[]),
            node("a1", &[]),
            node("b2", &["b1"]),
            node("a2", &["a1"]),
            node("b1", &[]),
            node("c1", &[]),
            node("solo_a", &[]),
        ]);
        assert_full_parity(&d);
    }

    #[test]
    fn diamond_lexicographic_tie_breaking_parity() {
        // ["a", "z", "end"] must beat ["b", "c", "end"] even though "z" > "c",
        // because lexicographical comparison starts at the root ("a" < "b").
        let d = def(vec![
            node("end", &["z", "c"]),
            node("z", &["a"]),
            node("c", &["b"]),
            node("a", &[]),
            node("b", &[]),
        ]);
        let info = GraphInfo::of(&d);
        assert_eq!(info.critical_path, ["a", "z", "end"]);
        assert_full_parity(&d);

        // Multiple tied terminal endpoints and multi-layer diamond ties.
        let d2 = def(vec![
            node("t2", &["m2", "m1"]),
            node("t1", &["m3", "m2"]),
            node("m3", &["r1"]),
            node("m2", &["r2", "r1"]),
            node("m1", &["r2"]),
            node("r2", &[]),
            node("r1", &[]),
        ]);
        let info2 = GraphInfo::of(&d2);
        assert_eq!(info2.critical_path, ["r1", "m2", "t1"]);
        assert_full_parity(&d2);
    }

    #[test]
    fn cycles_and_malformed_deps_parity() {
        // Pure cycle.
        assert_full_parity(&def(vec![node("a", &["b"]), node("b", &["a"])]));
        // Acyclic prefix + cycle + downstream tail + disconnected node + unknown/self/dup deps.
        let d = def(vec![
            node("root", &["missing", "root"]),
            node("cyc1", &["root", "cyc2", "cyc2"]),
            node("cyc2", &["cyc1"]),
            node("tail", &["cyc2"]),
            node("clean", &["root"]),
            node("iso", &[]),
        ]);
        assert_full_parity(&d);

        // Direct `wave_numbers` and `downstream` with raw malformed BTreeMap inputs (self-edges,
        // unknown deps, unknown roots, multi-root chains, cycles).
        let raw: BTreeMap<String, BTreeSet<String>> = BTreeMap::from([
            ("a".into(), BTreeSet::from(["ext_root".into()])),
            ("b".into(), BTreeSet::from(["a".into()])),
            ("self".into(), BTreeSet::from(["self".into()])),
            ("cyc1".into(), BTreeSet::from(["cyc2".into()])),
            ("cyc2".into(), BTreeSet::from(["cyc1".into()])),
            ("ok".into(), BTreeSet::new()),
        ]);
        assert_eq!(wave_numbers(&raw), ref_wave_numbers(&raw));
        for roots in [
            BTreeSet::new(),
            BTreeSet::from(["ext_root".into()]),
            BTreeSet::from(["ext_root".into(), "a".into()]),
            BTreeSet::from(["cyc1".into()]),
            BTreeSet::from(["self".into(), "ok".into()]),
        ] {
            assert_eq!(downstream(&raw, &roots), ref_downstream(&raw, &roots));
        }
    }

    #[test]
    fn medium_diamond_and_chain_reference_parity() {
        for n in [64usize, 200] {
            assert_full_parity(&diamond_dag(n));
            assert_full_parity(&chain_dag(n));
        }
    }

    #[test]
    fn large_diamond_and_chain_exact_parity() {
        for n in [64usize, 200, 500, 1000] {
            // Layered width-4 diamond DAG exact expected values.
            let d = diamond_dag(n);
            let info = GraphInfo::of(&d);
            let width = 4;
            let num_waves = n.div_ceil(width);
            assert_eq!(info.waves.len(), num_waves);
            for w in 0..num_waves {
                let start = w * width;
                let end = (start + width).min(n);
                let expected_wave: Vec<String> = (start..end).map(|i| format!("n{i:04}")).collect();
                assert_eq!(info.waves[w], expected_wave);
            }
            let expected_edges: Vec<Edge> = (width..n)
                .flat_map(|i| {
                    let prev_start = (i / width - 1) * width;
                    (prev_start..prev_start + width).map(move |j| Edge {
                        from: format!("n{j:04}"),
                        to: format!("n{i:04}"),
                    })
                })
                .collect();
            assert_eq!(info.edges, expected_edges);
            let expected_cp: Vec<String> = (0..num_waves)
                .map(|w| format!("n{:04}", w * width))
                .collect();
            assert_eq!(info.critical_path, expected_cp);
            let expected_bottlenecks: Vec<Bottleneck> = (0..n)
                .map(|i| {
                    let next_layer_start = (i / width + 1) * width;
                    Bottleneck {
                        id: format!("n{i:04}"),
                        dependents: n.saturating_sub(next_layer_start),
                    }
                })
                .collect();
            assert_eq!(info.bottlenecks, expected_bottlenecks);

            // Deep chain DAG exact expected values.
            let c = chain_dag(n);
            let c_info = GraphInfo::of(&c);
            assert_eq!(c_info.waves.len(), n);
            for i in 0..n {
                assert_eq!(c_info.waves[i], vec![format!("c{i:04}")]);
            }
            let expected_c_edges: Vec<Edge> = (1..n)
                .map(|i| Edge {
                    from: format!("c{:04}", i - 1),
                    to: format!("c{i:04}"),
                })
                .collect();
            assert_eq!(c_info.edges, expected_c_edges);
            let expected_c_cp: Vec<String> = (0..n).map(|i| format!("c{i:04}")).collect();
            assert_eq!(c_info.critical_path, expected_c_cp);
            let expected_c_bottlenecks: Vec<Bottleneck> = (0..n)
                .map(|i| Bottleneck {
                    id: format!("c{i:04}"),
                    dependents: n - 1 - i,
                })
                .collect();
            assert_eq!(c_info.bottlenecks, expected_c_bottlenecks);
        }
    }
}
