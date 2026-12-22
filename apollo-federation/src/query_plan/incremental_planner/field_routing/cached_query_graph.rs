//! Planner-owned routing indexes and their operation-specific override view.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::OnceLock;

use apollo_compiler::Name;
use hashbrown::HashMap;
use parking_lot::RwLock;
use petgraph::graph::EdgeIndex;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;

use super::ArcKey;
use super::ConditionsKey;
use super::NodeSource;
use super::RoutingSiteKey;
use super::conditions::can_satisfy_conditions;
use super::response_keys::RequiresLookup;
use super::routing::RoutingChoice;
use super::routing::selection_leaf_count;
use crate::error::FederationError;
use crate::operation::Field;
use crate::operation::InlineFragment;
use crate::operation::SelectionMap;
use crate::operation::SelectionSet;
use crate::query_graph::OverrideConditions;
use crate::query_graph::QueryGraph;
use crate::query_graph::QueryGraphEdgeTransition;
use crate::schema::ValidFederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;

/// Only schema facts belong here. Provided keys and disabled subgraphs vary by route.
pub(super) struct Hop {
    pub(super) is_root: bool,
    pub(super) local: bool,
    pub(super) leaf_count: usize,
    pub(super) target: NodeIndex,
    /// Index into [`RoutingIndex::subgraph_count`] slots, so visited
    /// sets can be indexed instead of comparing names.
    pub(super) subgraph: usize,
    pub(super) subgraph_name: Arc<str>,
    pub(super) conditions: Option<Arc<SelectionSet>>,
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
    roots: Box<[NodeIndex]>,
    hops: Vec<Hop>,
    local_key: OnceLock<Option<(Arc<SelectionSet>, usize)>>,
    results: LazySlot<RwLock<NodeResults>>,
}

/// Keys and conditions come from schema coordinates and planner-owned field
/// sets. Client selections and response paths stay in the search space.
#[derive(Default)]
pub(super) struct NodeResults {
    satisfiable: HashMap<ConditionsKey, bool>,
    pub(super) hops: HashMap<RoutingSiteKey, Arc<[RoutingChoice]>>,
    pub(super) routable: HashMap<ArcKey<SelectionMap>, bool>,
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

    fn node(&self, node: NodeIndex) -> &NodeRouting {
        self.nodes[node.index()].get_or_init(|| {
            let mut routing = NodeRouting::default();
            let edges = self.query_graph.out_edges(node);
            // Root transitions form a dense graph. Store only destinations unless
            // keys and roots must be interleaved for deterministic tie breaking.
            let has_keys = edges.iter().any(|edge| {
                matches!(
                    edge.weight().transition,
                    QueryGraphEdgeTransition::KeyResolution
                )
            });
            let mut roots = Vec::new();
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
                    QueryGraphEdgeTransition::RootTypeResolution { .. } if !has_keys => {
                        roots.push(edge.target())
                    }
                    QueryGraphEdgeTransition::KeyResolution
                    | QueryGraphEdgeTransition::RootTypeResolution { .. } => {
                        let target = edge.target();
                        let source = &self.query_graph.graph()[target].source;
                        let conditions = &edge.weight().conditions;
                        let is_root = matches!(
                            edge.weight().transition,
                            QueryGraphEdgeTransition::RootTypeResolution { .. }
                        );
                        routing.hops.push(Hop {
                            target,
                            subgraph: self.subgraph_index(source),
                            subgraph_name: source.clone(),
                            conditions: conditions.clone(),
                            is_root,
                            local: is_root
                                || conditions
                                    .as_ref()
                                    .is_none_or(|key| self.local_conditions(node, key)),
                            leaf_count: conditions
                                .as_ref()
                                .map_or(0, |key| selection_leaf_count(key)),
                        });
                    }
                    _ => {}
                }
            }
            routing.roots = roots.into_boxed_slice();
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

    fn local_conditions(&self, node: NodeIndex, key: &SelectionSet) -> bool {
        let origin = &self.query_graph.graph()[node];
        let Ok(ty) = CompositeTypeDefinitionPosition::try_from(origin.type_.clone()) else {
            return false;
        };
        self.query_graph
            .schema_by_source(&origin.source)
            .is_ok_and(|schema| can_satisfy_conditions(key, &ty, schema))
    }

    pub(super) fn root_targets(&self, node: NodeIndex) -> &[NodeIndex] {
        &self.node(node).roots
    }

    pub(super) fn hops(&self, node: NodeIndex) -> &[Hop] {
        &self.node(node).hops
    }

    pub(super) fn results(&self, node: NodeIndex) -> &RwLock<NodeResults> {
        self.node(node).results.get_or_init(Default::default)
    }

    pub(super) fn has_hops(&self, node: NodeIndex) -> bool {
        let routing = self.node(node);
        !routing.roots.is_empty() || !routing.hops.is_empty()
    }

    /// Only keys and requirements owned by the planner can be retained here.
    pub(super) fn can_satisfy(
        &self,
        node: NodeIndex,
        conditions: &Arc<SelectionSet>,
        source: &NodeSource,
    ) -> bool {
        let routing = self.node(node);
        if let Some(hop) = routing.hops.iter().find(|h| {
            h.conditions
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, conditions))
        }) {
            return hop.local;
        }
        let key = ConditionsKey::new(conditions);
        let results = self.results(node);
        if let Some(&cached) = results.read().satisfiable.get(&key) {
            return cached;
        }
        let result = can_satisfy_conditions(conditions, &source.type_pos, &source.schema);
        results.write().satisfiable.insert(key, result);
        result
    }

    pub(super) fn local_key(
        &self,
        node: NodeIndex,
    ) -> Result<Option<(Arc<SelectionSet>, usize)>, FederationError> {
        let slot = &self.node(node).local_key;
        if let Some(key) = slot.get() {
            return Ok(key.clone());
        }
        let key = self
            .query_graph
            .get_locally_satisfiable_key(node)?
            .map(|key| {
                let count = selection_leaf_count(&key);
                (Arc::new(key), count)
            });
        Ok(slot.get_or_init(|| key).clone())
    }
}

pub(crate) struct CachedQueryGraph {
    pub(super) index: Arc<RoutingIndex>,
    override_conditions: OverrideConditions,
    pub(super) default_overrides: bool,
}

impl CachedQueryGraph {
    pub(crate) fn new(index: Arc<RoutingIndex>, override_conditions: OverrideConditions) -> Self {
        let default_overrides = override_conditions.len()
            == index.query_graph.override_condition_labels().len()
            && !override_conditions.values().any(|enabled| *enabled);
        Self {
            default_overrides,
            index,
            override_conditions,
        }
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
