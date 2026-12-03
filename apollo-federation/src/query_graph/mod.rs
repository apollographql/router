use std::fmt::Display;
use std::fmt::Formatter;
use std::hash::Hash;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::NamedType;
use apollo_compiler::schema::Type;
use hashbrown::Equivalent;
use hashbrown::HashMap;
use hashbrown::hash_map::Entry;
use petgraph::Direction;
use petgraph::graph::DiGraph;
use petgraph::graph::EdgeIndex;
use petgraph::graph::EdgeReference;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;

use crate::ensure;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::internal_error;
use crate::operation::Field;
use crate::operation::InlineFragment;
use crate::operation::SelectionSet;
use crate::schema::ValidFederationSchema;
use crate::schema::field_set::parse_field_set;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::FieldDefinitionPosition;
use crate::schema::position::InterfaceFieldDefinitionPosition;
use crate::schema::position::ObjectFieldArgumentDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::schema::position::OutputTypeDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;
use crate::utils::FallibleIterator;

pub mod build_query_graph;
pub(crate) mod condition_resolver;
pub(crate) mod graph_path;
pub mod output;
pub(crate) mod path_tree;

pub use build_query_graph::build_federated_query_graph;
pub use build_query_graph::build_supergraph_api_query_graph;
use graph_path::operation::OpGraphPathContext;
use graph_path::operation::OpGraphPathTrigger;
use graph_path::operation::OpPathElement;

use crate::query_graph::condition_resolver::ConditionResolution;
use crate::query_graph::condition_resolver::ConditionResolver;
use crate::query_graph::graph_path::ExcludedConditions;
use crate::query_graph::graph_path::ExcludedDestinations;
use crate::query_plan::QueryPlanCost;
use crate::query_plan::query_planning_traversal::non_local_selections_estimation;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct QueryGraphNode {
    /// The GraphQL type this node points to.
    pub(crate) type_: QueryGraphNodeType,
    /// An identifier of the underlying schema containing the `type_` this node points to. This is
    /// mainly used in federated query graphs, where the `source` is a subgraph name.
    pub(crate) source: Arc<str>,
    /// True if there is a cross-subgraph edge that is reachable from this node.
    pub(crate) has_reachable_cross_subgraph_edges: bool,
    /// @provides works by creating duplicates of the node/type involved in the provides and adding
    /// the provided edges only to those copies. This means that with @provides, you can have more
    /// than one node per-type-and-subgraph in a query graph. Which is fine, but this `provide_id`
    /// allows distinguishing if a node was created as part of this @provides duplication or not.
    /// The value of this field has no other meaning than to be unique per-@provide, and so all the
    /// nodes copied for a given @provides application will have the same `provide_id`. Overall,
    /// this mostly exists for debugging visualization.
    pub(crate) provide_id: Option<u32>,
    // If present, this node represents a root node of the corresponding kind.
    pub(crate) root_kind: Option<SchemaRootDefinitionKind>,
}

impl QueryGraphNode {
    pub(crate) fn is_root_node(&self) -> bool {
        matches!(self.type_, QueryGraphNodeType::FederatedRootType(_))
    }
}

impl Display for QueryGraphNode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}({})", self.type_, self.source)?;
        if let Some(provide_id) = self.provide_id {
            write!(f, "-{provide_id}")?;
        }
        if self.is_root_node() {
            write!(f, "*")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, derive_more::From, derive_more::IsVariant)]
pub(crate) enum QueryGraphNodeType {
    SchemaType(OutputTypeDefinitionPosition),
    FederatedRootType(SchemaRootDefinitionKind),
}

impl QueryGraphNodeType {
    pub(crate) fn to_composite_type(&self) -> Option<CompositeTypeDefinitionPosition> {
        match self {
            QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Object(pos)) => {
                Some(CompositeTypeDefinitionPosition::Object(pos.clone()))
            }
            QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Interface(pos)) => {
                Some(CompositeTypeDefinitionPosition::Interface(pos.clone()))
            }
            QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Union(pos)) => {
                Some(CompositeTypeDefinitionPosition::Union(pos.clone()))
            }
            QueryGraphNodeType::SchemaType(
                OutputTypeDefinitionPosition::Scalar(_) | OutputTypeDefinitionPosition::Enum(_),
            )
            | QueryGraphNodeType::FederatedRootType(_) => None,
        }
    }

    pub(crate) fn composite_type_name(&self) -> Option<&Name> {
        match self {
            QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Object(pos)) => {
                Some(&pos.type_name)
            }
            QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Interface(pos)) => {
                Some(&pos.type_name)
            }
            QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Union(pos)) => {
                Some(&pos.type_name)
            }
            QueryGraphNodeType::SchemaType(
                OutputTypeDefinitionPosition::Scalar(_) | OutputTypeDefinitionPosition::Enum(_),
            )
            | QueryGraphNodeType::FederatedRootType(_) => None,
        }
    }

    pub(crate) fn is_abstract_type(&self) -> bool {
        matches!(
            self,
            QueryGraphNodeType::SchemaType(
                OutputTypeDefinitionPosition::Interface(_) | OutputTypeDefinitionPosition::Union(_)
            )
        )
    }
}

impl Display for QueryGraphNodeType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryGraphNodeType::SchemaType(pos) => pos.fmt(f),
            QueryGraphNodeType::FederatedRootType(root_kind) => {
                write!(f, "[{root_kind}]")
            }
        }
    }
}

impl TryFrom<QueryGraphNodeType> for CompositeTypeDefinitionPosition {
    type Error = FederationError;

    fn try_from(value: QueryGraphNodeType) -> Result<Self, Self::Error> {
        match value {
            QueryGraphNodeType::SchemaType(ty) => Ok(ty.try_into()?),
            QueryGraphNodeType::FederatedRootType(_) => Err(FederationError::internal(format!(
                r#"Type "{value}" was unexpectedly not a composite type"#
            ))),
        }
    }
}

impl TryFrom<QueryGraphNodeType> for ObjectTypeDefinitionPosition {
    type Error = FederationError;

    fn try_from(value: QueryGraphNodeType) -> Result<Self, Self::Error> {
        match value {
            QueryGraphNodeType::SchemaType(ty) => Ok(ty.try_into()?),
            QueryGraphNodeType::FederatedRootType(_) => Err(FederationError::internal(format!(
                r#"Type "{value}" was unexpectedly not an object type"#
            ))),
        }
    }
}

/// Contains all of the data necessary to connect the object field argument (`argument_coordinate`)
/// with the `@fromContext` to its (grand)parent types contain a matching selection.
#[derive(Debug, PartialEq, Clone)]
pub struct ContextCondition {
    pub(crate) context: String,
    pub(crate) subgraph_name: Arc<str>,
    // This is purposely left unparsed in query graphs, due to @fromContext selection sets being
    // duck-typed.
    pub(crate) selection: String,
    pub(crate) types_with_context_set: IndexSet<CompositeTypeDefinitionPosition>,
    // PORT_NOTE: This field was renamed because the JS name (`namedParameter`) left confusion to
    // how it was different from the argument name.
    pub(crate) argument_name: Name,
    // PORT_NOTE: This field was renamed because the JS name (`coordinate`) was too vague.
    pub(crate) argument_coordinate: ObjectFieldArgumentDefinitionPosition,
    // PORT_NOTE: This field was renamed from the JS name (`argType`) for consistency with the rest
    // of the naming in this struct.
    pub(crate) argument_type: Node<Type>,
}

impl ContextCondition {
    pub(crate) fn types_with_context_set(&self) -> &IndexSet<CompositeTypeDefinitionPosition> {
        &self.types_with_context_set
    }

    pub(crate) fn argument_name(&self) -> &Name {
        &self.argument_name
    }

    pub(crate) fn argument_coordinate(&self) -> &ObjectFieldArgumentDefinitionPosition {
        &self.argument_coordinate
    }

    pub(crate) fn argument_type(&self) -> &Node<Type> {
        &self.argument_type
    }
}

#[derive(Debug, PartialEq, Clone)]
pub(crate) struct QueryGraphEdge {
    /// Indicates what kind of edge this is and what the edge does/represents. For instance, if the
    /// edge represents a field, the `transition` will be a `FieldCollection` transition and will
    /// link to the definition of the field it represents.
    pub(crate) transition: QueryGraphEdgeTransition,
    /// Optional conditions on an edge.
    ///
    /// Conditions are a select of selections (in the GraphQL sense) that the traversal of a query
    /// graph needs to "collect" (traverse edges with transitions corresponding to those selections)
    /// in order to be able to collect that edge.
    ///
    /// Conditions are primarily used for edges corresponding to @key, in which case they correspond
    /// to the fields composing the @key. In other words, for an @key edge, conditions basically
    /// represent the fact that you need the key to be able to use an @key edge.
    ///
    /// Outside of keys, @requires edges also rely on conditions.
    pub(crate) conditions: Option<Arc<SelectionSet>>,
    /// Edges can require that an override condition (provided during query
    /// planning) be met in order to be taken. This is used for progressive
    /// @override, where (at least) 2 subgraphs can resolve the same field, but
    /// one of them has an @override with a label. If the override condition
    /// matches the query plan parameters, this edge can be taken.
    pub(crate) override_condition: Option<Box<OverrideCondition>>,
    /// All arguments with `@fromContext` that need to be matched to an upstream graph path field
    /// whose parent type has the corresponding `@context`.
    pub(crate) required_contexts: Box<[ContextCondition]>,
}

impl QueryGraphEdge {
    pub(crate) fn new(
        transition: QueryGraphEdgeTransition,
        conditions: Option<Arc<SelectionSet>>,
        override_condition: Option<OverrideCondition>,
    ) -> Self {
        Self {
            transition,
            conditions,
            override_condition: override_condition.map(Box::new),
            required_contexts: Box::default(),
        }
    }

    pub(crate) fn satisfies_override_conditions(
        &self,
        conditions_to_check: &OverrideConditions,
    ) -> bool {
        if let Some(override_condition) = &self.override_condition {
            override_condition.check(conditions_to_check)
        } else {
            true
        }
    }
}

impl Display for QueryGraphEdge {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if matches!(
            self.transition,
            QueryGraphEdgeTransition::SubgraphEnteringTransition
        ) && self.conditions.is_none()
        {
            return Ok(());
        }

        match (&self.override_condition, &self.conditions) {
            (Some(override_condition), Some(conditions)) => write!(
                f,
                "{}, {} ⊢ {}",
                conditions, override_condition, self.transition
            ),
            (Some(override_condition), None) => {
                write!(f, "{} ⊢ {}", override_condition, self.transition)
            }
            (None, Some(conditions)) => write!(f, "{} ⊢ {}", conditions, self.transition),
            _ => self.transition.fmt(f),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct OverrideCondition {
    pub(crate) label: Arc<str>,
    pub(crate) condition: bool,
}

impl OverrideCondition {
    pub(crate) fn check(&self, override_conditions: &OverrideConditions) -> bool {
        override_conditions.get(&self.label) == Some(&self.condition)
    }
}

/// For query planning, this is a map of all override condition labels to whether that label is set.
/// For composition satisfiability, this is the same thing, but it's only some of the override
/// conditions. Specifically, for top-level queries in satisfiability, this will only contain those
/// override conditions encountered in the path. For conditions queries in satisfiability, this will
/// be an empty map.
#[derive(Debug, Clone, Default)]
pub(crate) struct OverrideConditions(IndexMap<Arc<str>, bool>);

impl Deref for OverrideConditions {
    type Target = IndexMap<Arc<str>, bool>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for OverrideConditions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl OverrideConditions {
    pub(crate) fn new(graph: &QueryGraph, enabled_conditions: &IndexSet<String>) -> Self {
        Self(
            graph
                .override_condition_labels
                .iter()
                .map(|label| (label.clone(), enabled_conditions.contains(label.as_ref())))
                .collect(),
        )
    }
}

impl Display for OverrideCondition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} = {}", self.label, self.condition)
    }
}

/// The type of query graph edge "transition".
///
/// An edge transition encodes what the edge corresponds to, in the underlying GraphQL schema.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum QueryGraphEdgeTransition {
    /// A field edge, going from (a node for) the field parent type to the field's (base) type.
    FieldCollection {
        /// The name of the schema containing the field.
        source: Arc<str>,
        /// The object/interface field being collected.
        field_definition_position: FieldDefinitionPosition,
        /// Whether this field is part of an @provides.
        is_part_of_provides: bool,
    },
    /// A downcast edge, going from a composite type (object, interface, or union) to another
    /// composite type that intersects that type (i.e. has at least one possible runtime object type
    /// in common with it).
    Downcast {
        /// The name of the schema containing the from/to types.
        source: Arc<str>,
        /// The parent type of the type condition, i.e. the type of the selection set containing
        /// the type condition.
        from_type_position: CompositeTypeDefinitionPosition,
        /// The type of the type condition, i.e. the type coming after "... on".
        to_type_position: CompositeTypeDefinitionPosition,
    },
    /// A key edge (only found in federated query graphs) going from an entity type in a particular
    /// subgraph to the same entity type but in another subgraph. Key transition edges _must_ have
    /// `conditions` corresponding to the key fields.
    KeyResolution,
    /// A root type edge (only found in federated query graphs) going from a root type (query,
    /// mutation or subscription) of a subgraph to the (same) root type of another subgraph. It
    /// encodes the fact that if a subgraph field returns a root type, any subgraph can be queried
    /// from there.
    RootTypeResolution {
        /// The kind of schema root resolved.
        root_kind: SchemaRootDefinitionKind,
    },
    /// A subgraph-entering edge, which is a special case only used for edges coming out of the root
    /// nodes of "federated" query graphs. It does not correspond to any physical GraphQL elements
    /// but can be understood as the fact that the router is always free to start querying any of
    /// the subgraph services as needed.
    SubgraphEnteringTransition,
    /// A "fake" downcast edge (only found in federated query graphs) going from an @interfaceObject
    /// type to an implementation. This encodes the fact that an @interfaceObject type "stands-in"
    /// for any possible implementations (in the supergraph) of the corresponding interface. It is
    /// "fake" because the corresponding edge stays on the @interfaceObject type (this is also why
    /// the "to type" is only a name: that to/casted type does not actually exist in the subgraph
    /// in which the corresponding edge will be found).
    InterfaceObjectFakeDownCast {
        /// The name of the schema containing the from type.
        source: Arc<str>,
        /// The parent type of the type condition, i.e. the type of the selection set containing
        /// the type condition.
        from_type_position: CompositeTypeDefinitionPosition,
        /// The type of the type condition, i.e. the type coming after "... on".
        to_type_name: Name,
    },
}

impl QueryGraphEdgeTransition {
    pub(crate) fn collect_operation_elements(&self) -> bool {
        match self {
            QueryGraphEdgeTransition::FieldCollection { .. } => true,
            QueryGraphEdgeTransition::Downcast { .. } => true,
            QueryGraphEdgeTransition::KeyResolution => false,
            QueryGraphEdgeTransition::RootTypeResolution { .. } => false,
            QueryGraphEdgeTransition::SubgraphEnteringTransition => false,
            QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { .. } => true,
        }
    }

    // NOTE: This function is intended to be used when comparing edges from a
    // federated query graph against edges from an API schema query graph. `other` should be from
    // an API schema graph.
    pub(crate) fn matches_supergraph_transition(
        &self,
        other: &Self,
    ) -> Result<bool, FederationError> {
        ensure!(
            other.collect_operation_elements(),
            "Supergraphs shouldn't have a transition that doesn't collect elements; got {}",
            other,
        );

        match (self, other) {
            (
                QueryGraphEdgeTransition::FieldCollection {
                    field_definition_position,
                    ..
                },
                QueryGraphEdgeTransition::FieldCollection {
                    field_definition_position: other_field_definition_position,
                    ..
                },
            ) => Ok(field_definition_position.field_name()
                == other_field_definition_position.field_name()),
            (
                QueryGraphEdgeTransition::Downcast {
                    to_type_position, ..
                },
                QueryGraphEdgeTransition::Downcast {
                    to_type_position: other_to_type_position,
                    ..
                },
            ) => Ok(to_type_position.type_name() == other_to_type_position.type_name()),
            // NOTE: We check against a downcast, not a fake downcast, as edges from API
            // schemas graphs, which `other` should be from, don't contain interface objects.
            // Thus, the comparison should against a regular downcast.
            (
                QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { to_type_name, .. },
                QueryGraphEdgeTransition::Downcast {
                    to_type_position: other_to_type_position,
                    ..
                },
            ) => Ok(to_type_name == other_to_type_position.type_name()),
            _ => Ok(false),
        }
    }
}

impl Display for QueryGraphEdgeTransition {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            QueryGraphEdgeTransition::FieldCollection {
                field_definition_position,
                ..
            } => {
                write!(f, "{}", field_definition_position.field_name())
            }
            QueryGraphEdgeTransition::Downcast {
                to_type_position, ..
            } => {
                write!(f, "... on {}", to_type_position.type_name())
            }
            QueryGraphEdgeTransition::KeyResolution => {
                write!(f, "key()")
            }
            QueryGraphEdgeTransition::RootTypeResolution { root_kind } => {
                write!(f, "{root_kind}()")
            }
            QueryGraphEdgeTransition::SubgraphEnteringTransition => {
                write!(f, "∅")
            }
            QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { to_type_name, .. } => {
                write!(f, "... on {to_type_name}")
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct NodeNameKey {
    node: NodeIndex,
    name: Name,
}

#[derive(Hash)]
struct NodeNameRef<'a> {
    node: NodeIndex,
    name: &'a Name,
}

impl Equivalent<NodeNameKey> for NodeNameRef<'_> {
    fn equivalent(&self, key: &NodeNameKey) -> bool {
        self.node == key.node && self.name == &key.name
    }
}

#[derive(Debug, Clone, Copy)]
enum IndexedFieldEdges {
    SingleUnconditional(EdgeIndex),
    SingleConditional(EdgeIndex),
    Multiple { start: u32, len: u32 },
}

#[derive(Debug, Clone, Copy)]
enum IndexedEdges {
    Single(EdgeIndex),
    Multiple { start: u32, len: u32 },
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct SourceTypeKey {
    pub(super) source: Arc<str>,
    pub(super) type_name: Name,
}

#[derive(Hash)]
pub(super) struct SourceTypeRef<'a> {
    pub(super) source: &'a str,
    pub(super) type_name: &'a Name,
}

impl Equivalent<SourceTypeKey> for SourceTypeRef<'_> {
    fn equivalent(&self, key: &SourceTypeKey) -> bool {
        self.source == key.source.as_ref() && self.type_name == &key.type_name
    }
}

/// A key-resolution edge leaving a node for another subgraph.
#[derive(Debug)]
pub(crate) struct KeyExit {
    pub(crate) target: NodeIndex,
    /// Index into `subgraphs_by_name.len() + 1` slots, so visited sets can be
    /// indexed instead of comparing names.
    pub(crate) subgraph: usize,
    pub(crate) subgraph_name: Arc<str>,
    pub(crate) conditions: Option<Arc<SelectionSet>>,
}

#[derive(Debug, Default)]
pub(super) struct EdgeLookupIndex {
    field_edges: HashMap<NodeNameKey, IndexedFieldEdges>,
    downcast_edges: HashMap<NodeNameKey, IndexedEdges>,
    fake_downcast_edges: HashMap<NodeNameKey, IndexedEdges>,
    overflow: Vec<EdgeIndex>,
    hop_edge_offsets: Vec<u32>,
    hop_edges: Vec<EdgeIndex>,
    key_exit_offsets: Vec<u32>,
    key_exits: Vec<KeyExit>,
    #[cfg(debug_assertions)]
    built: bool,
}

impl EdgeLookupIndex {
    pub(super) fn build(
        graph: &DiGraph<QueryGraphNode, QueryGraphEdge>,
        subgraphs_by_name: &IndexMap<Arc<str>, ValidFederationSchema>,
    ) -> Self {
        let node_count = graph.node_count();
        let mut field_count = 0usize;
        let mut downcast_count = 0usize;
        let mut fake_downcast_count = 0usize;
        let mut hop_counts = vec![0u32; node_count];
        let mut key_exit_counts = vec![0u32; node_count];
        for edge_id in graph.edge_indices() {
            let Some((head, tail)) = graph.edge_endpoints(edge_id) else {
                continue;
            };
            match &graph[edge_id].transition {
                QueryGraphEdgeTransition::FieldCollection { .. } => field_count += 1,
                QueryGraphEdgeTransition::Downcast { .. } => downcast_count += 1,
                QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { .. } => {
                    fake_downcast_count += 1;
                }
                QueryGraphEdgeTransition::KeyResolution if head != tail => {
                    hop_counts[head.index()] += 1;
                    key_exit_counts[head.index()] += 1;
                }
                QueryGraphEdgeTransition::RootTypeResolution { .. } if head != tail => {
                    hop_counts[head.index()] += 1;
                }
                _ => {}
            }
        }

        let mut hop_edge_offsets = Vec::with_capacity(node_count + 1);
        let mut hop_total = 0u32;
        hop_edge_offsets.push(0);
        for &count in &hop_counts {
            hop_total += count;
            hop_edge_offsets.push(hop_total);
        }

        let mut key_exit_offsets = Vec::with_capacity(node_count + 1);
        let mut key_exit_total = 0u32;
        key_exit_offsets.push(0);
        for &count in &key_exit_counts {
            key_exit_total += count;
            key_exit_offsets.push(key_exit_total);
        }

        let mut hop_edges = vec![EdgeIndex::end(); hop_total as usize];
        let mut hop_cursor = hop_edge_offsets[..node_count].to_vec();
        let mut key_exit_edge_ids = vec![EdgeIndex::end(); key_exit_total as usize];
        let mut key_exit_cursor = key_exit_offsets[..node_count].to_vec();

        let mut field_edges = HashMap::with_capacity(field_count);
        let mut downcast_edges = HashMap::with_capacity(downcast_count);
        let mut fake_downcast_edges = HashMap::with_capacity(fake_downcast_count);
        let mut multi_buckets: Vec<Vec<EdgeIndex>> = Vec::new();

        let insert_simple = |map: &mut HashMap<NodeNameKey, IndexedEdges>,
                             key: NodeNameKey,
                             edge_id: EdgeIndex,
                             multi_buckets: &mut Vec<Vec<EdgeIndex>>| {
            match map.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert(IndexedEdges::Single(edge_id));
                }
                Entry::Occupied(mut slot) => match *slot.get() {
                    IndexedEdges::Single(first) => {
                        let bucket_idx = multi_buckets.len() as u32;
                        multi_buckets.push(vec![first, edge_id]);
                        slot.insert(IndexedEdges::Multiple {
                            start: bucket_idx,
                            len: 0,
                        });
                    }
                    IndexedEdges::Multiple { start, .. } => {
                        multi_buckets[start as usize].push(edge_id);
                    }
                },
            }
        };

        for edge_id in graph.edge_indices() {
            let Some((head, tail)) = graph.edge_endpoints(edge_id) else {
                continue;
            };
            let edge = &graph[edge_id];
            match &edge.transition {
                QueryGraphEdgeTransition::FieldCollection {
                    field_definition_position,
                    ..
                } => {
                    let key = NodeNameKey {
                        node: head,
                        name: field_definition_position.field_name().clone(),
                    };
                    match field_edges.entry(key) {
                        Entry::Vacant(slot) => {
                            let entry = if edge.override_condition.is_some() {
                                IndexedFieldEdges::SingleConditional(edge_id)
                            } else {
                                IndexedFieldEdges::SingleUnconditional(edge_id)
                            };
                            slot.insert(entry);
                        }
                        Entry::Occupied(mut slot) => match *slot.get() {
                            IndexedFieldEdges::SingleUnconditional(first)
                            | IndexedFieldEdges::SingleConditional(first) => {
                                let bucket_idx = multi_buckets.len() as u32;
                                multi_buckets.push(vec![first, edge_id]);
                                slot.insert(IndexedFieldEdges::Multiple {
                                    start: bucket_idx,
                                    len: 0,
                                });
                            }
                            IndexedFieldEdges::Multiple { start, .. } => {
                                multi_buckets[start as usize].push(edge_id);
                            }
                        },
                    }
                }
                QueryGraphEdgeTransition::Downcast {
                    to_type_position, ..
                } => {
                    let key = NodeNameKey {
                        node: head,
                        name: to_type_position.type_name().clone(),
                    };
                    insert_simple(&mut downcast_edges, key, edge_id, &mut multi_buckets);
                }
                QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { to_type_name, .. } => {
                    let key = NodeNameKey {
                        node: head,
                        name: to_type_name.clone(),
                    };
                    insert_simple(&mut fake_downcast_edges, key, edge_id, &mut multi_buckets);
                }
                QueryGraphEdgeTransition::KeyResolution if head != tail => {
                    let h = head.index();
                    hop_edges[hop_cursor[h] as usize] = edge_id;
                    hop_cursor[h] += 1;
                    key_exit_edge_ids[key_exit_cursor[h] as usize] = edge_id;
                    key_exit_cursor[h] += 1;
                }
                QueryGraphEdgeTransition::RootTypeResolution { .. } if head != tail => {
                    let h = head.index();
                    hop_edges[hop_cursor[h] as usize] = edge_id;
                    hop_cursor[h] += 1;
                }
                _ => {}
            }
        }

        let fallback_subgraph = subgraphs_by_name.len();
        let key_exits: Vec<KeyExit> = key_exit_edge_ids
            .into_iter()
            .map(|edge_id| {
                let (_, target) = graph.edge_endpoints(edge_id).expect("indexed edge exists");
                let source = &graph[target].source;
                let subgraph = subgraphs_by_name
                    .get_index_of(source.as_ref())
                    .unwrap_or(fallback_subgraph);
                KeyExit {
                    target,
                    subgraph,
                    subgraph_name: source.clone(),
                    conditions: graph[edge_id].conditions.clone(),
                }
            })
            .collect();

        let mut overflow = Vec::new();
        if !multi_buckets.is_empty() {
            let total: usize = multi_buckets.iter().map(Vec::len).sum();
            overflow.reserve_exact(total);
            let mut ranges: Vec<(u32, u32)> = Vec::with_capacity(multi_buckets.len());
            for bucket in multi_buckets {
                let start = overflow.len() as u32;
                let len = bucket.len() as u32;
                overflow.extend(bucket);
                ranges.push((start, len));
            }
            for entry in field_edges.values_mut() {
                if let IndexedFieldEdges::Multiple { start, len } = entry {
                    let (new_start, new_len) = ranges[*start as usize];
                    *start = new_start;
                    *len = new_len;
                }
            }
            for entry in downcast_edges.values_mut() {
                if let IndexedEdges::Multiple { start, len } = entry {
                    let (new_start, new_len) = ranges[*start as usize];
                    *start = new_start;
                    *len = new_len;
                }
            }
            for entry in fake_downcast_edges.values_mut() {
                if let IndexedEdges::Multiple { start, len } = entry {
                    let (new_start, new_len) = ranges[*start as usize];
                    *start = new_start;
                    *len = new_len;
                }
            }
        }

        Self {
            field_edges,
            downcast_edges,
            fake_downcast_edges,
            overflow,
            hop_edge_offsets,
            hop_edges,
            key_exit_offsets,
            key_exits,
            #[cfg(debug_assertions)]
            built: true,
        }
    }

    fn overflow_slice(&self, start: u32, len: u32) -> &[EdgeIndex] {
        let start = start as usize;
        &self.overflow[start..start + len as usize]
    }
}

#[derive(Debug)]
pub struct QueryGraph {
    /// The "current" source of the query graph. For query graphs representing a single source
    /// graph, this will only ever be one value, but it will change for "federated" query graphs
    /// while they're being built (and after construction, will become FEDERATED_GRAPH_ROOT_SOURCE,
    /// which is a reserved placeholder value).
    current_source: Arc<str>,
    /// The nodes/edges of the query graph. Note that nodes/edges should never be removed, so
    /// indexes are immutable when a node/edge is created.
    graph: DiGraph<QueryGraphNode, QueryGraphEdge>,
    /// The sources on which the query graph was built, which is a set (potentially of size 1) of
    /// GraphQL schema keyed by the name identifying them. Note that the `source` strings in the
    /// nodes/edges of a query graph are guaranteed to be valid key in this map.
    sources: IndexMap<Arc<str>, ValidFederationSchema>,
    /// For federated query graphs, this is a map from subgraph names to their schemas. This is the
    /// same as `sources`, but is missing the dummy source FEDERATED_GRAPH_ROOT_SOURCE which isn't
    /// really a subgraph.
    subgraphs_by_name: IndexMap<Arc<str>, ValidFederationSchema>,
    /// For federated query graphs, this is the supergraph schema; otherwise, this is `None`.
    supergraph_schema: Option<ValidFederationSchema>,
    /// A map (keyed by source) that associates type names of the underlying schema on which this
    /// query graph was built to each of the nodes that points to a type of that name. Note that for
    /// a "federated" query graph source, each type name will only map to a single node.
    types_to_nodes_by_source: IndexMap<Arc<str>, IndexMap<NamedType, IndexSet<NodeIndex>>>,
    /// A map (keyed by source) that associates schema root kinds to root nodes.
    root_kinds_to_nodes_by_source:
        IndexMap<Arc<str>, IndexMap<SchemaRootDefinitionKind, NodeIndex>>,
    /// Maps an edge to the possible edges that can follow it "productively", that is without
    /// creating a trivially inefficient path.
    ///
    /// More precisely, the entry for an edge is equivalent to looking at the out edges of its tail
    /// node and filtering those edges that "never make sense" after the given edge, which mainly
    /// amounts to avoiding chaining @key edges when we know there is guaranteed to be a better
    /// option. As an example, suppose we have 3 subgraphs A, B and C which all defined an
    /// `@key(fields: "id")` on some entity type `T`. Then it is never interesting to take that @key
    /// edge from B -> C after A -> B because if we're in A and want to get to C, we can always do
    /// A -> C (of course, this is only true because it's the "same" key).
    ///
    /// See `precompute_non_trivial_followup_edges` for more details on which exact edges are
    /// filtered.
    ///
    /// Lastly, note that the main reason for having this field is that its result is pre-computed.
    /// Which in turn is done for performance reasons: having the same key defined in multiple
    /// subgraphs is _the_ most common pattern, and while our later algorithms (composition
    /// validation and query planning) would know to not select those trivially inefficient
    /// "detours", they might have to redo those checks many times and pre-computing once it is
    /// significantly faster (and pretty easy). FWIW, when originally introduced, this optimization
    /// lowered composition validation on a big composition (100+ subgraphs) from ~4 minutes to
    /// ~10 seconds.
    non_trivial_followup_edges: Vec<Arc<[EdgeIndex]>>,
    // PORT_NOTE: This field was renamed from the JS name (`subgraphToArgIndices`) to better
    // align with downstream code.
    /// Maps subgraph names to another map, for any subgraph with usages of `@fromContext`. This
    /// other map then maps subgraph argument positions/coordinates (for `@fromContext` arguments)
    /// to a unique identifier string (specifically, unique across pairs of subgraph names and
    /// argument coordinates). This identifier is called the "context ID".
    arguments_to_context_ids_by_source:
        IndexMap<Arc<str>, IndexMap<ObjectFieldArgumentDefinitionPosition, Name>>,
    override_condition_labels: IndexSet<Arc<str>>,
    /// To speed up the estimation of counting non-local selections, we precompute specific metadata
    /// about the query graph and store that here.
    non_local_selection_metadata: non_local_selections_estimation::QueryGraphMetadata,
    edge_index: EdgeLookupIndex,
    locally_satisfiable_keys: Option<HashMap<SourceTypeKey, Arc<SelectionSet>>>,
}

impl QueryGraph {
    pub(crate) fn name(&self) -> &Arc<str> {
        &self.current_source
    }

    pub(crate) fn graph(&self) -> &DiGraph<QueryGraphNode, QueryGraphEdge> {
        &self.graph
    }

    pub(crate) fn override_condition_labels(&self) -> &IndexSet<Arc<str>> {
        &self.override_condition_labels
    }

    pub(crate) fn supergraph_schema(&self) -> Result<ValidFederationSchema, FederationError> {
        self.supergraph_schema
            .clone()
            .ok_or_else(|| internal_error!("Supergraph schema unexpectedly missing"))
    }

    pub(crate) fn node_weight(&self, node: NodeIndex) -> Result<&QueryGraphNode, FederationError> {
        self.graph
            .node_weight(node)
            .ok_or_else(|| internal_error!("Node unexpectedly missing"))
    }

    fn node_weight_mut(&mut self, node: NodeIndex) -> Result<&mut QueryGraphNode, FederationError> {
        self.graph
            .node_weight_mut(node)
            .ok_or_else(|| internal_error!("Node unexpectedly missing"))
    }

    pub(crate) fn edge_weight(&self, edge: EdgeIndex) -> Result<&QueryGraphEdge, FederationError> {
        self.graph
            .edge_weight(edge)
            .ok_or_else(|| internal_error!("Edge unexpectedly missing"))
    }

    fn edge_weight_mut(&mut self, edge: EdgeIndex) -> Result<&mut QueryGraphEdge, FederationError> {
        self.graph
            .edge_weight_mut(edge)
            .ok_or_else(|| internal_error!("Edge unexpectedly missing"))
    }

    pub(crate) fn edge_head_weight(
        &self,
        edge: EdgeIndex,
    ) -> Result<&QueryGraphNode, FederationError> {
        let (head_id, _) = self.edge_endpoints(edge)?;
        self.node_weight(head_id)
    }

    pub(crate) fn edge_endpoints(
        &self,
        edge: EdgeIndex,
    ) -> Result<(NodeIndex, NodeIndex), FederationError> {
        self.graph
            .edge_endpoints(edge)
            .ok_or_else(|| internal_error!("Edge unexpectedly missing"))
    }

    pub(crate) fn schema(&self) -> Result<&ValidFederationSchema, FederationError> {
        self.schema_by_source(&self.current_source)
    }

    pub(crate) fn schema_by_source(
        &self,
        source: &str,
    ) -> Result<&ValidFederationSchema, FederationError> {
        self.sources
            .get(source)
            .ok_or_else(|| internal_error!(r#"Schema for "{source}" unexpectedly missing"#))
    }

    pub(crate) fn subgraph_schemas(&self) -> &IndexMap<Arc<str>, ValidFederationSchema> {
        &self.subgraphs_by_name
    }

    pub(crate) fn subgraphs(&self) -> impl Iterator<Item = (&Arc<str>, &ValidFederationSchema)> {
        self.subgraphs_by_name.iter()
    }

    /// Returns the node indices whose name matches the given type name.
    pub(crate) fn nodes_for_type(
        &self,
        name: &Name,
    ) -> Result<&IndexSet<NodeIndex>, FederationError> {
        self.types_to_nodes()?
            .get(name)
            .ok_or_else(|| internal_error!("No nodes unexpectedly found for type"))
    }

    pub(crate) fn types_to_nodes(
        &self,
    ) -> Result<&IndexMap<NamedType, IndexSet<NodeIndex>>, FederationError> {
        self.types_to_nodes_by_source(&self.current_source)
    }

    pub(super) fn types_to_nodes_by_source(
        &self,
        source: &str,
    ) -> Result<&IndexMap<NamedType, IndexSet<NodeIndex>>, FederationError> {
        self.types_to_nodes_by_source.get(source).ok_or_else(|| {
            SingleFederationError::Internal {
                message: "Types-to-nodes map unexpectedly missing".to_owned(),
            }
            .into()
        })
    }

    fn types_to_nodes_mut(
        &mut self,
    ) -> Result<&mut IndexMap<NamedType, IndexSet<NodeIndex>>, FederationError> {
        self.types_to_nodes_by_source
            .get_mut(&self.current_source)
            .ok_or_else(|| {
                SingleFederationError::Internal {
                    message: "Types-to-nodes map unexpectedly missing".to_owned(),
                }
                .into()
            })
    }

    pub(crate) fn root_kinds_to_nodes(
        &self,
    ) -> Result<&IndexMap<SchemaRootDefinitionKind, NodeIndex>, FederationError> {
        self.root_kinds_to_nodes_by_source
            .get(&self.current_source)
            .ok_or_else(|| {
                SingleFederationError::Internal {
                    message: "Root-kinds-to-nodes map unexpectedly missing".to_owned(),
                }
                .into()
            })
    }

    pub(crate) fn root_kinds_to_nodes_by_source(
        &self,
        source: &str,
    ) -> Result<&IndexMap<SchemaRootDefinitionKind, NodeIndex>, FederationError> {
        self.root_kinds_to_nodes_by_source
            .get(source)
            .ok_or_else(|| {
                SingleFederationError::Internal {
                    message: "Root-kinds-to-nodes map unexpectedly missing".to_owned(),
                }
                .into()
            })
    }

    fn root_kinds_to_nodes_mut(
        &mut self,
    ) -> Result<&mut IndexMap<SchemaRootDefinitionKind, NodeIndex>, FederationError> {
        self.root_kinds_to_nodes_by_source
            .get_mut(&self.current_source)
            .ok_or_else(|| {
                SingleFederationError::Internal {
                    message: "Root-kinds-to-nodes map unexpectedly missing".to_owned(),
                }
                .into()
            })
    }

    pub(crate) fn context_id_by_source_and_argument(
        &self,
        source: &str,
        argument: &ObjectFieldArgumentDefinitionPosition,
    ) -> Result<&Name, FederationError> {
        self.arguments_to_context_ids_by_source
            .get(source)
            .and_then(|r| r.get(argument))
            .ok_or_else(|| {
                internal_error!("context ID unexpectedly missing for @fromContext argument")
            })
    }

    pub(crate) fn is_context_used(&self) -> bool {
        !self.arguments_to_context_ids_by_source.is_empty()
    }

    pub(crate) fn non_local_selection_metadata(
        &self,
    ) -> &non_local_selections_estimation::QueryGraphMetadata {
        &self.non_local_selection_metadata
    }

    /// All outward edges from the given node (including self-key and self-root-type-resolution
    /// edges). Primarily used by `@defer`, when needing to re-enter a subgraph for a deferred
    /// section.
    pub(crate) fn out_edges_with_federation_self_edges(
        &self,
        node: NodeIndex,
    ) -> Vec<EdgeReference<'_, QueryGraphEdge>> {
        Self::sorted_edges(self.graph.edges_directed(node, Direction::Outgoing))
    }

    /// The outward edges from the given node, minus self-key and self-root-type-resolution edges,
    /// in petgraph's unspecified iteration order. The sole definition of which edges
    /// [`Self::out_edges`] considers.
    pub(crate) fn out_edges_unsorted(
        &self,
        node: NodeIndex,
    ) -> impl Iterator<Item = EdgeReference<'_, QueryGraphEdge>> {
        self.graph
            .edges_directed(node, Direction::Outgoing)
            .filter(|edge_ref| {
                !(edge_ref.source() == edge_ref.target()
                    && matches!(
                        edge_ref.weight().transition,
                        QueryGraphEdgeTransition::KeyResolution
                            | QueryGraphEdgeTransition::RootTypeResolution { .. }
                    ))
            })
    }

    /// The outward edges from the given node, minus self-key and self-root-type-resolution edges,
    /// as they're rarely useful (currently only used by `@defer`).
    pub(crate) fn out_edges(&self, node: NodeIndex) -> Vec<EdgeReference<'_, QueryGraphEdge>> {
        Self::sorted_edges(self.out_edges_unsorted(node))
    }

    /// Edge iteration order is unspecified in petgraph, but appears to be
    /// *reverse* insertion order in practice.
    /// This can affect generated query plans, such as when two options have the same cost.
    /// To match the JS code base, we want to iterate in insertion order.
    ///
    /// Sorting by edge indices relies on documented behavior:
    /// <https://docs.rs/petgraph/latest/petgraph/graph/struct.Graph.html#graph-indices>
    ///
    /// As of this writing, edges of the query graph are removed
    /// in `FederatedQueryGraphBuilder::update_edge_tail` which specifically preserves indices
    /// by pairing with an insertion.
    fn sorted_edges<'graph>(
        edges: impl Iterator<Item = EdgeReference<'graph, QueryGraphEdge>>,
    ) -> Vec<EdgeReference<'graph, QueryGraphEdge>> {
        let mut edges: Vec<_> = edges.collect();
        edges.sort_by_key(|e| -> EdgeIndex { e.id() });
        edges
    }

    pub(crate) fn is_terminal(&self, node: NodeIndex) -> bool {
        self.graph
            .edges_directed(node, Direction::Outgoing)
            .next()
            .is_none()
    }

    pub(crate) fn is_self_key_or_root_edge(
        &self,
        edge: EdgeIndex,
    ) -> Result<bool, FederationError> {
        let edge_weight = self.edge_weight(edge)?;
        let (head, tail) = self.edge_endpoints(edge)?;
        let head_weight = self.node_weight(head)?;
        let tail_weight = self.node_weight(tail)?;
        Ok(head_weight.source == tail_weight.source
            && matches!(
                edge_weight.transition,
                QueryGraphEdgeTransition::KeyResolution
                    | QueryGraphEdgeTransition::RootTypeResolution { .. }
            ))
    }

    // PORT_NOTE: In the JS codebase, this was named `hasValidDirectKeyEdge`.
    pub(crate) fn has_satisfiable_direct_key_edge(
        &self,
        from_node: NodeIndex,
        to_subgraph: &str,
        condition_resolver: &mut impl ConditionResolver,
        max_cost: QueryPlanCost,
    ) -> Result<bool, FederationError> {
        let mut matching_edges: Vec<EdgeIndex> = Vec::new();
        for edge_ref in self.out_edges_unsorted(from_node) {
            let edge_weight = edge_ref.weight();
            if !matches!(
                edge_weight.transition,
                QueryGraphEdgeTransition::KeyResolution
            ) {
                continue;
            }

            let tail = edge_ref.target();
            let tail_weight = self.node_weight(tail)?;
            if tail_weight.source.as_ref() != to_subgraph {
                continue;
            }

            matching_edges.push(edge_ref.id());
        }
        matching_edges.sort_unstable();

        for edge_id in matching_edges {
            let condition_resolution = condition_resolver.resolve(
                edge_id,
                &OpGraphPathContext::default(),
                &ExcludedDestinations::default(),
                &ExcludedConditions::default(),
                None,
            )?;
            let ConditionResolution::Satisfied { cost, .. } = condition_resolution else {
                continue;
            };

            // During composition validation, we consider all conditions to have cost 1.
            if cost <= max_cost {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn locally_satisfiable_key(
        &self,
        edge_index: EdgeIndex,
    ) -> Result<Option<SelectionSet>, FederationError> {
        let edge_head = self.edge_head_weight(edge_index)?;
        let QueryGraphNodeType::SchemaType(type_position) = &edge_head.type_ else {
            return Err(FederationError::internal(
                "Unable to compute locally_satisfiable_key. Edge head was unexpectedly pointing to a federated root type",
            ));
        };
        let Some(subgraph_schema) = self.sources.get(&edge_head.source) else {
            return Err(FederationError::internal(format!(
                "Could not find subgraph source {}",
                edge_head.source
            )));
        };
        let Some(metadata) = subgraph_schema.subgraph_metadata() else {
            return Err(FederationError::internal(format!(
                "Could not find federation metadata for source {}",
                edge_head.source
            )));
        };
        let key_directive_definition = metadata
            .federation_spec_definition()
            .key_directive_definition(subgraph_schema)?;
        let external_metadata = metadata.external_metadata();
        let composite_type_position: CompositeTypeDefinitionPosition =
            type_position.clone().try_into()?;
        let type_ = composite_type_position.get(subgraph_schema.schema())?;
        type_
            .directives()
            .get_all(&key_directive_definition.name)
            .map(|key| {
                metadata
                    .federation_spec_definition()
                    .key_directive_arguments(key)
            })
            .and_then(|key_value| {
                parse_field_set(
                    subgraph_schema,
                    composite_type_position.type_name().clone(),
                    key_value.fields,
                    true,
                )
            })
            .find_ok(|selection| !external_metadata.selects_any_external_field(selection))
    }

    pub(crate) fn hop_edges(&self, node: NodeIndex) -> &[EdgeIndex] {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.edge_index.built,
            "EdgeLookupIndex queried before QueryGraph construction completed",
        );
        let idx = node.index();
        if idx + 1 >= self.edge_index.hop_edge_offsets.len() {
            return &[];
        }
        let start = self.edge_index.hop_edge_offsets[idx] as usize;
        let end = self.edge_index.hop_edge_offsets[idx + 1] as usize;
        &self.edge_index.hop_edges[start..end]
    }

    pub(crate) fn key_exits(&self, node: NodeIndex) -> &[KeyExit] {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.edge_index.built,
            "EdgeLookupIndex queried before QueryGraph construction completed",
        );
        let idx = node.index();
        if idx + 1 >= self.edge_index.key_exit_offsets.len() {
            return &[];
        }
        let start = self.edge_index.key_exit_offsets[idx] as usize;
        let end = self.edge_index.key_exit_offsets[idx + 1] as usize;
        &self.edge_index.key_exits[start..end]
    }

    pub(crate) fn edge_for_field(
        &self,
        node: NodeIndex,
        field: &Field,
        override_conditions: &OverrideConditions,
    ) -> Option<EdgeIndex> {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.edge_index.built,
            "EdgeLookupIndex queried before QueryGraph construction completed",
        );
        // We explicitly avoid comparing parent type's here, to allow interface object
        // fields to match operation fields with the same name but differing types.
        let key = NodeNameRef {
            node,
            name: field.field_position.field_name(),
        };
        match *self.edge_index.field_edges.get(&key)? {
            IndexedFieldEdges::SingleUnconditional(edge_id) => Some(edge_id),
            IndexedFieldEdges::SingleConditional(edge_id) => self.graph[edge_id]
                .satisfies_override_conditions(override_conditions)
                .then_some(edge_id),
            IndexedFieldEdges::Multiple { start, len } => {
                let mut candidates = self
                    .edge_index
                    .overflow_slice(start, len)
                    .iter()
                    .copied()
                    .filter(|&edge_id| {
                        self.graph[edge_id].satisfies_override_conditions(override_conditions)
                    });
                if let Some(candidate) = candidates.next() {
                    // PORT_NOTE: The JS codebase used an assertion rather than a debug assertion here. We
                    // consider it unlikely for there to be more than one candidate given all the code paths
                    // that create edges, so we've downgraded this to a debug assertion.
                    debug_assert!(
                        candidates.next().is_none(),
                        "Unexpectedly found multiple candidates",
                    );
                    Some(candidate)
                } else {
                    None
                }
            }
        }
    }

    pub(crate) fn edge_for_inline_fragment(
        &self,
        node: NodeIndex,
        inline_fragment: &InlineFragment,
    ) -> Option<EdgeIndex> {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.edge_index.built,
            "EdgeLookupIndex queried before QueryGraph construction completed",
        );
        let Some(type_condition_pos) = &inline_fragment.type_condition_position else {
            // No type condition means the type hasn't changed, meaning there is no edge to take.
            return None;
        };
        if self.edge_index.downcast_edges.is_empty() {
            return None;
        }
        // We explicitly avoid comparing type kinds, to allow interface object types to
        // match operation inline fragments (where the supergraph type kind is interface,
        // but the subgraph type kind is object).
        let key = NodeNameRef {
            node,
            name: type_condition_pos.type_name(),
        };
        match *self.edge_index.downcast_edges.get(&key)? {
            IndexedEdges::Single(edge_id) => Some(edge_id),
            IndexedEdges::Multiple { start, len } => {
                let edges = self.edge_index.overflow_slice(start, len);
                // PORT_NOTE: The JS codebase used an assertion rather than a debug assertion here. We
                // consider it unlikely for there to be more than one candidate given all the code paths
                // that create edges, so we've downgraded this to a debug assertion.
                debug_assert!(edges.len() <= 1, "Unexpectedly found multiple candidates",);
                edges.first().copied()
            }
        }
    }

    pub(crate) fn edge_for_interface_object_fake_downcast(
        &self,
        node: NodeIndex,
        to_type_name: &Name,
    ) -> Option<EdgeIndex> {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.edge_index.built,
            "EdgeLookupIndex queried before QueryGraph construction completed",
        );
        if self.edge_index.fake_downcast_edges.is_empty() {
            return None;
        }
        let key = NodeNameRef {
            node,
            name: to_type_name,
        };
        match *self.edge_index.fake_downcast_edges.get(&key)? {
            IndexedEdges::Single(edge_id) => Some(edge_id),
            IndexedEdges::Multiple { start, len } => {
                self.edge_index.overflow_slice(start, len).first().copied()
            }
        }
    }

    pub(crate) fn edge_for_op_graph_path_trigger(
        &self,
        node: NodeIndex,
        op_graph_path_trigger: &OpGraphPathTrigger,
        override_conditions: &OverrideConditions,
    ) -> Option<Option<EdgeIndex>> {
        let OpGraphPathTrigger::OpPathElement(op_path_element) = op_graph_path_trigger else {
            return None;
        };
        match op_path_element {
            OpPathElement::Field(field) => self
                .edge_for_field(node, field, override_conditions)
                .map(Some),
            OpPathElement::InlineFragment(inline_fragment) => {
                if inline_fragment.type_condition_position.is_some() {
                    self.edge_for_inline_fragment(node, inline_fragment)
                        .map(Some)
                } else {
                    Some(None)
                }
            }
        }
    }

    fn first_matching_indexed_edge(
        &self,
        map: &HashMap<NodeNameKey, IndexedEdges>,
        node: NodeIndex,
        name: &Name,
        override_conditions: &OverrideConditions,
    ) -> Option<EdgeIndex> {
        if map.is_empty() {
            return None;
        }
        let key = NodeNameRef { node, name };
        match *map.get(&key)? {
            IndexedEdges::Single(edge_id) => self.graph[edge_id]
                .satisfies_override_conditions(override_conditions)
                .then_some(edge_id),
            IndexedEdges::Multiple { start, len } => self
                .edge_index
                .overflow_slice(start, len)
                .iter()
                .copied()
                .find(|&edge_id| {
                    self.graph[edge_id].satisfies_override_conditions(override_conditions)
                }),
        }
    }

    pub(crate) fn edge_for_transition_graph_path_trigger(
        &self,
        node: NodeIndex,
        transition_graph_path_trigger: &QueryGraphEdgeTransition,
        override_conditions: &OverrideConditions,
    ) -> Result<Option<EdgeIndex>, FederationError> {
        #[cfg(debug_assertions)]
        debug_assert!(
            self.edge_index.built,
            "EdgeLookupIndex queried before QueryGraph construction completed",
        );
        if !transition_graph_path_trigger.collect_operation_elements() {
            if self.out_edges_unsorted(node).next().is_some() {
                return Err(internal_error!(
                    "Supergraphs shouldn't have a transition that doesn't collect elements; got {}",
                    transition_graph_path_trigger,
                ));
            }
            return Ok(None);
        }

        match transition_graph_path_trigger {
            QueryGraphEdgeTransition::FieldCollection {
                field_definition_position,
                ..
            } => {
                let key = NodeNameRef {
                    node,
                    name: field_definition_position.field_name(),
                };
                let Some(&indexed) = self.edge_index.field_edges.get(&key) else {
                    return Ok(None);
                };
                Ok(match indexed {
                    IndexedFieldEdges::SingleUnconditional(edge_id) => Some(edge_id),
                    IndexedFieldEdges::SingleConditional(edge_id) => self.graph[edge_id]
                        .satisfies_override_conditions(override_conditions)
                        .then_some(edge_id),
                    IndexedFieldEdges::Multiple { start, len } => self
                        .edge_index
                        .overflow_slice(start, len)
                        .iter()
                        .copied()
                        .find(|&edge_id| {
                            self.graph[edge_id].satisfies_override_conditions(override_conditions)
                        }),
                })
            }
            QueryGraphEdgeTransition::Downcast {
                to_type_position, ..
            } => {
                let to_name = to_type_position.type_name();
                let downcast = self.first_matching_indexed_edge(
                    &self.edge_index.downcast_edges,
                    node,
                    to_name,
                    override_conditions,
                );
                let fake_downcast = self.first_matching_indexed_edge(
                    &self.edge_index.fake_downcast_edges,
                    node,
                    to_name,
                    override_conditions,
                );
                Ok(match (downcast, fake_downcast) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) | (None, Some(a)) => Some(a),
                    (None, None) => None,
                })
            }
            _ => Ok(None),
        }
    }

    /// Given the possible runtime types at the head of the given edge, returns the possible runtime
    /// types after traversing the edge.
    // PORT_NOTE: Named `updateRuntimeTypes` in the JS codebase.
    pub(crate) fn advance_possible_runtime_types(
        &self,
        possible_runtime_types: &IndexSet<ObjectTypeDefinitionPosition>,
        edge: Option<EdgeIndex>,
    ) -> Result<IndexSet<ObjectTypeDefinitionPosition>, FederationError> {
        let Some(edge) = edge else {
            return Ok(possible_runtime_types.clone());
        };

        let edge_weight = self.edge_weight(edge)?;
        let (_, tail) = self.edge_endpoints(edge)?;
        let tail_weight = self.node_weight(tail)?;
        let QueryGraphNodeType::SchemaType(tail_type_pos) = &tail_weight.type_ else {
            return Err(FederationError::internal(
                "Unexpectedly encountered federation root node as tail node.",
            ));
        };
        match &edge_weight.transition {
            QueryGraphEdgeTransition::FieldCollection {
                source,
                field_definition_position,
                ..
            } => {
                if !matches!(
                    tail_type_pos,
                    OutputTypeDefinitionPosition::Object(_)
                        | OutputTypeDefinitionPosition::Interface(_)
                        | OutputTypeDefinitionPosition::Union(_)
                ) {
                    return Ok(IndexSet::default());
                }
                let schema = self.schema_by_source(source)?;
                let mut new_possible_runtime_types = IndexSet::default();
                for possible_runtime_type in possible_runtime_types {
                    let field_pos =
                        possible_runtime_type.field(field_definition_position.field_name().clone());
                    let Some(field) = field_pos.try_get(schema.schema()) else {
                        continue;
                    };
                    let field_type_pos: CompositeTypeDefinitionPosition =
                        schema.get_type(field.ty.inner_named_type())?.try_into()?;
                    new_possible_runtime_types
                        .extend(schema.possible_runtime_types(field_type_pos)?);
                }
                Ok(new_possible_runtime_types)
            }
            QueryGraphEdgeTransition::Downcast {
                source,
                to_type_position,
                ..
            } => Ok(self
                .schema_by_source(source)?
                .possible_runtime_types(to_type_position.clone())?
                .intersection(possible_runtime_types)
                .cloned()
                .collect()),
            QueryGraphEdgeTransition::KeyResolution => {
                let tail_type_pos: CompositeTypeDefinitionPosition =
                    tail_type_pos.clone().try_into()?;
                Ok(self
                    .schema_by_source(&tail_weight.source)?
                    .possible_runtime_types(tail_type_pos)?)
            }
            QueryGraphEdgeTransition::RootTypeResolution { .. } => {
                let OutputTypeDefinitionPosition::Object(tail_type_pos) = tail_type_pos.clone()
                else {
                    return Err(FederationError::internal(
                        "Unexpectedly encountered non-object root operation type.",
                    ));
                };
                Ok(IndexSet::from_iter([tail_type_pos]))
            }
            QueryGraphEdgeTransition::SubgraphEnteringTransition => {
                let OutputTypeDefinitionPosition::Object(tail_type_pos) = tail_type_pos.clone()
                else {
                    return Err(FederationError::internal(
                        "Unexpectedly encountered non-object root operation type.",
                    ));
                };
                Ok(IndexSet::from_iter([tail_type_pos]))
            }
            QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { .. } => {
                Ok(possible_runtime_types.clone())
            }
        }
    }

    /// Returns a selection set that can be used as a key for the given type, and that can be
    /// entirely resolved in the same subgraph. Returns None if such a key does not exist for the
    /// given type.
    pub(crate) fn get_locally_satisfiable_key(
        &self,
        node_index: NodeIndex,
    ) -> Result<Option<SelectionSet>, FederationError> {
        Ok(self
            .get_locally_satisfiable_key_arc(node_index)?
            .map(|key| (*key).clone()))
    }

    pub(crate) fn get_locally_satisfiable_key_arc(
        &self,
        node_index: NodeIndex,
    ) -> Result<Option<Arc<SelectionSet>>, FederationError> {
        let node = self.node_weight(node_index)?;
        let Some(composite_type_name) = node.type_.composite_type_name() else {
            return match &node.type_ {
                QueryGraphNodeType::SchemaType(ty) => {
                    CompositeTypeDefinitionPosition::try_from(ty.clone())?;
                    unreachable!()
                }
                QueryGraphNodeType::FederatedRootType(_) => {
                    Err(FederationError::internal(format!(
                        "get_locally_satisfiable_key must be called on a composite type, got {}",
                        node.type_
                    )))
                }
            };
        };
        if let Some(precomputed) = &self.locally_satisfiable_keys {
            let key = SourceTypeRef {
                source: &node.source,
                type_name: composite_type_name,
            };
            return Ok(precomputed.get(&key).cloned());
        }
        let type_name = node
            .type_
            .to_composite_type()
            .expect("composite type already checked");
        let schema = self.schema_by_source(&node.source)?;
        let Some(metadata) = schema.subgraph_metadata() else {
            return Err(FederationError::internal(format!(
                "Could not find subgraph metadata for source {}",
                node.source
            )));
        };
        let key_directive_definition = metadata
            .federation_spec_definition()
            .key_directive_definition(schema)?;

        let ty = type_name.get(schema.schema())?;

        Ok(ty
            .directives()
            .get_all(&key_directive_definition.name)
            // A key with `resolvable: false` cannot be used to re-enter the
            // subgraph through `_entities`.
            .filter_map(|key| {
                let args = metadata
                    .federation_spec_definition()
                    .key_directive_arguments(key)
                    .ok()?;
                args.resolvable.then_some(args.fields)
            })
            .map(|value| parse_field_set(schema, ty.name().clone(), value, true))
            .find_ok(|selection| {
                !metadata
                    .external_metadata()
                    .selects_any_external_field(selection)
            })?
            .map(Arc::new))
    }

    pub(crate) fn is_cross_subgraph_edge(&self, edge: EdgeIndex) -> Result<bool, FederationError> {
        let (head, tail) = self.edge_endpoints(edge)?;
        let head_weight = self.node_weight(head)?;
        let tail_weight = self.node_weight(tail)?;
        Ok(head_weight.source != tail_weight.source)
    }

    pub(crate) fn is_provides_edge(&self, edge: EdgeIndex) -> Result<bool, FederationError> {
        let edge_weight = self.edge_weight(edge)?;
        let QueryGraphEdgeTransition::FieldCollection {
            is_part_of_provides,
            ..
        } = &edge_weight.transition
        else {
            return Ok(false);
        };
        Ok(*is_part_of_provides)
    }

    pub(crate) fn has_an_implementation_with_provides(
        &self,
        source: &Arc<str>,
        interface_field_definition_position: InterfaceFieldDefinitionPosition,
    ) -> Result<bool, FederationError> {
        let schema = self.schema_by_source(source)?;
        let Some(metadata) = schema.subgraph_metadata() else {
            return Err(FederationError::internal(format!(
                "Interface should have come from a federation subgraph {source}"
            )));
        };

        let provides_directive_definition = metadata
            .federation_spec_definition()
            .provides_directive_definition(schema)?;

        Ok(schema
            .possible_runtime_types(interface_field_definition_position.parent().into())?
            .into_iter()
            .map(|object_type_definition_position| {
                let field_pos = object_type_definition_position
                    .field(interface_field_definition_position.field_name.clone());
                field_pos.get(schema.schema())
            })
            .ok_and_any(|field| field.directives.has(&provides_directive_definition.name))?)
    }

    pub(crate) fn subgraph_entering_transitions(
        &self,
        node: NodeIndex,
    ) -> impl Iterator<Item = EdgeReference<'_, QueryGraphEdge>> {
        Self::sorted_edges(self.out_edges_unsorted(node).filter(|edge_ref| {
            matches!(
                edge_ref.weight().transition,
                QueryGraphEdgeTransition::SubgraphEnteringTransition
            )
        }))
        .into_iter()
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::name;

    use super::*;
    use crate::Supergraph;
    use crate::operation::SelectionId;
    use crate::schema::position::InterfaceTypeDefinitionPosition;
    use crate::schema::position::ObjectFieldDefinitionPosition;

    fn make_inline_fragment(
        schema: &ValidFederationSchema,
        parent: CompositeTypeDefinitionPosition,
        type_condition: Option<CompositeTypeDefinitionPosition>,
    ) -> InlineFragment {
        InlineFragment {
            schema: schema.clone(),
            parent_type_position: parent,
            type_condition_position: type_condition,
            directives: Default::default(),
            selection_id: SelectionId::new(),
        }
    }

    fn linear_edge_for_field(
        qg: &QueryGraph,
        node: NodeIndex,
        field_name: &Name,
        override_conditions: &OverrideConditions,
    ) -> Option<EdgeIndex> {
        qg.out_edges(node).into_iter().find_map(|edge_ref| {
            let edge_weight = edge_ref.weight();
            let QueryGraphEdgeTransition::FieldCollection {
                field_definition_position,
                ..
            } = &edge_weight.transition
            else {
                return None;
            };
            if edge_weight.satisfies_override_conditions(override_conditions)
                && field_definition_position.field_name() == field_name
            {
                Some(edge_ref.id())
            } else {
                None
            }
        })
    }

    fn linear_edge_for_downcast(
        qg: &QueryGraph,
        node: NodeIndex,
        type_name: &Name,
    ) -> Option<EdgeIndex> {
        qg.out_edges(node).into_iter().find_map(|edge_ref| {
            let QueryGraphEdgeTransition::Downcast {
                to_type_position, ..
            } = &edge_ref.weight().transition
            else {
                return None;
            };
            (to_type_position.type_name() == type_name).then_some(edge_ref.id())
        })
    }

    #[test]
    fn edge_for_field_respects_progressive_override_conditions() {
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments
scalar join__FieldSet

enum join__Graph {
  A @join__graph(name: "A", url: "http://a")
  B @join__graph(name: "B", url: "http://b")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: A)
  @join__type(graph: B)
{
  item: Item @join__field(graph: A)
}

type Item
  @join__type(graph: A, key: "id")
  @join__type(graph: B, key: "id")
{
  id: ID!
  price: Int!
    @join__field(graph: B, override: "A", overrideLabel: "percent(50)")
    @join__field(graph: A, overrideLabel: "percent(50)")
}
"#;
        let supergraph = Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();

        let item_id = Field::from_position(
            &api_schema,
            ObjectFieldDefinitionPosition {
                type_name: name!("Item"),
                field_name: name!("id"),
            }
            .into(),
        );
        let item_price = Field::from_position(
            &api_schema,
            ObjectFieldDefinitionPosition {
                type_name: name!("Item"),
                field_name: name!("price"),
            }
            .into(),
        );
        let item_missing = Field::from_position(
            &api_schema,
            ObjectFieldDefinitionPosition {
                type_name: name!("Item"),
                field_name: name!("nonexistent"),
            }
            .into(),
        );

        // Federated query graph: A has price with condition=false, B has price with condition=true.
        let fed_qg =
            build_federated_query_graph(supergraph.schema.clone(), api_schema.clone(), None, None)
                .unwrap();
        let node_a = *fed_qg
            .types_to_nodes_by_source("A")
            .unwrap()
            .get(&name!("Item"))
            .unwrap()
            .first()
            .unwrap();
        let node_b = *fed_qg
            .types_to_nodes_by_source("B")
            .unwrap()
            .get(&name!("Item"))
            .unwrap()
            .first()
            .unwrap();

        let enabled =
            OverrideConditions::new(&fed_qg, &IndexSet::from_iter(["percent(50)".into()]));
        let disabled = OverrideConditions::new(&fed_qg, &IndexSet::default());
        let empty = OverrideConditions::default();

        assert!(fed_qg.edge_for_field(node_a, &item_id, &empty).is_some());
        assert!(fed_qg.edge_for_field(node_b, &item_id, &empty).is_some());
        assert_eq!(fed_qg.edge_for_field(node_a, &item_missing, &enabled), None);

        assert_eq!(fed_qg.edge_for_field(node_a, &item_price, &enabled), None);
        assert!(
            fed_qg
                .edge_for_field(node_b, &item_price, &enabled)
                .is_some()
        );
        assert!(
            fed_qg
                .edge_for_field(node_a, &item_price, &disabled)
                .is_some()
        );
        assert_eq!(fed_qg.edge_for_field(node_b, &item_price, &disabled), None);
        assert_eq!(fed_qg.edge_for_field(node_a, &item_price, &empty), None);
        assert_eq!(fed_qg.edge_for_field(node_b, &item_price, &empty), None);

        // Supergraph API query graph: single Item node has TWO edges for `price`
        // (condition=true and condition=false), exercising the `Multiple` overflow path.
        let api_qg =
            build_supergraph_api_query_graph(supergraph.schema.clone(), api_schema.clone())
                .unwrap();
        let api_item_node = *api_qg
            .nodes_for_type(&name!("Item"))
            .unwrap()
            .first()
            .unwrap();

        let edge_when_enabled = api_qg.edge_for_field(api_item_node, &item_price, &enabled);
        let edge_when_disabled = api_qg.edge_for_field(api_item_node, &item_price, &disabled);
        let edge_when_empty = api_qg.edge_for_field(api_item_node, &item_price, &empty);

        assert!(edge_when_enabled.is_some());
        assert!(edge_when_disabled.is_some());
        assert_ne!(edge_when_enabled, edge_when_disabled);
        assert_eq!(edge_when_empty, None);

        let true_weight = api_qg.edge_weight(edge_when_enabled.unwrap()).unwrap();
        let false_weight = api_qg.edge_weight(edge_when_disabled.unwrap()).unwrap();
        assert_eq!(
            true_weight.override_condition.as_deref(),
            Some(&OverrideCondition {
                label: "percent(50)".into(),
                condition: true,
            })
        );
        assert_eq!(
            false_weight.override_condition.as_deref(),
            Some(&OverrideCondition {
                label: "percent(50)".into(),
                condition: false,
            })
        );

        let trigger = QueryGraphEdgeTransition::FieldCollection {
            source: "supergraph".into(),
            field_definition_position: item_price.field_position.clone(),
            is_part_of_provides: false,
        };
        assert_eq!(
            api_qg
                .edge_for_transition_graph_path_trigger(api_item_node, &trigger, &enabled)
                .unwrap(),
            edge_when_enabled
        );
        assert_eq!(
            api_qg
                .edge_for_transition_graph_path_trigger(api_item_node, &trigger, &disabled)
                .unwrap(),
            edge_when_disabled
        );
        assert_eq!(
            api_qg
                .edge_for_transition_graph_path_trigger(api_item_node, &trigger, &empty)
                .unwrap(),
            None
        );
    }

    #[test]
    fn edge_for_inline_fragment_and_interface_object_lookups() {
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments
scalar join__FieldSet

enum join__Graph {
  MEDIA @join__graph(name: "media", url: "http://media")
  REVIEWS @join__graph(name: "reviews", url: "http://reviews")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: MEDIA)
  @join__type(graph: REVIEWS)
{
  media: Media @join__field(graph: MEDIA)
}

interface Media
  @join__type(graph: MEDIA, key: "id")
  @join__type(graph: REVIEWS, key: "id", isInterfaceObject: true)
{
  id: ID!
  title: String! @join__field(graph: MEDIA)
  rating: Int! @join__field(graph: REVIEWS)
}

type Book implements Media
  @join__implements(graph: MEDIA, interface: "Media")
  @join__type(graph: MEDIA, key: "id")
{
  id: ID!
  title: String!
  rating: Int! @join__field
  pages: Int!
}

type Movie implements Media
  @join__implements(graph: MEDIA, interface: "Media")
  @join__type(graph: MEDIA, key: "id")
{
  id: ID!
  title: String!
  rating: Int! @join__field
  duration: Int!
}
"#;
        let supergraph = Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();
        let qg =
            build_federated_query_graph(supergraph.schema.clone(), api_schema.clone(), None, None)
                .unwrap();

        let media_iface_node = *qg
            .types_to_nodes_by_source("media")
            .unwrap()
            .get(&name!("Media"))
            .unwrap()
            .first()
            .unwrap();
        let reviews_iface_obj_node = *qg
            .types_to_nodes_by_source("reviews")
            .unwrap()
            .get(&name!("Media"))
            .unwrap()
            .first()
            .unwrap();

        let media_pos: CompositeTypeDefinitionPosition = InterfaceTypeDefinitionPosition {
            type_name: name!("Media"),
        }
        .into();
        let book_pos: CompositeTypeDefinitionPosition = ObjectTypeDefinitionPosition {
            type_name: name!("Book"),
        }
        .into();
        let movie_pos: CompositeTypeDefinitionPosition = ObjectTypeDefinitionPosition {
            type_name: name!("Movie"),
        }
        .into();
        let unknown_pos: CompositeTypeDefinitionPosition = ObjectTypeDefinitionPosition {
            type_name: name!("Unknown"),
        }
        .into();

        // Interface field matches @interfaceObject's ObjectField edge despite differing parent kinds.
        let rating_field = Field::from_position(
            &api_schema,
            InterfaceFieldDefinitionPosition {
                type_name: name!("Media"),
                field_name: name!("rating"),
            }
            .into(),
        );
        let overrides = OverrideConditions::default();
        assert!(
            qg.edge_for_field(reviews_iface_obj_node, &rating_field, &overrides)
                .is_some()
        );
        assert_eq!(
            qg.edge_for_field(media_iface_node, &rating_field, &overrides),
            None
        );

        // Downcast edges on Media interface in `media` subgraph.
        let frag_book =
            make_inline_fragment(&api_schema, media_pos.clone(), Some(book_pos.clone()));
        let frag_movie =
            make_inline_fragment(&api_schema, media_pos.clone(), Some(movie_pos.clone()));
        let frag_untyped = make_inline_fragment(&api_schema, media_pos.clone(), None);
        let frag_unknown = make_inline_fragment(&api_schema, media_pos.clone(), Some(unknown_pos));

        let book_downcast = qg.edge_for_inline_fragment(media_iface_node, &frag_book);
        assert!(book_downcast.is_some());
        assert_eq!(
            book_downcast,
            linear_edge_for_downcast(&qg, media_iface_node, &name!("Book"))
        );
        assert!(
            qg.edge_for_inline_fragment(media_iface_node, &frag_movie)
                .is_some()
        );
        assert_eq!(
            qg.edge_for_inline_fragment(media_iface_node, &frag_untyped),
            None
        );
        assert_eq!(
            qg.edge_for_inline_fragment(media_iface_node, &frag_unknown),
            None
        );

        // On @interfaceObject node, `edge_for_inline_fragment` returns None (no real Downcast),
        // while `edge_for_interface_object_fake_downcast` finds the fake downcast self-edge.
        assert_eq!(
            qg.edge_for_inline_fragment(reviews_iface_obj_node, &frag_book),
            None
        );
        let fake_book_edge = qg
            .edge_for_interface_object_fake_downcast(reviews_iface_obj_node, &name!("Book"))
            .expect("expected fake downcast edge for Book");
        assert!(matches!(
            qg.edge_weight(fake_book_edge).unwrap().transition,
            QueryGraphEdgeTransition::InterfaceObjectFakeDownCast { ref to_type_name, .. }
                if to_type_name == &name!("Book")
        ));
        assert_eq!(
            qg.edge_for_interface_object_fake_downcast(media_iface_node, &name!("Book")),
            None
        );

        // `edge_for_transition_graph_path_trigger` matches both real Downcast and fake downcast.
        let downcast_trigger = QueryGraphEdgeTransition::Downcast {
            source: "supergraph".into(),
            from_type_position: media_pos,
            to_type_position: book_pos,
        };
        assert_eq!(
            qg.edge_for_transition_graph_path_trigger(
                media_iface_node,
                &downcast_trigger,
                &overrides
            )
            .unwrap(),
            book_downcast
        );
        assert_eq!(
            qg.edge_for_transition_graph_path_trigger(
                reviews_iface_obj_node,
                &downcast_trigger,
                &overrides
            )
            .unwrap(),
            Some(fake_book_edge)
        );

        // Non-element transitions error on non-terminal nodes and return Ok(None) on terminal nodes.
        assert!(
            qg.edge_for_transition_graph_path_trigger(
                media_iface_node,
                &QueryGraphEdgeTransition::KeyResolution,
                &overrides
            )
            .is_err()
        );
        let scalar_node = *qg
            .types_to_nodes_by_source("media")
            .unwrap()
            .get(&name!("String"))
            .unwrap()
            .first()
            .unwrap();
        assert!(qg.is_terminal(scalar_node));
        assert_eq!(
            qg.edge_for_transition_graph_path_trigger(
                scalar_node,
                &QueryGraphEdgeTransition::KeyResolution,
                &overrides
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn edge_index_matches_linear_out_edges_scan_with_provides() {
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments
scalar join__FieldSet

enum join__Graph {
  PRODUCTS @join__graph(name: "products", url: "http://products")
  REVIEWS @join__graph(name: "reviews", url: "http://reviews")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: PRODUCTS)
  @join__type(graph: REVIEWS)
{
  product: Product @join__field(graph: PRODUCTS)
  review: Review @join__field(graph: REVIEWS)
}

type Product
  @join__type(graph: PRODUCTS, key: "id")
  @join__type(graph: REVIEWS, key: "id")
{
  id: ID!
  name: String! @join__field(graph: PRODUCTS) @join__field(graph: REVIEWS, external: true)
  price: Int! @join__field(graph: PRODUCTS)
}

type Review
  @join__type(graph: REVIEWS, key: "id")
{
  id: ID!
  product: Product! @join__field(graph: REVIEWS, provides: "name")
}
"#;
        let supergraph = Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();
        let qg =
            build_federated_query_graph(supergraph.schema.clone(), api_schema.clone(), None, None)
                .unwrap();
        let overrides = OverrideConditions::default();

        let field_names = [
            name!("id"),
            name!("name"),
            name!("price"),
            name!("product"),
            name!("__typename"),
            name!("missing"),
        ];
        let mut saw_provides_node = false;

        for node in qg.graph.node_indices() {
            if qg.node_weight(node).unwrap().provide_id.is_some() {
                saw_provides_node = true;
            }
            for field_name in &field_names {
                let field = Field::from_position(
                    &api_schema,
                    ObjectFieldDefinitionPosition {
                        type_name: name!("Product"),
                        field_name: field_name.clone(),
                    }
                    .into(),
                );
                let indexed = qg.edge_for_field(node, &field, &overrides);
                let linear = linear_edge_for_field(&qg, node, field_name, &overrides);
                assert_eq!(
                    indexed, linear,
                    "mismatch for node {:?} field {}",
                    node, field_name
                );
            }
        }
        assert!(
            saw_provides_node,
            "expected at least one @provides copied node"
        );
    }

    #[test]
    fn node_type_composite_helpers_match_try_from() {
        use crate::schema::position::EnumTypeDefinitionPosition;
        use crate::schema::position::ScalarTypeDefinitionPosition;
        use crate::schema::position::UnionTypeDefinitionPosition;

        let cases = [
            (
                QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Object(
                    ObjectTypeDefinitionPosition {
                        type_name: name!("Product"),
                    },
                )),
                Some(name!("Product")),
                false,
            ),
            (
                QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Interface(
                    InterfaceTypeDefinitionPosition {
                        type_name: name!("Node"),
                    },
                )),
                Some(name!("Node")),
                true,
            ),
            (
                QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Union(
                    UnionTypeDefinitionPosition {
                        type_name: name!("SearchResult"),
                    },
                )),
                Some(name!("SearchResult")),
                true,
            ),
            (
                QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Scalar(
                    ScalarTypeDefinitionPosition {
                        type_name: name!("String"),
                    },
                )),
                None,
                false,
            ),
            (
                QueryGraphNodeType::SchemaType(OutputTypeDefinitionPosition::Enum(
                    EnumTypeDefinitionPosition {
                        type_name: name!("Status"),
                    },
                )),
                None,
                false,
            ),
            (
                QueryGraphNodeType::FederatedRootType(SchemaRootDefinitionKind::Query),
                None,
                false,
            ),
        ];

        for (ty, expected_name, expected_abstract) in cases {
            let expected_composite = CompositeTypeDefinitionPosition::try_from(ty.clone()).ok();
            assert_eq!(ty.to_composite_type(), expected_composite);
            assert_eq!(ty.composite_type_name(), expected_name.as_ref());
            assert_eq!(ty.is_abstract_type(), expected_abstract);
        }
    }

    #[test]
    fn preindexed_hop_edges_key_exits_and_locally_satisfiable_keys_match_linear() {
        let supergraph_sdl = r#"
schema
  @link(url: "https://specs.apollo.dev/link/v1.0")
  @link(url: "https://specs.apollo.dev/join/v0.4", for: EXECUTION)
{
  query: Query
}

directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION
directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE
directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
directive @join__graph(name: String!, url: String!) on ENUM_VALUE
directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

scalar join__DirectiveArguments
scalar join__FieldSet

enum join__Graph {
  PRODUCTS @join__graph(name: "products", url: "http://products")
  REVIEWS @join__graph(name: "reviews", url: "http://reviews")
  INVENTORY @join__graph(name: "inventory", url: "http://inventory")
}

scalar link__Import

enum link__Purpose {
  SECURITY
  EXECUTION
}

type Query
  @join__type(graph: PRODUCTS)
  @join__type(graph: REVIEWS)
  @join__type(graph: INVENTORY)
{
  product: Product @join__field(graph: PRODUCTS)
  review: Review @join__field(graph: REVIEWS)
  stock: Int @join__field(graph: INVENTORY)
  selfQuery: Query @join__field(graph: PRODUCTS)
}

type Product
  @join__type(graph: PRODUCTS, key: "id")
  @join__type(graph: REVIEWS, key: "id", resolvable: false)
  @join__type(graph: INVENTORY, key: "id")
{
  id: ID!
  name: String! @join__field(graph: PRODUCTS) @join__field(graph: REVIEWS, external: true)
  inStock: Boolean! @join__field(graph: INVENTORY)
}

type Review
  @join__type(graph: REVIEWS, key: "id")
{
  id: ID!
  product: Product! @join__field(graph: REVIEWS, provides: "name")
}
"#;
        let supergraph = Supergraph::new_with_router_specs(supergraph_sdl).unwrap();
        let api_schema = supergraph.to_api_schema(Default::default()).unwrap();
        let qg =
            build_federated_query_graph(supergraph.schema.clone(), api_schema, None, None).unwrap();

        let mut saw_hop_edges = false;
        let mut saw_key_exits = false;
        let mut saw_root_hop = false;

        for node in qg.graph.node_indices() {
            let mut expected_hops: Vec<EdgeIndex> = qg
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
            expected_hops.sort_unstable();
            assert_eq!(qg.hop_edges(node), expected_hops.as_slice());
            if !expected_hops.is_empty() {
                saw_hop_edges = true;
            }

            let mut expected_key_edges: Vec<_> = qg
                .out_edges_unsorted(node)
                .filter(|edge| {
                    matches!(
                        edge.weight().transition,
                        QueryGraphEdgeTransition::KeyResolution
                    )
                })
                .collect();
            expected_key_edges.sort_by_key(|edge| edge.id());
            let exits = qg.key_exits(node);
            assert_eq!(exits.len(), expected_key_edges.len());
            if expected_hops.len() > exits.len() {
                saw_root_hop = true;
            }
            if !exits.is_empty() {
                saw_key_exits = true;
            }
            for (exit, edge) in exits.iter().zip(expected_key_edges.iter()) {
                let target = edge.target();
                let source = &qg.node_weight(target).unwrap().source;
                let expected_subgraph = qg
                    .subgraph_schemas()
                    .get_index_of(source.as_ref())
                    .unwrap_or(qg.subgraph_schemas().len());
                assert_eq!(exit.target, target);
                assert_eq!(exit.subgraph, expected_subgraph);
                assert_eq!(exit.subgraph_name, *source);
                assert_eq!(exit.conditions, edge.weight().conditions);
            }

            let node_weight = qg.node_weight(node).unwrap();
            if node_weight.type_.composite_type_name().is_some() {
                let key = qg.get_locally_satisfiable_key_arc(node).unwrap();
                if node_weight.source.as_ref() == "reviews"
                    && node_weight.type_.composite_type_name() == Some(&name!("Product"))
                {
                    assert!(
                        key.is_none(),
                        "non-resolvable @key must not be locally satisfiable"
                    );
                } else if node_weight.type_.composite_type_name() == Some(&name!("Product")) {
                    assert_eq!(key.as_ref().map(|k| k.to_string()), Some("{ id }".into()));
                }
            } else {
                assert!(qg.get_locally_satisfiable_key_arc(node).is_err());
            }
        }

        assert!(saw_hop_edges);
        assert!(saw_key_exits);
        assert!(saw_root_hop);
    }
}
