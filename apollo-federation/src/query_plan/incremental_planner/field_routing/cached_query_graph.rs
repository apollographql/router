//! Planner-owned routing indexes and their operation-specific override view.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::OnceLock;

use apollo_compiler::Name;
use hashbrown::HashMap;
use petgraph::graph::EdgeIndex;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;

use super::response_keys::RequiresLookup;
use crate::error::FederationError;
use crate::operation::Field;
use crate::operation::InlineFragment;
use crate::operation::SelectionSet;
use crate::query_graph::OverrideConditions;
use crate::query_graph::QueryGraph;
use crate::query_graph::QueryGraphEdgeTransition;
use crate::schema::ValidFederationSchema;

type KeyExitsCache = RefCell<HashMap<NodeIndex, Arc<[KeyExit]>>>;

/// A key-resolution edge leaving a node for another subgraph.
pub(crate) struct KeyExit {
    pub(crate) target: NodeIndex,
    /// Index into [`CachedQueryGraph::subgraph_count`] slots, so visited
    /// sets can be indexed instead of comparing names.
    pub(crate) subgraph: usize,
    pub(crate) subgraph_name: Arc<str>,
    pub(crate) conditions: Option<Arc<SelectionSet>>,
}

/// Each untouched slot costs one pointer, even for large routing tables.
#[derive(Default)]
struct LazySlot<T>(OnceLock<Box<T>>);

impl<T> LazySlot<T> {
    fn get_or_init(&self, init: impl FnOnce() -> T) -> &T {
        self.0.get_or_init(|| Box::new(init()))
    }
}

#[derive(Default)]
struct NodeRouting {
    members: OnceLock<Option<Arc<HashSet<Name>>>>,
    fields: HashMap<Name, Option<EdgeIndex>>,
    fragments: HashMap<Name, EdgeIndex>,
}

#[derive(Default)]
pub(super) struct TypeRouting {
    pub(super) names: OnceLock<Arc<Vec<Name>>>,
    pub(super) multiple: OnceLock<HashSet<Name>>,
}

/// The graph and schema are immutable for a planner's lifetime. Dense slots
/// avoid storing names twice and allocate routing data only for visited nodes.
pub(crate) struct RoutingIndex {
    types: Box<[LazySlot<TypeRouting>]>,
    pub(crate) requires: RequiresLookup,
    pub(crate) query_graph: Arc<QueryGraph>,
    nodes: Box<[LazySlot<NodeRouting>]>,
}

impl RoutingIndex {
    pub(crate) fn new(query_graph: Arc<QueryGraph>, schema: &ValidFederationSchema) -> Self {
        let nodes = query_graph
            .graph()
            .node_indices()
            .map(|_| LazySlot::default())
            .collect();
        Self {
            query_graph,
            nodes,
            types: schema
                .schema()
                .types
                .keys()
                .map(|_| LazySlot::default())
                .collect(),
            requires: RequiresLookup::new(schema),
        }
    }

    pub(super) fn type_routing(
        &self,
        schema: &ValidFederationSchema,
        name: &Name,
    ) -> Option<&TypeRouting> {
        let index = schema.schema().types.get_index_of(name)?;
        Some(self.types[index].get_or_init(Default::default))
    }

    fn node(&self, node: NodeIndex) -> &NodeRouting {
        self.nodes[node.index()].get_or_init(|| {
            let mut routing = NodeRouting::default();
            let edges = self.query_graph.out_edges(node);
            for edge in edges {
                match &edge.weight().transition {
                    QueryGraphEdgeTransition::FieldCollection {
                        field_definition_position,
                        ..
                    } => {
                        // Multiple candidates need the graph's override-aware selection.
                        routing
                            .fields
                            .entry(field_definition_position.field_name().clone())
                            .and_modify(|slot| *slot = None)
                            .or_insert(Some(edge.id()));
                    }
                    QueryGraphEdgeTransition::Downcast {
                        to_type_position, ..
                    } => {
                        routing
                            .fragments
                            .entry(to_type_position.type_name().clone())
                            .or_insert(edge.id());
                    }
                    _ => {}
                }
            }
            routing
        })
    }

    pub(super) fn members(
        &self,
        node: NodeIndex,
        compute: impl FnOnce() -> Option<Arc<HashSet<Name>>>,
    ) -> Option<Arc<HashSet<Name>>> {
        self.node(node).members.get_or_init(compute).clone()
    }
}

pub(crate) struct CachedQueryGraph {
    pub(super) index: Arc<RoutingIndex>,
    key_exits: KeyExitsCache,
    override_conditions: OverrideConditions,
}

impl CachedQueryGraph {
    pub(crate) fn new(index: Arc<RoutingIndex>, override_conditions: OverrideConditions) -> Self {
        Self {
            index,
            key_exits: RefCell::new(HashMap::new()),
            override_conditions,
        }
    }

    /// Slots for [`Self::subgraph_index`]: one per subgraph schema, plus one
    /// for the federated root source, the only source without one.
    pub(super) fn subgraph_count(&self) -> usize {
        self.index.query_graph.subgraph_schemas().len() + 1
    }

    pub(super) fn subgraph_index(&self, source: &str) -> usize {
        self.index
            .query_graph
            .subgraph_schemas()
            .get_index_of(source)
            .unwrap_or(self.index.query_graph.subgraph_schemas().len())
    }

    /// Key-resolution edges out of `node` into other nodes, in edge order.
    /// Chained key-hop search walks these for every field it routes, and
    /// scanning all of a node's out edges for them each time dominated it.
    pub(super) fn key_exits(&self, node: NodeIndex) -> Result<Arc<[KeyExit]>, FederationError> {
        if let Some(cached) = self.key_exits.borrow().get(&node) {
            return Ok(cached.clone());
        }
        let exits: Arc<[KeyExit]> = self
            .index
            .query_graph
            .out_edges(node)
            .into_iter()
            .filter(|edge| {
                matches!(
                    edge.weight().transition,
                    QueryGraphEdgeTransition::KeyResolution
                )
            })
            .map(|edge| {
                let target = edge.target();
                let source = &self.index.query_graph.node_weight(target)?.source;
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

    pub(crate) fn edge_for_field(&self, node: NodeIndex, field: &Field) -> Option<EdgeIndex> {
        let Some(edge) = *self
            .index
            .node(node)
            .fields
            .get(field.field_position.field_name())?
        else {
            return self
                .index
                .query_graph
                .edge_for_field(node, field, &self.override_conditions);
        };
        self.index.query_graph.graph()[edge]
            .satisfies_override_conditions(&self.override_conditions)
            .then_some(edge)
    }

    pub(super) fn edge_for_inline_fragment(
        &self,
        node: NodeIndex,
        inline_fragment: &InlineFragment,
    ) -> Option<EdgeIndex> {
        let ty = inline_fragment.type_condition_position.as_ref()?;
        self.index.node(node).fragments.get(ty.type_name()).copied()
    }
}
