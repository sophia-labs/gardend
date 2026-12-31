use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Pick endpoint-complete neighborhoods from the bounded candidate edges.
/// Direction and multiplicity are preserved when rendering, but neither
/// should bias the choice of the seed toward repeated citations.
pub(crate) fn select_nodes(edges: &[(String, String, String)], limit: usize) -> BTreeSet<&str> {
    let mut neighbors: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (s, o, _) in edges {
        neighbors.entry(s).or_default().insert(o);
        neighbors.entry(o).or_default().insert(s);
    }
    let mut seeds = neighbors
        .iter()
        .map(|(&node, adjacent)| {
            let peers = adjacent.len() - usize::from(adjacent.contains(node));
            (Reverse(peers), node)
        })
        .collect::<Vec<_>>();
    seeds.sort_unstable();
    let mut selected = BTreeSet::new();
    let mut queue = VecDeque::new();
    for (_, seed) in seeds {
        if selected.len() == limit {
            break;
        }
        // Starting a new component normally needs two slots. Only a
        // self-loop can give one last isolated seed an incident edge.
        if selected.len() + 1 == limit && !neighbors[seed].contains(seed) {
            continue;
        }
        if !selected.insert(seed) {
            continue;
        }
        queue.push_back(seed);
        while let Some(node) = queue.pop_front() {
            for &next in &neighbors[node] {
                if selected.len() == limit {
                    return selected;
                }
                if selected.insert(next) {
                    queue.push_back(next);
                }
            }
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(s: &str, o: &str) -> (String, String, String) {
        (s.into(), o.into(), "urn:cites".into())
    }

    #[test]
    fn exhibits_retain_complete_register_neighborhoods() {
        let mut edges: Vec<_> = (0..128)
            .map(|i| {
                edge(
                    &format!("urn:exhibit:{i}"),
                    &format!("urn:register:{}", i % 8),
                )
            })
            .collect();
        let selected = select_nodes(&edges, 20);
        assert_eq!(selected.len(), 20);
        assert!(selected.contains("urn:register:0"));
        assert!(selected.contains("urn:register:1"));
        let retained = edges
            .iter()
            .filter(|(s, o, _)| selected.contains(s.as_str()) && selected.contains(o.as_str()));
        assert_eq!(retained.count(), 18);
        let expected: Vec<String> = selected.into_iter().map(str::to_owned).collect();
        edges.reverse();
        assert_eq!(
            select_nodes(&edges, 20).into_iter().collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn a_last_slot_needs_a_loop_or_an_existing_neighbor() {
        let edges = [edge("a", "b"), edge("c", "d")];
        assert!(select_nodes(&edges, 1).is_empty());
        assert_eq!(select_nodes(&edges, 3), BTreeSet::from(["a", "b"]));
        let loops = [edge("a", "b"), edge("c", "c")];
        assert_eq!(select_nodes(&loops, 1), BTreeSet::from(["c"]));
        assert_eq!(select_nodes(&loops, 3).len(), 3);
    }

    #[test]
    fn distinct_neighbors_outweigh_parallel_edges_and_direction() {
        let edges = [
            edge("a", "b"),
            edge("a", "b"),
            edge("b", "a"),
            edge("h", "x"),
            edge("y", "h"),
        ];
        assert_eq!(select_nodes(&edges, 3), BTreeSet::from(["h", "x", "y"]));
        assert_eq!(select_nodes(&edges, 10).len(), 5);
        assert!(select_nodes(&[], 3).is_empty());
    }

    #[test]
    fn every_selected_node_has_a_retained_incident_edge() {
        let edges: Vec<_> = (0..100)
            .map(|i| edge(&i.to_string(), &(i * 37 % 100).to_string()))
            .collect();
        for limit in 1..=100 {
            let selected = select_nodes(&edges, limit);
            assert!(selected.len() <= limit);
            let mut endpoints = BTreeSet::new();
            for (s, o, _) in &edges {
                if selected.contains(s.as_str()) && selected.contains(o.as_str()) {
                    endpoints.insert(s.as_str());
                    endpoints.insert(o.as_str());
                }
            }
            assert_eq!(selected, endpoints);
        }
    }
}
