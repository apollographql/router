//! Memoizing wrapper around a QueryGraph. The caches here cover the
//! per-node exit-edge lookups (`key_exits`, `hop_edges`) that depend only on
//! the immutable query graph, so they are valid for the entire planning
//! session and never need checkpoint/rollback. Field and downcast lookups
//! delegate directly to `QueryGraph`'s precomputed edge index.

use std::cell::RefCell;
use std::sync::Arc;

use hashbrown::HashMap;
use petgraph::graph::EdgeIndex;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;

use crate::error::FederationError;
use crate::operation::Field;
use crate::operation::InlineFragment;
use crate::operation::SelectionSet;
use crate::query_graph::OverrideConditions;
use crate::query_graph::QueryGraph;
use crate::query_graph::QueryGraphEdgeTransition;

type KeyExitsCache = RefCell<HashMap<NodeIndex, Arc<[KeyExit]>>>;
type HopEdgesCache = RefCell<HashMap<NodeIndex, Arc<[EdgeIndex]>>>;

/// A key-resolution edge leaving a node for another subgraph.
pub(crate) struct KeyExit {
    pub(crate) target: NodeIndex,
    /// Index into [`CachedQueryGraph::subgraph_count`] slots, so visited
    /// sets can be indexed instead of comparing names.
    pub(crate) subgraph: usize,
    pub(crate) subgraph_name: Arc<str>,
    pub(crate) conditions: Option<Arc<SelectionSet>>,
}

/// Wraps an immutable `QueryGraph` with caches for lookups that recur
/// heavily during planning. Every cache is monotonic (grow-only) and keyed
/// on immutable query-graph data, so no rollback is needed.
pub(crate) struct CachedQueryGraph {
    pub(crate) query_graph: Arc<QueryGraph>,
    override_conditions: OverrideConditions,
    key_exits: KeyExitsCache,
    hop_edges: HopEdgesCache,
}

impl CachedQueryGraph {
    pub(crate) fn new(
        query_graph: Arc<QueryGraph>,
        override_conditions: OverrideConditions,
    ) -> Self {
        Self {
            query_graph,
            override_conditions,
            key_exits: RefCell::new(HashMap::new()),
            hop_edges: RefCell::new(HashMap::new()),
        }
    }

    pub(super) fn override_conditions(&self) -> &OverrideConditions {
        &self.override_conditions
    }

    /// Slots for [`Self::subgraph_index`]: one per subgraph schema, plus one
    /// for the federated root source, the only source without one.
    pub(super) fn subgraph_count(&self) -> usize {
        self.query_graph.subgraph_schemas().len() + 1
    }

    pub(super) fn subgraph_index(&self, source: &str) -> usize {
        self.query_graph
            .subgraph_schemas()
            .get_index_of(source)
            .unwrap_or(self.query_graph.subgraph_schemas().len())
    }

    /// Key-resolution edges out of `node` into other nodes, in edge order.
    /// Chained key-hop search walks these for every field it routes, and
    /// scanning all of a node's out edges for them each time dominated it.
    pub(super) fn key_exits(&self, node: NodeIndex) -> Result<Arc<[KeyExit]>, FederationError> {
        if let Some(cached) = self.key_exits.borrow().get(&node) {
            return Ok(cached.clone());
        }
        let mut key_edges: Vec<_> = self
            .query_graph
            .out_edges_unsorted(node)
            .filter(|edge| {
                matches!(
                    edge.weight().transition,
                    QueryGraphEdgeTransition::KeyResolution
                )
            })
            .collect();
        key_edges.sort_by_key(|edge| edge.id());
        let exits: Arc<[KeyExit]> = key_edges
            .into_iter()
            .map(|edge| {
                let target = edge.target();
                let source = &self.query_graph.node_weight(target)?.source;
                Ok(KeyExit {
                    target,
                    subgraph: self.subgraph_index(source),
                    subgraph_name: source.clone(),
                    conditions: edge.weight().conditions.clone(),
                })
            })
            .collect::<Result<_, FederationError>>()?;
        self.key_exits.borrow_mut().insert(node, exits.clone());
        Ok(exits)
    }

    pub(super) fn hop_edges(&self, node: NodeIndex) -> Arc<[EdgeIndex]> {
        if let Some(cached) = self.hop_edges.borrow().get(&node) {
            return cached.clone();
        }
        let mut edges: Vec<EdgeIndex> = self
            .query_graph
            .out_edges_unsorted(node)
            .filter(|edge| {
                matches!(
                    edge.weight().transition,
                    QueryGraphEdgeTransition::KeyResolution
                        | QueryGraphEdgeTransition::RootTypeResolution { .. }
                )
            })
            .map(|edge| edge.id())
            .collect();
        edges.sort_unstable();
        let edges: Arc<[EdgeIndex]> = edges.into();
        self.hop_edges.borrow_mut().insert(node, edges.clone());
        edges
    }

    pub(super) fn edge_for_field(&self, node: NodeIndex, field: &Field) -> Option<EdgeIndex> {
        self.query_graph
            .edge_for_field(node, field, &self.override_conditions)
    }

    pub(super) fn edge_for_inline_fragment(
        &self,
        node: NodeIndex,
        inline_fragment: &InlineFragment,
    ) -> Option<EdgeIndex> {
        self.query_graph
            .edge_for_inline_fragment(node, inline_fragment)
    }
}
