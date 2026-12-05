//! Steps group compatible entity fetches for greedy batching. Execution
//! follows batch dependencies rather than imposing global step barriers.
//!
//! Each fetch has a window of steps it can run at without making the plan
//! deeper: from one past its deepest dependency to one before its shallowest
//! dependent. `Asap` runs every fetch at the start of its window. `Slack`
//! moves terminal entity fetches to the same subgraph onto one step within
//! their windows, so the batch pass sends them as one request.

use std::collections::HashMap;

use indexmap::IndexMap;
use petgraph::Direction;
use petgraph::stable_graph::NodeIndex;
use petgraph::visit::EdgeRef;

use super::FetchGraph;
use super::FetchGroupKind;
use crate::query_plan::query_planner::GreedyMerge;

/// The steps a fetch can run at, inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    earliest: u32,
    latest: u32,
}

impl Window {
    fn contains(&self, step: u32) -> bool {
        self.earliest <= step && step <= self.latest
    }
}

/// `nodes` with their dependencies and dependents among `nodes`, by position.
/// Edges to fetches outside `nodes` are left out: those run in an enclosing or
/// earlier `@defer` block.
struct Levels {
    parents: Vec<Vec<usize>>,
    children: Vec<Vec<usize>>,
    /// The number of steps, one more than the longest chain of fetches.
    depth: u32,
}

impl Levels {
    /// `nodes` must be in dependency order.
    fn new(graph: &FetchGraph, nodes: &[NodeIndex]) -> Self {
        let position: HashMap<NodeIndex, usize> =
            nodes.iter().enumerate().map(|(i, n)| (*n, i)).collect();
        let mut parents = vec![Vec::new(); nodes.len()];
        let mut children = vec![Vec::new(); nodes.len()];
        for (i, node) in nodes.iter().enumerate() {
            for edge in graph.graph.edges_directed(*node, Direction::Outgoing) {
                if let Some(&j) = position.get(&edge.target()) {
                    children[i].push(j);
                    parents[j].push(i);
                }
            }
        }
        Self::with_edges(parents, children)
    }

    fn with_edges(parents: Vec<Vec<usize>>, children: Vec<Vec<usize>>) -> Self {
        let mut levels = Self {
            parents,
            children,
            depth: 0,
        };
        levels.depth = levels
            .windows(&[])
            .iter()
            .map(|w| w.earliest + 1)
            .max()
            .unwrap_or(0);
        levels
    }

    /// Each fetch's window, with `pins` (by position) fixing some fetches'
    /// steps. Every pin must be within the window computed without it.
    fn windows(&self, pins: &[Option<u32>]) -> Vec<Window> {
        let pin = |i: usize| pins.get(i).copied().flatten();
        let count = self.parents.len();
        let mut earliest = vec![0u32; count];
        for i in 0..count {
            let after_parents = self.parents[i]
                .iter()
                .map(|p| earliest[*p] + 1)
                .max()
                .unwrap_or(0);
            earliest[i] = pin(i).unwrap_or(after_parents).max(after_parents);
        }
        let last = self.depth.saturating_sub(1);
        let mut latest = vec![last; count];
        for i in (0..count).rev() {
            let before_children = self.children[i]
                .iter()
                .map(|c| latest[*c].saturating_sub(1))
                .min()
                .unwrap_or(last);
            latest[i] = pin(i).unwrap_or(before_children).min(before_children);
        }
        earliest
            .into_iter()
            .zip(latest)
            .map(|(earliest, latest)| Window { earliest, latest })
            .collect()
    }
}

impl FetchGraph {
    /// The step each of `nodes` runs at, by position in `nodes`. `nodes` must
    /// be in dependency order; a fetch always runs at a later step than its
    /// dependencies among `nodes`, and no fetch runs later than the longest
    /// chain of fetches requires.
    pub(super) fn steps(&self, nodes: &[NodeIndex], merge: GreedyMerge) -> Vec<u32> {
        let levels = Levels::new(self, nodes);
        let pins = match merge {
            GreedyMerge::Asap => Vec::new(),
            GreedyMerge::Slack => self.slack_pins(nodes, &levels),
        };
        levels
            .windows(&pins)
            .into_iter()
            .map(|w| w.earliest)
            .collect()
    }

    /// Interval stabbing, one subgraph at a time, the subgraph with the most
    /// entity fetches first. Of the subgraph's fetches not yet placed, the one
    /// whose window ends first is pinned at the end of its window, and every
    /// other fetch whose window still contains that step joins it. Windows are
    /// recomputed after each pin, since a pin narrows its dependencies' and
    /// dependents' windows. A fetch nothing joins stays at the start of its
    /// window rather than being delayed for nothing.
    fn slack_pins(&self, nodes: &[NodeIndex], levels: &Levels) -> Vec<Option<u32>> {
        let mut by_subgraph: IndexMap<&str, Vec<usize>> = IndexMap::new();
        for (i, node) in nodes.iter().enumerate() {
            let group = &self.graph[*node];
            if matches!(group.kind, FetchGroupKind::Entity { .. })
                && self
                    .graph
                    .neighbors_directed(*node, Direction::Outgoing)
                    .next()
                    .is_none()
            {
                by_subgraph.entry(&group.subgraph).or_default().push(i);
            }
        }
        // Stable, so subgraphs with as many fetches keep their first-use order.
        by_subgraph.sort_by(|_, a, _, b| b.len().cmp(&a.len()));

        let mut pins: Vec<Option<u32>> = vec![None; nodes.len()];
        for (_, mut unplaced) in by_subgraph {
            if unplaced.len() < 2 {
                continue;
            }
            while !unplaced.is_empty() {
                let windows = levels.windows(&pins);
                let Some(&first) = unplaced
                    .iter()
                    .min_by_key(|i| (windows[**i].latest, windows[**i].earliest))
                else {
                    break;
                };
                let step = windows[first].latest;
                let mut trial = pins.clone();
                trial[first] = Some(step);
                let mut joined = vec![first];
                for &other in &unplaced {
                    if other == first {
                        continue;
                    }
                    if levels.windows(&trial)[other].contains(step) {
                        trial[other] = Some(step);
                        joined.push(other);
                    }
                }
                if joined.len() > 1 {
                    pins = trial;
                } else {
                    pins[first] = Some(windows[first].earliest);
                }
                unplaced.retain(|i| !joined.contains(i));
            }
        }
        pins
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Levels over a graph given as `(parent, child)` positions.
    fn levels(count: usize, edges: &[(usize, usize)]) -> Levels {
        let mut parents = vec![Vec::new(); count];
        let mut children = vec![Vec::new(); count];
        for &(p, c) in edges {
            parents[c].push(p);
            children[p].push(c);
        }
        Levels::with_edges(parents, children)
    }

    fn window(earliest: u32, latest: u32) -> Window {
        Window { earliest, latest }
    }

    #[test]
    fn slack_only_delays_terminal_fetches_including_dependents_outside_scope() {
        for has_dependent in [false, true] {
            let mut graph = FetchGraph::new();
            let nodes: Vec<_> = ["root", "batch", "middle", "batch", "dependent"]
                .into_iter()
                .map(|subgraph| graph.add_entity_group(&std::sync::Arc::from(subgraph), Vec::new()))
                .collect();
            for (parent, child) in [(0, 1), (0, 2), (2, 3)] {
                graph.add_dependency(nodes[parent], nodes[child], Vec::new());
            }
            if has_dependent {
                graph.add_dependency(nodes[1], nodes[4], Vec::new());
            }
            let scope = &nodes[..4];
            assert_eq!(graph.steps(scope, GreedyMerge::Asap), vec![0, 1, 1, 2]);
            assert_eq!(
                graph.steps(scope, GreedyMerge::Slack),
                vec![0, if has_dependent { 1 } else { 2 }, 1, 2],
                "has_dependent={has_dependent}"
            );
        }
    }

    #[test]
    fn windows_span_from_after_dependencies_to_before_dependents() {
        // 0 -> 1 -> 2 and 0 -> 3: 3 can run at step 1 or 2.
        let levels = levels(4, &[(0, 1), (1, 2), (0, 3)]);
        assert_eq!(levels.depth, 3);
        assert_eq!(
            levels.windows(&[]),
            vec![window(0, 0), window(1, 1), window(2, 2), window(1, 2)]
        );
    }

    #[test]
    fn a_pin_narrows_dependents_and_dependencies() {
        // 0 -> 1 -> 2 -> 5 and 0 -> 3 -> 4, depth 4. Pinning 3 at step 2
        // leaves 4 only step 3; pinning 1 at step 1 leaves 2 only step 2,
        // which it already had because of 5.
        let levels = levels(6, &[(0, 1), (1, 2), (0, 3), (3, 4), (2, 5)]);
        assert_eq!(levels.depth, 4);
        let windows = levels.windows(&[None, Some(1), None, Some(2), None, None]);
        assert_eq!(windows[2], window(2, 2));
        assert_eq!(windows[3], window(2, 2));
        assert_eq!(windows[4], window(3, 3));
    }
}
