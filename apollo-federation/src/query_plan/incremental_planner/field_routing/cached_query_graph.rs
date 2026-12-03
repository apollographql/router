//! Wrapper around a QueryGraph pairing it with the operation's override
//! conditions. Field, downcast, `key_exits`, and `hop_edges` lookups delegate
//! directly to `QueryGraph`'s precomputed edge index.

use std::sync::Arc;

use petgraph::graph::EdgeIndex;
use petgraph::graph::NodeIndex;

use crate::operation::Field;
use crate::operation::InlineFragment;
pub(crate) use crate::query_graph::KeyExit;
use crate::query_graph::OverrideConditions;
use crate::query_graph::QueryGraph;

/// Wraps an immutable `QueryGraph` with the operation's override conditions
/// for lookups that recur heavily during planning.
pub(crate) struct CachedQueryGraph {
    pub(crate) query_graph: Arc<QueryGraph>,
    override_conditions: OverrideConditions,
}

impl CachedQueryGraph {
    pub(crate) fn new(
        query_graph: Arc<QueryGraph>,
        override_conditions: OverrideConditions,
    ) -> Self {
        Self {
            query_graph,
            override_conditions,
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
    pub(super) fn key_exits(&self, node: NodeIndex) -> &[KeyExit] {
        self.query_graph.key_exits(node)
    }

    pub(super) fn hop_edges(&self, node: NodeIndex) -> &[EdgeIndex] {
        self.query_graph.hop_edges(node)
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
