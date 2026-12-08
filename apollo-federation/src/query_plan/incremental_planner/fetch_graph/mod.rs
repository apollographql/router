//! The fetch graph: fetch groups (nodes), dependencies (edges), and the
//! entity inputs riding those edges, built incrementally during BULB
//! search with checkpoint / undo-log rollback.

pub(crate) mod plan_builder;
pub(crate) mod selection_builder;
mod steps;

use std::collections::BTreeSet;
use std::hash::Hash;
use std::hash::Hasher;
use std::rc::Rc;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use hashbrown::Equivalent;
use indexmap::IndexMap;
use petgraph::Direction;
use petgraph::stable_graph::EdgeIndex;
use petgraph::stable_graph::NodeIndex;
use petgraph::stable_graph::StableDiGraph;
use petgraph::visit::EdgeRef;
use petgraph::visit::NodeIndexable;
use petgraph::visit::VisitMap;
use petgraph::visit::Visitable;
use selection_builder::FieldSignatures;
use selection_builder::SelectionBuilder;
use selection_builder::SelectionCheckpoint;
use selection_builder::SelectionEntry;
use shape::Shape;

use super::shared_path::SharedPath;
use crate::connectors::ConnectorPosition;
use crate::connectors::EntityResolver;
use crate::connectors::index::ConnectorIndex;
use crate::connectors::index::object_fields;
use crate::connectors::index::shape_provides;
use crate::error::FederationError;
use crate::operation::SelectionSet;
use crate::operation::TYPENAME_FIELD;
use crate::query_graph::graph_path::operation::OpGraphPathContext;
use crate::query_graph::graph_path::operation::OpPathElement;
use crate::query_plan::FetchDataKeyRenamer;
use crate::query_plan::FetchDataPathElement;
use crate::query_plan::QueryPlanCost;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;

pub(crate) const FETCH_COST: QueryPlanCost = 1000.0;
pub(crate) const PIPELINING_COST: QueryPlanCost = 100.0;

/// Cost multiplier for a fetch at the given pipeline depth: fetches that
/// wait on longer parent chains cost more.
pub(crate) fn pipelining_factor(depth: u32) -> QueryPlanCost {
    (1.0f64).max(depth as f64 * PIPELINING_COST)
}

#[derive(Clone, Debug)]
pub(crate) enum FetchGroupKind {
    /// Fetch against a subgraph's root operation type, merged at the
    /// response root.
    Root {
        /// The subgraph's root operation type the fetch selects from.
        root_type: CompositeTypeDefinitionPosition,
    },
    /// Entity fetch through `Query._entities`.
    Entity {
        /// Response path where this fetch's results merge into the
        /// overall response.
        merge_at: Vec<FetchDataPathElement>,
    },
    /// Fetch against a subgraph's root operation type whose results merge
    /// at a nested response path, e.g. a root-typed field reached mid-plan.
    RootHop {
        /// The subgraph's root operation type the fetch selects from.
        root_type: CompositeTypeDefinitionPosition,
        /// The root operation kind this hop resolves through. Carried per
        /// hop rather than taken from the surrounding operation: a hop
        /// through a subgraph's query root inside a mutation plan must
        /// still build (and label) a query operation.
        root_kind: SchemaRootDefinitionKind,
        /// Response path where this fetch's results merge into the
        /// overall response.
        merge_at: Vec<FetchDataPathElement>,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum InputContribution {
    /// @key fields the parent sends to enter the child; drives input
    /// rewrites on the key fetch.
    Key {
        /// Type of the entity in the parent subgraph the key fields are
        /// selected from.
        source_type_name: Name,
        /// The @key field selections the parent must provide.
        conditions: Arc<SelectionSet>,
        /// Destination type and subgraph, for building the input rewrites.
        rewrite_info: InputRewriteInfo,
        /// The @skip/@include the parent selects the key fields under. The
        /// representation is built under them too, so a fetch merged from
        /// differently gated branches reads only the keys the active branches
        /// selected.
        needed_under: OpGraphPathContext,
    },
    /// @requires condition fields riding an existing edge.
    Requires {
        /// Type of the entity in the parent subgraph the condition fields
        /// are selected from.
        source_type_name: Name,
        /// The @requires field selections the parent must provide.
        conditions: Arc<SelectionSet>,
        /// Alias to original-name pairs for condition fields aliased to
        /// avoid cross-fetch response path collisions; each generates an
        /// input KeyRenamer rewrite undoing the alias before the subgraph
        /// send.
        condition_alias_rewrites: Vec<(Name, Name)>,
        /// The @skip/@include the edge's key is selected under: the
        /// representation needs the condition fields only alongside it.
        needed_under: OpGraphPathContext,
    },
}

impl InputContribution {
    pub(crate) fn source_type_name(&self) -> &Name {
        match self {
            Self::Key {
                source_type_name, ..
            }
            | Self::Requires {
                source_type_name, ..
            } => source_type_name,
        }
    }

    pub(crate) fn conditions(&self) -> &Arc<SelectionSet> {
        match self {
            Self::Key { conditions, .. } | Self::Requires { conditions, .. } => conditions,
        }
    }

    pub(crate) fn needed_under(&self) -> Option<&OpGraphPathContext> {
        match self {
            Self::Key { needed_under, .. } | Self::Requires { needed_under, .. } => {
                Some(needed_under)
            }
        }
    }

    /// This input with only `conditions`, for the part of it one parent
    /// fetch selects. The rewrites stay, so every part can stand alone.
    pub(crate) fn with_conditions(&self, conditions: Arc<SelectionSet>) -> Self {
        let mut part = self.clone();
        match &mut part {
            Self::Key { conditions: c, .. } | Self::Requires { conditions: c, .. } => {
                *c = conditions;
            }
        }
        part
    }

    pub(crate) fn rewrite_info(&self) -> Option<&InputRewriteInfo> {
        match self {
            Self::Key { rewrite_info, .. } => Some(rewrite_info),
            Self::Requires { .. } => None,
        }
    }

    pub(crate) fn condition_alias_rewrites(&self) -> &[(Name, Name)] {
        match self {
            Self::Key { .. } => &[],
            Self::Requires {
                condition_alias_rewrites,
                ..
            } => condition_alias_rewrites,
        }
    }
}

#[derive(Clone, Debug)]
/// Where a key input lands, for computing @interfaceObject and renamed-type
/// input rewrites on the child fetch.
pub(crate) struct InputRewriteInfo {
    /// The entity type as the destination subgraph knows it.
    pub(crate) dest_type: CompositeTypeDefinitionPosition,
    /// Name of the subgraph the child fetch targets.
    pub(crate) dest_subgraph: Arc<str>,
}

/// Node weight in the FetchGraph.
#[derive(Clone, Debug)]
pub(crate) struct FetchNode {
    /// Name of the subgraph this fetch is sent to.
    pub(crate) subgraph: Arc<str>,
    /// Whether this is a root fetch, an entity (_entities) fetch, or a
    /// root-typed hop nested inside the response.
    pub(crate) kind: FetchGroupKind,
    /// Accumulates the subgraph operation's selection set, with undo support.
    pub(crate) selection_builder: SelectionBuilder,
    /// The @defer label this fetch belongs to; `None` for the primary
    /// (non-deferred) response. Fetch nodes with a defer_ref are partitioned
    /// into deferred blocks during plan generation.
    pub(crate) defer_ref: Option<String>,
    /// @fromContext rewrite paths that rename entity data keys to
    /// `$contextualArgument_N_M` variable names.
    pub(crate) context_rewrites: Vec<FetchDataKeyRenamer>,
    /// @fromContext variable definitions added to the subgraph operation.
    pub(crate) context_variables: Vec<(Name, Node<apollo_compiler::ast::Type>)>,
    /// When set, this fetch is backed by a connector rather than a GraphQL
    /// subgraph endpoint. Plan builder maps this to `FetchProtocol::Connector`.
    pub(crate) connector: Option<Arc<crate::connectors::Connector>>,
    /// Pipeline depth: longest incoming dependency chain. Maintained
    /// incrementally by FetchGraph to avoid per-call toposorts.
    pub(crate) pipeline_depth: u32,
}

impl FetchNode {
    pub(crate) fn new(subgraph: Arc<str>, kind: FetchGroupKind) -> Self {
        Self {
            subgraph,
            kind,
            selection_builder: SelectionBuilder::default(),
            defer_ref: None,
            context_rewrites: Vec::new(),
            context_variables: Vec::new(),
            connector: None,
            pipeline_depth: 0,
        }
    }

    fn with_defer(mut self, defer_ref: Option<String>) -> Self {
        self.defer_ref = defer_ref;
        self
    }

    fn with_connector(mut self, connector: Arc<crate::connectors::Connector>) -> Self {
        self.connector = Some(connector);
        self
    }

    /// Get the root type if this is a root fetch group.
    pub(crate) fn root_type(&self) -> Option<&CompositeTypeDefinitionPosition> {
        match &self.kind {
            FetchGroupKind::Root { root_type } | FetchGroupKind::RootHop { root_type, .. } => {
                Some(root_type)
            }
            FetchGroupKind::Entity { .. } => None,
        }
    }
}

/// Edge weight, directed parent->child; inputs describe what the parent
/// must send to the child.
#[derive(Clone, Debug)]
pub(crate) struct FetchEdgeWeight {
    /// The key and requires contributions the parent's response provides as
    /// entity representations for the child fetch. Empty for ordering-only
    /// edges.
    pub(crate) inputs: Vec<InputContribution>,
}

/// A single undoable mutation on the FetchGraph. Logged by mutating
/// methods and replayed in reverse by `rollback()`.
#[derive(Clone, Debug)]
enum FetchGraphOp {
    /// A node was added. Undo: remove_node (StableDiGraph keeps indices
    /// stable).
    AddNode { node_index: NodeIndex },
    /// A node claimed the reuse slot for its group key. Logged directly
    /// after the claiming node's AddNode, so LIFO undo releases the slot
    /// before removing the node. Undo: remove the entry.
    RegisterGroup { node_index: NodeIndex },
    /// An edge was added. Undo: remove_edge.
    AddEdge(EdgeIndex),
    /// An input was appended to an edge. Undo: pop last input.
    AppendEdgeInput(EdgeIndex),
    /// A node's pipeline depth was raised. Undo: restore previous depth and
    /// adjust running_cost.
    DepthChange {
        node_index: NodeIndex,
        old_depth: u32,
    },
    /// A selection was appended to a node. Undo: restore previous head pointer.
    ModifySelection {
        node_index: NodeIndex,
        prev_head: SelectionCheckpoint,
    },
    /// @fromContext rewrites/variables were appended to a node. Undo:
    /// truncate both vecs to their prior lengths.
    AddContext {
        node_index: NodeIndex,
        prev_rewrites: usize,
        prev_variables: usize,
    },
}

/// Reuse-slot key for a fetch group, derived from the node itself by
/// `group_key_ref`. Root groups are shared per (subgraph, defer_ref): a
/// deferred root fetch is a separate group from the primary root in the
/// same subgraph, and one search plans one root kind, so the kind is not
/// part of the key. Entity and root-hop groups are shared per (subgraph,
/// merge_at, defer_ref). One key type and one map keep registration,
/// undo, and lookup on a single mechanism for all three kinds.
#[derive(Clone, Debug, PartialEq, Eq)]
enum GroupKey {
    Root(Arc<str>, Option<String>),
    Entity(Arc<str>, Arc<[FetchDataPathElement]>, Option<String>),
    RootHop(
        Arc<str>,
        SchemaRootDefinitionKind,
        Arc<[FetchDataPathElement]>,
        Option<String>,
    ),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
enum GroupKeyRef<'a> {
    Root(&'a Arc<str>, Option<&'a str>),
    Entity(&'a Arc<str>, &'a [FetchDataPathElement], Option<&'a str>),
    RootHop(
        &'a Arc<str>,
        SchemaRootDefinitionKind,
        &'a [FetchDataPathElement],
        Option<&'a str>,
    ),
}

impl GroupKey {
    fn as_ref(&self) -> GroupKeyRef<'_> {
        match self {
            Self::Root(subgraph, defer_ref) => GroupKeyRef::Root(subgraph, defer_ref.as_deref()),
            Self::Entity(subgraph, merge_at, defer_ref) => {
                GroupKeyRef::Entity(subgraph, merge_at, defer_ref.as_deref())
            }
            Self::RootHop(subgraph, root_kind, merge_at, defer_ref) => {
                GroupKeyRef::RootHop(subgraph, *root_kind, merge_at, defer_ref.as_deref())
            }
        }
    }
}

impl Hash for GroupKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

impl Equivalent<GroupKey> for GroupKeyRef<'_> {
    fn equivalent(&self, key: &GroupKey) -> bool {
        *self == key.as_ref()
    }
}

impl From<&GroupKeyRef<'_>> for GroupKey {
    fn from(key: &GroupKeyRef<'_>) -> Self {
        match *key {
            GroupKeyRef::Root(subgraph, defer_ref) => {
                Self::Root(Arc::clone(subgraph), defer_ref.map(str::to_owned))
            }
            GroupKeyRef::Entity(subgraph, merge_at, defer_ref) => Self::Entity(
                Arc::clone(subgraph),
                Arc::from(merge_at),
                defer_ref.map(str::to_owned),
            ),
            GroupKeyRef::RootHop(subgraph, root_kind, merge_at, defer_ref) => Self::RootHop(
                Arc::clone(subgraph),
                root_kind,
                Arc::from(merge_at),
                defer_ref.map(str::to_owned),
            ),
        }
    }
}

/// Whether an entity-level connector `shape` returns everything a fetch
/// selection entry selects. As in routing, a connector whose output isn't an
/// object returns nothing of the entity. An intermediate shape the planner
/// can't inspect counts as not covering it.
fn shape_covers_entry(shape: &Shape, entry: &SelectionEntry) -> bool {
    if object_fields(shape).is_none() {
        return false;
    }
    let mut shape = shape.clone();
    for element in entry.path().iter() {
        let OpPathElement::Field(field) = element.as_ref() else {
            continue;
        };
        if *field.name() == TYPENAME_FIELD {
            return true;
        }
        let Some(child) =
            object_fields(&shape).and_then(|fields| fields.get(field.name().as_str()).cloned())
        else {
            return false;
        };
        shape = child;
    }
    entry.selections().is_none_or(|selections| {
        selections
            .selections
            .values()
            .all(|selection| shape_provides(&shape, selection))
    })
}

/// The reuse-slot key for a node. Connector-backed nodes have no key:
/// each connector resolution is its own fetch and must never claim or be
/// found in a reuse slot.
fn group_key_ref(node: &FetchNode) -> Option<GroupKeyRef<'_>> {
    if node.connector.is_some() {
        return None;
    }
    Some(match &node.kind {
        FetchGroupKind::Root { .. } => GroupKeyRef::Root(&node.subgraph, node.defer_ref.as_deref()),
        FetchGroupKind::Entity { merge_at } => {
            GroupKeyRef::Entity(&node.subgraph, merge_at, node.defer_ref.as_deref())
        }
        FetchGroupKind::RootHop {
            root_kind,
            merge_at,
            ..
        } => GroupKeyRef::RootHop(
            &node.subgraph,
            *root_kind,
            merge_at,
            node.defer_ref.as_deref(),
        ),
    })
}

/// Opaque undo checkpoint: the undo log length at a point in time.
#[derive(Clone, Debug)]
pub(crate) struct FetchGraphCheckpoint(usize);

/// Lightweight fetch graph for BULB search. Trial branches are applied,
/// scored, and undone on one instance via an append-only mutation log:
/// `checkpoint()` marks a log position, `rollback(cp)` reverses back to it.
#[derive(Clone, Debug)]
pub(crate) struct FetchGraph {
    graph: StableDiGraph<FetchNode, FetchEdgeWeight>,
    /// First-created group per reuse-slot key, so group reuse is a lookup
    /// instead of a node scan. The first node with a key owns the slot;
    /// LIFO undo releases it with that node.
    groups: hashbrown::HashMap<GroupKey, NodeIndex>,
    undo_log: Vec<FetchGraphOp>,
    /// Sum of FETCH_COST * pipelining_factor(depth) over all nodes,
    /// maintained incrementally as nodes and edges are added or rolled back.
    running_cost: QueryPlanCost,
    depths_valid: bool,
}

impl FetchGraph {
    pub(crate) fn new() -> Self {
        Self {
            graph: StableDiGraph::new(),
            groups: hashbrown::HashMap::new(),
            undo_log: Vec::new(),
            running_cost: 0.0,
            depths_valid: true,
        }
    }

    /// Current undo log position, for `rollback()`.
    pub(crate) fn checkpoint(&self) -> FetchGraphCheckpoint {
        FetchGraphCheckpoint(self.undo_log.len())
    }

    /// Undo all mutations back to the checkpoint, replaying log entries in
    /// reverse.
    pub(crate) fn rollback(&mut self, cp: FetchGraphCheckpoint) {
        debug_assert!(
            cp.0 <= self.undo_log.len(),
            "checkpoint is newer than the log; checkpoints must be restored in LIFO order",
        );
        while self.undo_log.len() > cp.0 {
            match self.undo_log.pop().unwrap() {
                FetchGraphOp::AddNode { node_index } => {
                    let depth = self.graph[node_index].pipeline_depth;
                    self.running_cost -= FETCH_COST * pipelining_factor(depth);
                    self.graph.remove_node(node_index);
                }
                FetchGraphOp::RegisterGroup { node_index } => {
                    if let Some(key) = group_key_ref(&self.graph[node_index]) {
                        let removed = self.groups.remove(&key);
                        debug_assert_eq!(
                            removed,
                            Some(node_index),
                            "RegisterGroup undo removed wrong or missing slot",
                        );
                    }
                }
                FetchGraphOp::AddEdge(idx) => {
                    self.graph.remove_edge(idx);
                }
                FetchGraphOp::AppendEdgeInput(idx) => {
                    self.graph[idx].inputs.pop();
                }
                FetchGraphOp::ModifySelection {
                    node_index,
                    prev_head,
                } => {
                    self.graph[node_index]
                        .selection_builder
                        .restore_head(prev_head);
                }
                FetchGraphOp::AddContext {
                    node_index,
                    prev_rewrites,
                    prev_variables,
                } => {
                    let fetch_node = &mut self.graph[node_index];
                    fetch_node.context_rewrites.truncate(prev_rewrites);
                    fetch_node.context_variables.truncate(prev_variables);
                }
                FetchGraphOp::DepthChange {
                    node_index,
                    old_depth,
                } => {
                    let node = &mut self.graph[node_index];
                    let cur_depth = node.pipeline_depth;
                    node.pipeline_depth = old_depth;
                    self.running_cost -= FETCH_COST * pipelining_factor(cur_depth);
                    self.running_cost += FETCH_COST * pipelining_factor(old_depth);
                }
            }
        }
    }

    /// Add a `FetchNode`, logging for rollback. The node claims its reuse
    /// slot if free; a duplicate for an occupied slot is added unregistered
    /// so the owner's registration survives the duplicate's rollback.
    fn insert_node(&mut self, mut node: FetchNode) -> NodeIndex {
        node.pipeline_depth = 0;
        self.running_cost += FETCH_COST * pipelining_factor(0);
        let id = self.graph.add_node(node);
        self.undo_log.push(FetchGraphOp::AddNode { node_index: id });
        if let Some(key_ref) = group_key_ref(&self.graph[id])
            && let hashbrown::hash_map::EntryRef::Vacant(slot) = self.groups.entry_ref(&key_ref)
        {
            slot.insert_with_key(GroupKey::from(&key_ref), id);
            self.undo_log
                .push(FetchGraphOp::RegisterGroup { node_index: id });
        }
        id
    }

    /// The registered group for a key, if any. Registrations are released
    /// in lock-step with node removal, so a live entry is a live node.
    fn registered_group(&self, key: GroupKeyRef<'_>) -> Option<NodeIndex> {
        let id = *self.groups.get(&key)?;
        debug_assert!(
            self.graph.contains_node(id),
            "groups slot points at a removed node; rollback cleanup is broken",
        );
        Some(id)
    }

    /// Get or create the root fetch group for a subgraph (no defer scope).
    pub(crate) fn get_or_create_root_group(
        &mut self,
        subgraph: &Arc<str>,
        root_type: CompositeTypeDefinitionPosition,
    ) -> NodeIndex {
        self.get_or_create_root_group_with_defer(subgraph, root_type, None)
    }

    /// Get or create the root fetch group for a (subgraph, defer_ref) pair.
    pub(crate) fn get_or_create_root_group_with_defer(
        &mut self,
        subgraph: &Arc<str>,
        root_type: CompositeTypeDefinitionPosition,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        if let Some(id) = self.registered_group(GroupKeyRef::Root(subgraph, defer_ref.as_deref())) {
            return id;
        }
        self.insert_node(
            FetchNode::new(subgraph.clone(), FetchGroupKind::Root { root_type })
                .with_defer(defer_ref),
        )
    }

    /// Create a new entity fetch group with an explicit defer scope.
    pub(crate) fn add_entity_group_with_defer(
        &mut self,
        subgraph: &Arc<str>,
        merge_at: Vec<FetchDataPathElement>,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        self.insert_node(
            FetchNode::new(subgraph.clone(), FetchGroupKind::Entity { merge_at })
                .with_defer(defer_ref),
        )
    }

    /// Test convenience: a new entity fetch group with no defer scope.
    /// Production callers thread the pending's defer_ref via
    /// add_entity_group_with_defer.
    #[cfg(test)]
    pub(crate) fn add_entity_group(
        &mut self,
        subgraph: &Arc<str>,
        merge_at: Vec<FetchDataPathElement>,
    ) -> NodeIndex {
        self.add_entity_group_with_defer(subgraph, merge_at, None)
    }

    pub(crate) fn add_root_hop_group(
        &mut self,
        subgraph: &Arc<str>,
        root_type: CompositeTypeDefinitionPosition,
        root_kind: SchemaRootDefinitionKind,
        merge_at: Vec<FetchDataPathElement>,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        self.insert_node(
            FetchNode::new(
                subgraph.clone(),
                FetchGroupKind::RootHop {
                    root_type,
                    root_kind,
                    merge_at,
                },
            )
            .with_defer(defer_ref),
        )
    }

    pub(crate) fn find_root_hop_group(
        &self,
        subgraph: &Arc<str>,
        root_kind: SchemaRootDefinitionKind,
        merge_at: &[FetchDataPathElement],
        defer_ref: Option<&str>,
    ) -> Option<NodeIndex> {
        self.registered_group(GroupKeyRef::RootHop(
            subgraph, root_kind, merge_at, defer_ref,
        ))
    }

    /// Get or create the root hop group for
    /// (subgraph, root_kind, merge_at, defer_ref).
    #[cfg(test)]
    pub(crate) fn get_or_create_root_hop_group(
        &mut self,
        subgraph: &Arc<str>,
        root_type: CompositeTypeDefinitionPosition,
        root_kind: SchemaRootDefinitionKind,
        merge_at: Vec<FetchDataPathElement>,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        if let Some(id) =
            self.find_root_hop_group(subgraph, root_kind, &merge_at, defer_ref.as_deref())
        {
            return id;
        }
        self.add_root_hop_group(subgraph, root_type, root_kind, merge_at, defer_ref)
    }

    /// Create a root fetch group backed by a connector.
    pub(crate) fn add_connector_root_group(
        &mut self,
        subgraph: &Arc<str>,
        root_type: CompositeTypeDefinitionPosition,
        connector: Arc<crate::connectors::Connector>,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        self.insert_node(
            FetchNode::new(subgraph.clone(), FetchGroupKind::Root { root_type })
                .with_defer(defer_ref)
                .with_connector(connector),
        )
    }

    /// Create an entity fetch group backed by a connector. Never reused —
    /// each connector entity resolution is its own node.
    pub(crate) fn add_connector_entity_group(
        &mut self,
        subgraph: &Arc<str>,
        merge_at: Vec<FetchDataPathElement>,
        connector: Arc<crate::connectors::Connector>,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        self.insert_node(
            FetchNode::new(subgraph.clone(), FetchGroupKind::Entity { merge_at })
                .with_defer(defer_ref)
                .with_connector(connector),
        )
    }

    pub(crate) fn find_entity_group(
        &self,
        subgraph: &Arc<str>,
        merge_at: &[FetchDataPathElement],
        defer_ref: Option<&str>,
    ) -> Option<NodeIndex> {
        self.registered_group(GroupKeyRef::Entity(subgraph, merge_at, defer_ref))
    }

    /// Get or create the entity fetch group for (subgraph, merge_at, defer_ref).
    #[cfg(test)]
    pub(crate) fn get_or_create_entity_group_with_defer(
        &mut self,
        subgraph: &Arc<str>,
        merge_at: Vec<FetchDataPathElement>,
        defer_ref: Option<String>,
    ) -> NodeIndex {
        if let Some(id) = self.find_entity_group(subgraph, &merge_at, defer_ref.as_deref()) {
            return id;
        }
        self.add_entity_group_with_defer(subgraph, merge_at, defer_ref)
    }

    /// Whether the entity fetch group for (subgraph, merge_at, defer_ref)
    /// exists.
    pub(crate) fn has_entity_group(
        &self,
        subgraph: &Arc<str>,
        merge_at: &[FetchDataPathElement],
        defer_ref: Option<&String>,
    ) -> bool {
        self.find_entity_group(subgraph, merge_at, defer_ref.map(String::as_str))
            .is_some()
    }

    /// Whether a directed edge from `parent` to `child` exists.
    pub(crate) fn has_edge(&self, parent: NodeIndex, child: NodeIndex) -> bool {
        self.find_edge(parent, child).is_some()
    }

    /// Find the edge index for a directed edge from `parent` to `child`.
    pub(crate) fn find_edge(&self, parent: NodeIndex, child: NodeIndex) -> Option<EdgeIndex> {
        self.graph.find_edge(parent, child)
    }

    /// Create a parent->child dependency edge with the given inputs. The
    /// only way to create edges.
    pub(crate) fn add_dependency(
        &mut self,
        parent: NodeIndex,
        child: NodeIndex,
        inputs: Vec<InputContribution>,
    ) -> EdgeIndex {
        // Everything downstream assumes acyclicity; is_reachable(x, x) is
        // true, so this also rejects self-loops.
        debug_assert!(
            !self.is_reachable(child, parent),
            "edge {:?} -> {:?} ({}) would create a cycle in the fetch graph",
            parent,
            child,
            self.graph[parent].subgraph,
        );
        // Callers reuse an existing edge rather than adding a parallel one;
        // inputs on a duplicate edge would be invisible to lookups that stop
        // at the first edge.
        debug_assert!(
            !self.has_edge(parent, child),
            "duplicate edge {:?} -> {:?} in the fetch graph",
            parent,
            child,
        );
        let id = self
            .graph
            .add_edge(parent, child, FetchEdgeWeight { inputs });
        self.undo_log.push(FetchGraphOp::AddEdge(id));
        let parent_depth = self.graph[parent].pipeline_depth;
        self.raise_depth(child, parent_depth + 1);
        id
    }

    /// Raise a node's pipeline depth to at least `min_depth`, propagating
    /// increases to all descendants via BFS. Each change is logged for
    /// rollback and adjusts running_cost.
    fn raise_depth(&mut self, node: NodeIndex, min_depth: u32) {
        if self.graph[node].pipeline_depth >= min_depth {
            return;
        }
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((node, min_depth));
        while let Some((n, new_depth)) = queue.pop_front() {
            let cur = &mut self.graph[n];
            if cur.pipeline_depth >= new_depth {
                continue;
            }
            let old_depth = cur.pipeline_depth;
            cur.pipeline_depth = new_depth;
            self.running_cost -= FETCH_COST * pipelining_factor(old_depth);
            self.running_cost += FETCH_COST * pipelining_factor(new_depth);
            self.undo_log.push(FetchGraphOp::DepthChange {
                node_index: n,
                old_depth,
            });
            for edge in self.graph.edges_directed(n, Direction::Outgoing) {
                queue.push_back((edge.target(), new_depth + 1));
            }
        }
    }

    /// Add an ordering-only dependency edge (no inputs) unless one exists.
    /// Errors if it would create a cycle; the caller must fail the branch.
    pub(crate) fn add_ordering_dependency(
        &mut self,
        parent: NodeIndex,
        child: NodeIndex,
    ) -> Result<(), FederationError> {
        if parent == child || self.has_edge(parent, child) {
            return Ok(());
        }
        if self.is_reachable(child, parent) {
            return Err(FederationError::internal(format!(
                "ordering dependency {:?} -> {:?} would create a cycle in the fetch graph",
                parent, child,
            )));
        }
        self.add_dependency(parent, child, vec![]);
        Ok(())
    }

    /// Whether the edge already carries a key input for `input`'s source
    /// type that covers it: one needed unconditionally, or under the same
    /// conditions. A key input needed under other conditions doesn't, since
    /// the representation reads each input only under its own.
    pub(crate) fn edge_has_key_input(&self, edge: EdgeIndex, input: &InputContribution) -> bool {
        let InputContribution::Key {
            source_type_name: source_type,
            needed_under: needed,
            ..
        } = input
        else {
            return false;
        };
        self.graph[edge].inputs.iter().any(|i| {
            matches!(i, InputContribution::Key { source_type_name, needed_under, .. }
                if source_type_name == source_type
                    && (needed_under.is_empty() || needed_under == needed))
        })
    }

    /// Iterator over all inputs arriving at `node` from parent fetch
    /// groups.
    pub(crate) fn incoming_inputs(
        &self,
        node: NodeIndex,
    ) -> impl Iterator<Item = &InputContribution> {
        self.graph
            .edges_directed(node, Direction::Incoming)
            .flat_map(|edge| edge.weight().inputs.iter())
    }

    /// Get a reference to an edge's weight.
    pub(crate) fn edge_weight_raw(&self, edge: EdgeIndex) -> &FetchEdgeWeight {
        &self.graph[edge]
    }

    /// The parent fetch of `edge`.
    pub(crate) fn edge_source(&self, edge: EdgeIndex) -> Option<NodeIndex> {
        self.graph.edge_endpoints(edge).map(|(source, _)| source)
    }

    /// Whether adding `new_rewrites` to `node`'s inputs would rename two
    /// different aliases to the same original field name.
    pub(crate) fn has_conflicting_condition_rewrites(
        &self,
        node: NodeIndex,
        new_rewrites: &[(Name, Name)],
    ) -> bool {
        for (alias, original) in new_rewrites {
            for input in self.incoming_inputs(node) {
                if input
                    .condition_alias_rewrites()
                    .iter()
                    .any(|(a, orig)| orig == original && a != alias)
                {
                    return true;
                }
            }
        }
        false
    }

    /// Clone an edge's key-hop inputs (those with `rewrite_info`), for
    /// splitting an entity group.
    pub(crate) fn clone_key_inputs(&self, edge: EdgeIndex) -> Vec<InputContribution> {
        self.graph[edge]
            .inputs
            .iter()
            .filter(|i| i.rewrite_info().is_some())
            .cloned()
            .collect()
    }

    /// Append an input to an existing edge (e.g. @requires conditions
    /// added to a key-hop edge).
    pub(crate) fn add_input_to_edge(&mut self, edge: EdgeIndex, input: InputContribution) {
        self.undo_log.push(FetchGraphOp::AppendEdgeInput(edge));
        self.graph[edge].inputs.push(input);
    }

    /// Add `input`, which `parent` selects for `child`'s representation, to
    /// the edge between them, adding the edge if there is none. Errors if the
    /// edge would create a cycle.
    pub(crate) fn add_input(
        &mut self,
        parent: NodeIndex,
        child: NodeIndex,
        input: InputContribution,
    ) -> Result<(), FederationError> {
        self.add_ordering_dependency(parent, child)?;
        let edge = self
            .find_edge(parent, child)
            .ok_or_else(|| FederationError::internal("input added across a missing edge"))?;
        self.add_input_to_edge(edge, input);
        Ok(())
    }

    /// Append a selection to a node's SelectionBuilder.
    pub(crate) fn append_selection(
        &mut self,
        node: NodeIndex,
        path: &SharedPath<Arc<OpPathElement>>,
        selections: Option<&Arc<SelectionSet>>,
    ) {
        let prev_head = self.graph[node].selection_builder.save_head();
        self.undo_log.push(FetchGraphOp::ModifySelection {
            node_index: node,
            prev_head,
        });
        self.graph[node].selection_builder.insert(path, selections);
    }

    /// Append a @fromContext rewrite and variable definition to a node,
    /// deduplicating by renamer identity / variable name.
    pub(crate) fn add_context(
        &mut self,
        node: NodeIndex,
        renamer: FetchDataKeyRenamer,
        context_id: Name,
        context_type: Node<apollo_compiler::ast::Type>,
    ) {
        let fetch_node = &mut self.graph[node];
        let prev_rewrites = fetch_node.context_rewrites.len();
        let prev_variables = fetch_node.context_variables.len();
        if !fetch_node.context_rewrites.contains(&renamer) {
            fetch_node.context_rewrites.push(renamer);
        }
        if !fetch_node
            .context_variables
            .iter()
            .any(|(n, _)| *n == context_id)
        {
            fetch_node
                .context_variables
                .push((context_id, context_type));
        }
        if fetch_node.context_rewrites.len() != prev_rewrites
            || fetch_node.context_variables.len() != prev_variables
        {
            self.undo_log.push(FetchGraphOp::AddContext {
                node_index: node,
                prev_rewrites,
                prev_variables,
            });
        }
    }

    /// Get a reference to the node weight.
    pub(crate) fn node(&self, node: NodeIndex) -> &FetchNode {
        &self.graph[node]
    }

    pub(crate) fn snapshot(&self) -> Self {
        self.clone()
    }

    /// The merge_at path for a node; empty for root groups.
    pub(crate) fn merge_at(&self, node: NodeIndex) -> &[FetchDataPathElement] {
        match &self.graph[node].kind {
            FetchGroupKind::Root { .. } => &[],
            FetchGroupKind::Entity { merge_at } | FetchGroupKind::RootHop { merge_at, .. } => {
                merge_at
            }
        }
    }

    pub(crate) fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    #[cfg(test)]
    pub(crate) fn node_indices(&self) -> impl Iterator<Item = NodeIndex> + '_ {
        self.graph.node_indices()
    }

    pub(crate) fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    /// Structural cost: FETCH_COST per group, scaled by pipeline depth.
    /// Maintained incrementally by insert_node, add_dependency, and rollback.
    pub(crate) fn cost(&self) -> QueryPlanCost {
        self.running_cost
    }

    /// Pipeline depth (longest parent chain) per node, indexed by node
    /// index. Errors on a cyclic graph.
    pub(crate) fn pipeline_depths(&self) -> Result<Vec<u32>, FederationError> {
        let order = petgraph::algo::toposort(&self.graph, None).map_err(|cycle| {
            let node = cycle.node_id();
            let subgraph = &self.graph[node].subgraph;
            FederationError::internal(format!(
                "cycle in FetchGraph at node {:?} ({})",
                node, subgraph,
            ))
        })?;
        let mut depth = vec![0u32; self.graph.node_bound()];
        for node in order {
            depth[node.index()] = self
                .graph
                .edges_directed(node, Direction::Incoming)
                .map(|e| depth[e.source().index()].saturating_add(1))
                .max()
                .unwrap_or(0);
        }
        Ok(depth)
    }

    /// Whether `to` is reachable from `from` via directed edges.
    pub(crate) fn is_reachable(&self, from: NodeIndex, to: NodeIndex) -> bool {
        #[cfg(test)]
        tests::REACHABILITY_CHECKS.with(|checks| checks.set(checks.get() + 1));

        if from == to {
            return true;
        }
        let depth_bounds = if self.depths_valid {
            let (Some(from_node), Some(to_node)) =
                (self.graph.node_weight(from), self.graph.node_weight(to))
            else {
                return false;
            };
            if from_node.pipeline_depth >= to_node.pipeline_depth {
                return false;
            }
            Some((from_node.pipeline_depth, to_node.pipeline_depth))
        } else {
            None
        };
        if self
            .graph
            .neighbors_directed(from, Direction::Outgoing)
            .next()
            .is_none()
            || self
                .graph
                .neighbors_directed(to, Direction::Incoming)
                .next()
                .is_none()
        {
            return false;
        }
        if let Some((from_depth, to_depth)) = depth_bounds
            && from_depth + 1 == to_depth
        {
            return self
                .graph
                .neighbors_directed(from, Direction::Outgoing)
                .any(|n| n == to);
        }

        let max_intermediate_depth = depth_bounds.map(|(_, to_depth)| to_depth);
        let mut visited = self.graph.visit_map();
        visited.visit(from);
        let mut stack = vec![from];
        while let Some(node) = stack.pop() {
            for next in self.graph.neighbors_directed(node, Direction::Outgoing) {
                if next == to {
                    return true;
                }
                if let Some(limit) = max_intermediate_depth
                    && self.graph[next].pipeline_depth >= limit
                {
                    continue;
                }
                if visited.visit(next) {
                    stack.push(next);
                }
            }
        }
        false
    }

    /// Move sibling connector entity fetches onto one connector when its
    /// output covers what each of them fetches, so `merge_sibling_entities`
    /// combines them into a single fetch. Routing picks a resolver per field,
    /// so with a superset connector (say `/products/{id}?include=reviews`)
    /// beside a narrower one, `{ name reviews }` would otherwise call both.
    /// Called once post-search, before `merge_sibling_entities`.
    ///
    /// Only entity-level resolvers (type-level and `entity: true`) for the
    /// same entity type, with the same key and the same parents, qualify: the
    /// representations each fetch receives must carry what the connector it
    /// moves to reads.
    ///
    /// The absorbing connector is picked only from connectors that already
    /// have a fetch in the group, and each group gets at most one. With A
    /// `{ id name }`, B `{ id reviews }` and C `{ id name reviews }`,
    /// `{ name reviews }` still calls A and B when routing picked those.
    pub(crate) fn absorb_covered_connector_fetches(&mut self, index: &ConnectorIndex) {
        type Siblings = (
            Arc<str>,
            Option<String>,
            Vec<FetchDataPathElement>,
            Vec<NodeIndex>,
            Name,
            String,
        );
        let mut groups: IndexMap<Siblings, Vec<(NodeIndex, Arc<crate::connectors::Connector>)>> =
            IndexMap::new();
        for node_idx in self.graph.node_indices() {
            let node = &self.graph[node_idx];
            let (FetchGroupKind::Entity { merge_at }, Some(connector)) =
                (&node.kind, &node.connector)
            else {
                continue;
            };
            if !matches!(
                connector.entity_resolver,
                Some(
                    EntityResolver::Explicit
                        | EntityResolver::TypeSingle
                        | EntityResolver::TypeBatch
                )
            ) {
                continue;
            }
            let Some(key) = index.key_conditions(&connector.id.coordinate()) else {
                continue;
            };
            let mut parents: Vec<NodeIndex> = self
                .graph
                .neighbors_directed(node_idx, Direction::Incoming)
                .collect();
            parents.sort();
            parents.dedup();
            // The key renders without its type (`Book` and `Movie` keys are
            // both `{ id }`) and `merge_at` is compared without its type
            // conditions, so the entity type keeps union and interface
            // members apart.
            let siblings = (
                node.subgraph.clone(),
                node.defer_ref.clone(),
                strip_merge_at_conditions(merge_at),
                parents,
                key.type_position.type_name().clone(),
                key.to_string(),
            );
            groups
                .entry(siblings)
                .or_default()
                .push((node_idx, connector.clone()));
        }

        for members in groups.into_values() {
            if members.len() < 2 {
                continue;
            }
            let covers = |connector: &crate::connectors::Connector, member: NodeIndex| {
                index
                    .output_shape(&connector.id.coordinate())
                    .is_some_and(|shape| {
                        self.graph[member]
                            .selection_builder
                            .entries()
                            .iter()
                            .all(|entry| shape_covers_entry(shape, entry))
                    })
            };
            // The connector covering the most members absorbs them; on a tie
            // the first one does.
            let mut best: Option<(Arc<crate::connectors::Connector>, Vec<NodeIndex>)> = None;
            for (_, connector) in &members {
                let covered: Vec<NodeIndex> = members
                    .iter()
                    .filter(|(member, _)| covers(connector, *member))
                    .map(|(member, _)| *member)
                    .collect();
                if best
                    .as_ref()
                    .is_none_or(|(_, best_covered)| covered.len() > best_covered.len())
                {
                    best = Some((connector.clone(), covered));
                }
            }
            let Some((absorber, covered)) = best else {
                continue;
            };
            if covered.len() < 2 {
                continue;
            }
            for member in covered {
                self.graph[member].connector = Some(absorber.clone());
            }
        }
    }

    /// Merge entity nodes sharing the same (subgraph, merge_at) into one
    /// node. Called once post-search on the winning candidate.
    ///
    /// Grouping ignores type conditions on merge_at elements: siblings
    /// differing only in concrete type are merged onto a path carrying the
    /// union of their conditions, when that union reaches no other path.
    /// Without this, deeply nested polymorphic queries fragment into one
    /// fetch per concrete-type combination.
    ///
    /// Transitively dependent nodes are NOT merged — that would create
    /// cycles (multi-hop @requires chains can revisit a subgraph at
    /// different stages).
    pub(crate) fn merge_sibling_entities(&mut self) {
        // Group by (subgraph, defer scope, condition-stripped merge_at).
        // Nodes from different defer scopes never merge: the survivor keeps
        // one defer_ref, which would move the other scope's data into the
        // wrong block. IndexMap for deterministic processing order: when
        // merged groups have edges to each other, order decides how
        // relocated edge inputs interleave, which is visible in the
        // serialized plan.
        #[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
        struct EntityGroupKey<'a> {
            subgraph: &'a str,
            defer_ref: Option<&'a str>,
            merge_at: StrippedMergeAt<'a>,
            connector: Option<(&'a str, &'a ConnectorPosition)>,
        }
        enum EntityGroup {
            Single(NodeIndex),
            Many(Vec<NodeIndex>),
        }

        let multi_groups: Vec<Vec<NodeIndex>> = {
            let mut groups: IndexMap<EntityGroupKey<'_>, EntityGroup, ahash::RandomState> =
                IndexMap::with_hasher(ahash::RandomState::new());
            for node_idx in self.graph.node_indices() {
                let node = &self.graph[node_idx];
                if let FetchGroupKind::Entity { merge_at } = &node.kind {
                    // Only nodes for the same connector merge; merging two
                    // connectors would send one's fields to the other's endpoint.
                    let key = EntityGroupKey {
                        subgraph: node.subgraph.as_ref(),
                        defer_ref: node.defer_ref.as_deref(),
                        merge_at: StrippedMergeAt(merge_at),
                        connector: node.connector.as_ref().map(|connector| {
                            (connector.id.subgraph_name.as_str(), &connector.id.directive)
                        }),
                    };
                    match groups.entry(key) {
                        indexmap::map::Entry::Vacant(entry) => {
                            entry.insert(EntityGroup::Single(node_idx));
                        }
                        indexmap::map::Entry::Occupied(mut entry) => match entry.get_mut() {
                            EntityGroup::Single(first) => {
                                let first = *first;
                                *entry.get_mut() = EntityGroup::Many(vec![first, node_idx]);
                            }
                            EntityGroup::Many(nodes) => nodes.push(node_idx),
                        },
                    }
                }
            }
            groups
                .into_values()
                .filter_map(|group| match group {
                    EntityGroup::Single(_) => None,
                    EntityGroup::Many(nodes) => Some(nodes),
                })
                .collect()
        };

        for group in multi_groups {
            // Partition into sets with no transitive dependency between members.
            let merge_sets = self.partition_by_reachability(&group);

            // The partition proved each set's members mutually unreachable, so
            // the pairwise re-check below is only needed once a merge has
            // changed the graph. Skipping it before then avoids a quadratic
            // number of reachability searches on large sets.
            let mut graph_changed = false;
            for set in merge_sets {
                if set.len() <= 1 {
                    continue;
                }
                for bucket in self.bucket_by_merge_compatibility(set) {
                    if !graph_changed {
                        if bucket.len() > 1 {
                            graph_changed |= self.merge_exact_union_groups(bucket);
                        }
                        continue;
                    }
                    // Earlier merges can connect members that were
                    // independent when the partition was computed, and
                    // merging two sets with paths into each other closes a
                    // cycle. Re-check pairwise reachability on the current
                    // graph and only merge members that are still mutually
                    // unreachable; the rest retry among themselves.
                    let mut remaining = bucket;
                    while remaining.len() > 1 {
                        let mut safe = vec![remaining[0]];
                        let mut rest = Vec::new();
                        for &member in &remaining[1..] {
                            if safe.iter().all(|&kept| {
                                !self.is_reachable(kept, member) && !self.is_reachable(member, kept)
                            }) {
                                safe.push(member);
                            } else {
                                rest.push(member);
                            }
                        }
                        graph_changed |= self.merge_exact_union_groups(safe);
                        remaining = rest;
                    }
                }
            }
        }
    }

    /// Bucket a merge set into merge-compatible subsets. Nodes are
    /// incompatible when their selections assign different field signatures
    /// to the same response path (e.g. `value` vs `value(scale: 100)`) or
    /// when their input conditions disagree for the same source type — the
    /// merged entity representation cannot satisfy both branches. A source
    /// type reached from different paths needs identical selections, so no
    /// entity gets another branch's fields.
    fn bucket_by_merge_compatibility(&self, mergeable: Vec<NodeIndex>) -> Vec<Vec<NodeIndex>> {
        struct SourceTypeEntry<'a> {
            conditions: ConditionSet<'a>,
            merge: SourceTypeMerge<'a>,
        }
        struct Bucket<'a> {
            signatures: Rc<FieldSignatures<'a>>,
            by_source_type: hashbrown::HashMap<&'a Name, SourceTypeEntry<'a>>,
            parents: Option<Vec<NodeIndex>>,
            has_dependents: bool,
            nodes: Vec<NodeIndex>,
        }
        let mut buckets: Vec<Bucket<'_>> = Vec::new();
        let mut by_parents: hashbrown::HashMap<Vec<NodeIndex>, Vec<usize>> = Default::default();
        let mut terminal_buckets: hashbrown::HashSet<usize> = Default::default();
        let mut unmergeable: Vec<Vec<NodeIndex>> = Vec::new();
        for n in mergeable {
            // A conflicted builder (None) must stay alone; treating it as an
            // empty signature map would make it vacuously compatible with
            // every bucket.
            let (Some(signatures), Some(input_conditions)) = (
                self.graph[n].selection_builder.field_signatures(),
                self.input_condition_fingerprints(n),
            ) else {
                unmergeable.push(vec![n]);
                continue;
            };
            let FetchGroupKind::Entity { merge_at } = &self.graph[n].kind else {
                continue;
            };
            let merge_at = merge_at.as_slice();
            let mut parents: Vec<_> = self
                .graph
                .neighbors_directed(n, Direction::Incoming)
                .collect();
            parents.sort_unstable();
            parents.dedup();
            let has_dependents = self
                .graph
                .neighbors_directed(n, Direction::Outgoing)
                .next()
                .is_some();
            let compatible = by_parents
                .get(&parents)
                .into_iter()
                .flatten()
                .copied()
                .chain(
                    (!has_dependents)
                        .then_some(&terminal_buckets)
                        .into_iter()
                        .flatten()
                        .copied(),
                )
                .filter(|&index| {
                    let bucket = &buckets[index];
                    (!(has_dependents || bucket.has_dependents)
                        || bucket.parents.as_ref() == Some(&parents))
                        && input_conditions.all(|ty, conditions| {
                            bucket.by_source_type.get(ty).is_none_or(|taken| {
                                taken.conditions == *conditions
                                    && taken.merge.admits(merge_at, &signatures)
                            })
                        })
                        && signatures.is_compatible_with(&bucket.signatures)
                })
                .min();
            match compatible {
                Some(index) => {
                    if has_dependents {
                        terminal_buckets.remove(&index);
                    }
                    let bucket = &mut buckets[index];
                    let signatures = Rc::new(signatures);
                    input_conditions.for_each_into(|ty, conditions| {
                        match bucket.by_source_type.entry(ty) {
                            hashbrown::hash_map::Entry::Occupied(mut occupied) => {
                                occupied.get_mut().merge.absorb(merge_at, &signatures);
                            }
                            hashbrown::hash_map::Entry::Vacant(vacant) => {
                                vacant.insert(SourceTypeEntry {
                                    conditions,
                                    merge: SourceTypeMerge::new(merge_at, Rc::clone(&signatures)),
                                });
                            }
                        }
                    });
                    merge_rc_signatures(&mut bucket.signatures, &signatures);
                    if bucket.parents.as_ref() != Some(&parents) {
                        bucket.parents = None;
                    }
                    bucket.has_dependents |= has_dependents;
                    bucket.nodes.push(n);
                }
                None => {
                    let signatures = Rc::new(signatures);
                    let mut by_source_type =
                        hashbrown::HashMap::with_capacity(input_conditions.len());
                    input_conditions.for_each_into(|ty, conditions| {
                        by_source_type.insert(
                            ty,
                            SourceTypeEntry {
                                conditions,
                                merge: SourceTypeMerge::new(merge_at, Rc::clone(&signatures)),
                            },
                        );
                    });
                    let index = buckets.len();
                    by_parents.entry(parents.clone()).or_default().push(index);
                    if !has_dependents {
                        terminal_buckets.insert(index);
                    }
                    buckets.push(Bucket {
                        signatures,
                        by_source_type,
                        parents: Some(parents),
                        has_dependents,
                        nodes: vec![n],
                    });
                }
            }
        }
        buckets
            .into_iter()
            .map(|bucket| bucket.nodes)
            .chain(unmergeable)
            .collect()
    }

    /// Condition selections this node's entity representation receives per
    /// source type, unioned across incoming edges since one input can be split
    /// between parents, with a zero-copy `Arc::ptr_eq` fast path for the
    /// common single-input case. Two nodes disagreeing here would union into a
    /// per-type representation neither branch's runtime objects satisfy. None
    /// if the selections can't be unioned.
    fn input_condition_fingerprints(&self, node: NodeIndex) -> Option<InputConditions<'_>> {
        let mut fingerprints = InputConditions::Empty;
        for input in self.incoming_inputs(node) {
            fingerprints
                .insert(input.source_type_name(), input.conditions())
                .ok()?;
        }
        Some(fingerprints)
    }

    /// Merge each exact union group of mutually unreachable `nodes`. Returns
    /// whether anything merged.
    fn merge_exact_union_groups(&mut self, nodes: Vec<NodeIndex>) -> bool {
        let mut merged = false;
        for group in self.exact_union_groups(nodes) {
            if group.len() > 1 {
                self.union_merge_at_conditions(&group);
                self.merge_nodes_into(group[0], &group[1..]);
                merged = true;
            }
        }
        merged
    }

    /// Split mergeable nodes into groups whose merge paths union exactly:
    /// the whole set when its paths cover every combination of their
    /// conditions, else groups differing at one path element.
    fn exact_union_groups(&self, nodes: Vec<NodeIndex>) -> Vec<Vec<NodeIndex>> {
        let paths: Vec<&[FetchDataPathElement]> = nodes.iter().map(|&n| self.merge_at(n)).collect();
        if covers_every_combination(&paths) {
            return vec![nodes];
        }
        let mut groups: Vec<(&[FetchDataPathElement], Option<usize>, Vec<NodeIndex>)> = Vec::new();
        for (&n, &path) in nodes.iter().zip(&paths) {
            let fits =
                groups.iter_mut().find_map(
                    |(base, position, group)| match PathDifference::between(base, path) {
                        PathDifference::None => Some((position, group, None)),
                        PathDifference::At(i) if position.is_none_or(|taken| taken == i) => {
                            Some((position, group, Some(i)))
                        }
                        _ => None,
                    },
                );
            match fits {
                Some((position, group, differing)) => {
                    *position = position.or(differing);
                    group.push(n);
                }
                None => groups.push((path, None, vec![n])),
            }
        }
        groups.into_iter().map(|(_, _, group)| group).collect()
    }

    /// Rewrite the bucket's merge_at paths to the union of the members' type
    /// conditions when they differ. Dropping them would also reach entities
    /// under union members no sibling selected.
    fn union_merge_at_conditions(&mut self, bucket: &[NodeIndex]) {
        let Some((&first, rest)) = bucket.split_first() else {
            return;
        };
        let FetchGroupKind::Entity { merge_at } = &self.graph[first].kind else {
            return;
        };
        if rest.iter().all(|&n| {
            matches!(&self.graph[n].kind, FetchGroupKind::Entity { merge_at: other } if other == merge_at)
        }) {
            return;
        }
        let paths: Vec<&[FetchDataPathElement]> = bucket
            .iter()
            .filter_map(|&n| match &self.graph[n].kind {
                FetchGroupKind::Entity { merge_at } => Some(merge_at.as_slice()),
                _ => None,
            })
            .collect();
        let unioned = union_conditions(&paths);
        if let FetchGroupKind::Entity { merge_at } = &mut self.graph[first].kind {
            *merge_at = unioned;
        }
    }

    /// Partition a group into sets where no member is transitively
    /// reachable from another member of the same set.
    ///
    /// The common case (type-explosion siblings, no inter-dependencies) is
    /// handled by cheap depth/leaf fast paths; per-member DFS reusing a single
    /// visit map is the fallback.
    fn partition_by_reachability(&self, group: &[NodeIndex]) -> Vec<Vec<NodeIndex>> {
        if group.is_empty() {
            return Vec::new();
        }
        if group.len() == 1 {
            return vec![group.to_vec()];
        }

        let max_target_depth = if self.depths_valid {
            let mut min_depth = u32::MAX;
            let mut max_depth = 0u32;
            for &node in group {
                let depth = self.graph[node].pipeline_depth;
                min_depth = min_depth.min(depth);
                max_depth = max_depth.max(depth);
            }
            if min_depth == max_depth {
                return vec![group.to_vec()];
            }
            Some(max_depth)
        } else {
            None
        };

        let can_reach_peer = |node: NodeIndex| {
            max_target_depth.is_none_or(|max_depth| self.graph[node].pipeline_depth < max_depth)
                && self
                    .graph
                    .neighbors_directed(node, Direction::Outgoing)
                    .next()
                    .is_some()
        };
        if !group.iter().copied().any(can_reach_peer) {
            return vec![group.to_vec()];
        }

        // General case: DFS from each member that can reach a group peer.
        let member_index: hashbrown::HashMap<NodeIndex, usize> =
            group.iter().enumerate().map(|(i, &n)| (n, i)).collect();

        let mut reachable_from: Vec<ReachedPeers> = Vec::with_capacity(group.len());
        let mut visited = self.graph.visit_map();
        let mut visit_dirty = false;
        let mut stack: Vec<NodeIndex> = Vec::new();
        let mut any_reached = false;

        for (src_idx, &node) in group.iter().enumerate() {
            if !can_reach_peer(node) {
                reachable_from.push(ReachedPeers::Empty);
                continue;
            }
            if visit_dirty {
                self.graph.reset_map(&mut visited);
            }
            visit_dirty = true;
            visited.visit(node);
            stack.clear();
            stack.push(node);

            let mut reached = ReachedPeers::Empty;
            while let Some(current) = stack.pop() {
                for next in self.graph.neighbors_directed(current, Direction::Outgoing) {
                    if let Some(max_depth) = max_target_depth
                        && self.graph[next].pipeline_depth > max_depth
                    {
                        continue;
                    }
                    if !visited.visit(next) {
                        continue;
                    }
                    if let Some(&idx) = member_index.get(&next)
                        && idx != src_idx
                    {
                        reached.insert(idx);
                        any_reached = true;
                    }
                    if max_target_depth
                        .is_none_or(|max_depth| self.graph[next].pipeline_depth < max_depth)
                    {
                        stack.push(next);
                    }
                }
            }
            reachable_from.push(reached);
        }

        if !any_reached {
            return vec![group.to_vec()];
        }

        let mut sets: Vec<Vec<usize>> = Vec::new();
        'outer: for i in 0..group.len() {
            for set in &mut sets {
                let conflict = set
                    .iter()
                    .any(|&j| reachable_from[i].contains(j) || reachable_from[j].contains(i));
                if !conflict {
                    set.push(i);
                    continue 'outer;
                }
            }
            sets.push(vec![i]);
        }

        sets.into_iter()
            .map(|set| set.into_iter().map(|i| group[i]).collect())
            .collect()
    }

    /// Merge nodes into a survivor, relocating edges and absorbing selections.
    fn merge_nodes_into(&mut self, survivor: NodeIndex, to_merge: &[NodeIndex]) {
        // Merging runs once, post-search, so removals and edge relocations
        // bypass the undo log.
        if to_merge.is_empty() {
            return;
        }
        self.depths_valid = false;

        let mut incoming_to_survivor: hashbrown::HashMap<NodeIndex, EdgeIndex> = self
            .graph
            .edges_directed(survivor, Direction::Incoming)
            .map(|e| (e.source(), e.id()))
            .collect();
        let mut outgoing_from_survivor: hashbrown::HashMap<NodeIndex, EdgeIndex> = self
            .graph
            .edges_directed(survivor, Direction::Outgoing)
            .map(|e| (e.target(), e.id()))
            .collect();
        let mut incoming_buf: Vec<(EdgeIndex, NodeIndex)> = Vec::new();
        let mut outgoing_buf: Vec<(EdgeIndex, NodeIndex)> = Vec::new();

        for &merged in to_merge {
            debug_assert_ne!(merged, survivor);
            // Absorb selections from the merged node.
            let merged_builder = std::mem::take(&mut self.graph[merged].selection_builder);
            self.graph[survivor]
                .selection_builder
                .merge_from(merged_builder);

            // Relocate incoming edges.
            incoming_buf.clear();
            incoming_buf.extend(
                self.graph
                    .edges_directed(merged, Direction::Incoming)
                    .map(|e| (e.id(), e.source())),
            );
            for &(edge_id, parent) in &incoming_buf {
                if parent == survivor {
                    continue;
                }
                let mut inputs = std::mem::take(&mut self.graph[edge_id].inputs);
                match incoming_to_survivor.entry(parent) {
                    hashbrown::hash_map::Entry::Occupied(entry) => {
                        if !inputs.is_empty() {
                            let target_inputs = &mut self.graph[*entry.get()].inputs;
                            if target_inputs.is_empty() {
                                *target_inputs = inputs;
                            } else {
                                target_inputs.append(&mut inputs);
                            }
                        }
                    }
                    hashbrown::hash_map::Entry::Vacant(entry) => {
                        let edge =
                            self.graph
                                .add_edge(parent, survivor, FetchEdgeWeight { inputs });
                        entry.insert(edge);
                    }
                }
            }

            // Relocate outgoing edges.
            outgoing_buf.clear();
            outgoing_buf.extend(
                self.graph
                    .edges_directed(merged, Direction::Outgoing)
                    .map(|e| (e.id(), e.target())),
            );
            for &(edge_id, child) in &outgoing_buf {
                if child == survivor {
                    continue;
                }
                let mut inputs = std::mem::take(&mut self.graph[edge_id].inputs);
                match outgoing_from_survivor.entry(child) {
                    hashbrown::hash_map::Entry::Occupied(entry) => {
                        if !inputs.is_empty() {
                            let target_inputs = &mut self.graph[*entry.get()].inputs;
                            if target_inputs.is_empty() {
                                *target_inputs = inputs;
                            } else {
                                target_inputs.append(&mut inputs);
                            }
                        }
                    }
                    hashbrown::hash_map::Entry::Vacant(entry) => {
                        let edge = self
                            .graph
                            .add_edge(survivor, child, FetchEdgeWeight { inputs });
                        entry.insert(edge);
                    }
                }
            }
        }

        for &merged in to_merge.iter().rev() {
            self.graph.remove_node(merged);
        }
    }
}

#[inline]
fn conditions_eq(a: &Arc<SelectionSet>, b: &Arc<SelectionSet>) -> bool {
    Arc::ptr_eq(a, b) || Arc::ptr_eq(&a.selections, &b.selections) || **a == **b
}

enum ConditionSet<'a> {
    Borrowed(&'a Arc<SelectionSet>),
    Merged(SelectionSet),
}

impl<'a> ConditionSet<'a> {
    #[inline]
    fn new(cond: &'a Arc<SelectionSet>) -> Self {
        Self::Borrowed(cond)
    }

    fn insert(&mut self, cond: &'a Arc<SelectionSet>) -> Result<(), FederationError> {
        match self {
            Self::Borrowed(existing) => {
                if !conditions_eq(existing, cond) {
                    let mut merged = (***existing).clone();
                    merged.add_selection_set(cond)?;
                    *self = Self::Merged(merged);
                }
            }
            Self::Merged(merged) => {
                merged.add_selection_set(cond)?;
            }
        }
        Ok(())
    }

    #[inline]
    fn as_selection_set(&self) -> &SelectionSet {
        match self {
            Self::Borrowed(cond) => cond.as_ref(),
            Self::Merged(merged) => merged,
        }
    }
}

impl PartialEq for ConditionSet<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Borrowed(a), Self::Borrowed(b)) => conditions_eq(a, b),
            _ => self.as_selection_set() == other.as_selection_set(),
        }
    }
}

impl Eq for ConditionSet<'_> {}

enum InputConditions<'a> {
    Empty,
    One(&'a Name, ConditionSet<'a>),
    Many(hashbrown::HashMap<&'a Name, ConditionSet<'a>>),
}

impl<'a> InputConditions<'a> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_, _) => 1,
            Self::Many(map) => map.len(),
        }
    }

    fn insert(&mut self, ty: &'a Name, cond: &'a Arc<SelectionSet>) -> Result<(), FederationError> {
        match self {
            Self::Empty => *self = Self::One(ty, ConditionSet::new(cond)),
            Self::One(existing_ty, existing_conds) => {
                if *existing_ty == ty {
                    existing_conds.insert(cond)?;
                } else {
                    let Self::One(prev_ty, prev_conds) = std::mem::replace(self, Self::Empty)
                    else {
                        unreachable!()
                    };
                    let mut map = hashbrown::HashMap::with_capacity(2);
                    map.insert(prev_ty, prev_conds);
                    map.insert(ty, ConditionSet::new(cond));
                    *self = Self::Many(map);
                }
            }
            Self::Many(map) => match map.entry(ty) {
                hashbrown::hash_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().insert(cond)?;
                }
                hashbrown::hash_map::Entry::Vacant(entry) => {
                    entry.insert(ConditionSet::new(cond));
                }
            },
        }
        Ok(())
    }

    fn all(&self, mut f: impl FnMut(&'a Name, &ConditionSet<'a>) -> bool) -> bool {
        match self {
            Self::Empty => true,
            Self::One(ty, conds) => f(ty, conds),
            Self::Many(map) => map.iter().all(|(&ty, conds)| f(ty, conds)),
        }
    }

    fn for_each_into(self, mut f: impl FnMut(&'a Name, ConditionSet<'a>)) {
        match self {
            Self::Empty => {}
            Self::One(ty, conds) => f(ty, conds),
            Self::Many(map) => {
                for (ty, conds) in map {
                    f(ty, conds);
                }
            }
        }
    }
}

fn merge_rc_signatures<'a>(target: &mut Rc<FieldSignatures<'a>>, other: &Rc<FieldSignatures<'a>>) {
    if Rc::ptr_eq(target, other) || other.is_empty() {
        return;
    }
    if target.is_empty() {
        *target = Rc::clone(other);
        return;
    }
    if Rc::strong_count(target) > 1 && target.contains_all(other) {
        return;
    }
    Rc::make_mut(target).merge_from(other);
}

/// One source type's merged fetches within a bucket.
struct SourceTypeMerge<'a> {
    /// The single merge path seen for this type, `None` once it spans several.
    merge_at: Option<&'a [FetchDataPathElement]>,
    signatures: Rc<FieldSignatures<'a>>,
}

impl<'a> SourceTypeMerge<'a> {
    fn new(merge_at: &'a [FetchDataPathElement], signatures: Rc<FieldSignatures<'a>>) -> Self {
        Self {
            merge_at: Some(merge_at),
            signatures,
        }
    }

    /// Entities reached from different paths may share a fetch only when
    /// every path selects the same fields on them.
    fn admits(
        &self,
        merge_at: &'a [FetchDataPathElement],
        signatures: &FieldSignatures<'a>,
    ) -> bool {
        self.merge_at == Some(merge_at) || *self.signatures == *signatures
    }

    fn absorb(
        &mut self,
        merge_at: &'a [FetchDataPathElement],
        signatures: &Rc<FieldSignatures<'a>>,
    ) {
        if self.merge_at != Some(merge_at) {
            self.merge_at = None;
            debug_assert_eq!(*self.signatures, **signatures);
            return;
        }
        merge_rc_signatures(&mut self.signatures, signatures);
    }
}

/// Which elements' conditions differ between two merge paths of the same
/// condition-stripped shape.
enum PathDifference {
    None,
    At(usize),
    Several,
}

impl PathDifference {
    fn between(a: &[FetchDataPathElement], b: &[FetchDataPathElement]) -> Self {
        let mut differing = a.iter().zip(b).enumerate().filter(|(_, (x, y))| x != y);
        match (differing.next(), differing.next()) {
            (None, _) => Self::None,
            (Some((i, _)), None) => Self::At(i),
            (Some(_), Some(_)) => Self::Several,
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct StrippedMergeAt<'a>(&'a [FetchDataPathElement]);

impl PartialEq for StrippedMergeAt<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        if self.0.len() != other.0.len() {
            return false;
        }
        self.0.iter().zip(other.0).all(|(a, b)| match (a, b) {
            (FetchDataPathElement::Key(ka, _), FetchDataPathElement::Key(kb, _)) => ka == kb,
            (FetchDataPathElement::AnyIndex(_), FetchDataPathElement::AnyIndex(_)) => true,
            (
                FetchDataPathElement::TypenameEquals(ta),
                FetchDataPathElement::TypenameEquals(tb),
            ) => ta == tb,
            (FetchDataPathElement::Parent, FetchDataPathElement::Parent) => true,
            _ => false,
        })
    }
}

impl Eq for StrippedMergeAt<'_> {}

impl Hash for StrippedMergeAt<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for element in self.0 {
            match element {
                FetchDataPathElement::Key(name, _) => {
                    0u8.hash(state);
                    name.hash(state);
                }
                FetchDataPathElement::AnyIndex(_) => {
                    1u8.hash(state);
                }
                FetchDataPathElement::TypenameEquals(name) => {
                    2u8.hash(state);
                    name.hash(state);
                }
                FetchDataPathElement::Parent => {
                    3u8.hash(state);
                }
            }
        }
    }
}

const SMALL_REACHED_LIMIT: usize = 16;

#[derive(Default)]
enum ReachedPeers {
    #[default]
    Empty,
    One(usize),
    Small(Vec<usize>),
    Large(hashbrown::HashSet<usize>),
}

impl ReachedPeers {
    #[inline]
    fn insert(&mut self, peer: usize) {
        match self {
            Self::Empty => *self = Self::One(peer),
            Self::One(existing) => {
                if *existing != peer {
                    *self = Self::Small(vec![*existing, peer]);
                }
            }
            Self::Small(peers) => {
                if !peers.contains(&peer) {
                    if peers.len() < SMALL_REACHED_LIMIT {
                        peers.push(peer);
                    } else {
                        let mut set = hashbrown::HashSet::with_capacity(peers.len() + 1);
                        set.extend(peers.drain(..));
                        set.insert(peer);
                        *self = Self::Large(set);
                    }
                }
            }
            Self::Large(set) => {
                set.insert(peer);
            }
        }
    }

    #[inline]
    fn contains(&self, peer: usize) -> bool {
        match self {
            Self::Empty => false,
            Self::One(existing) => *existing == peer,
            Self::Small(peers) => peers.contains(&peer),
            Self::Large(set) => set.contains(&peer),
        }
    }
}

/// Whether the distinct paths are every combination of their per-element
/// conditions, so unioning each element's conditions reaches no other path.
fn covers_every_combination(paths: &[&[FetchDataPathElement]]) -> bool {
    let Some((&first, rest)) = paths.split_first() else {
        return true;
    };
    if rest.is_empty() || rest.iter().all(|&p| p == first) {
        return true;
    }
    let mut distinct: hashbrown::HashSet<&[FetchDataPathElement]> = hashbrown::HashSet::new();
    distinct.insert(first);
    distinct.extend(rest.iter().copied());

    let mut values: hashbrown::HashSet<&FetchDataPathElement> = hashbrown::HashSet::new();
    let mut product = 1usize;
    for i in 0..first.len() {
        let first_elem = &first[i];
        if distinct.iter().all(|path| &path[i] == first_elem) {
            continue;
        }
        values.clear();
        for path in &distinct {
            values.insert(&path[i]);
        }
        let Some(next) = product.checked_mul(values.len()) else {
            return false;
        };
        product = next;
        if product > distinct.len() {
            return false;
        }
    }
    product == distinct.len()
}

/// One path with each element's conditions unioned across `paths`.
fn union_conditions(paths: &[&[FetchDataPathElement]]) -> Vec<FetchDataPathElement> {
    let Some(first) = paths.first() else {
        return Vec::new();
    };
    first
        .iter()
        .enumerate()
        .map(|(i, element)| {
            let conditions = paths.iter().map(|path| match &path[i] {
                FetchDataPathElement::Key(_, c) | FetchDataPathElement::AnyIndex(c) => c.as_ref(),
                _ => None,
            });
            let unioned = union_names(conditions);
            match element {
                FetchDataPathElement::Key(name, _) => {
                    FetchDataPathElement::Key(name.clone(), unioned)
                }
                FetchDataPathElement::AnyIndex(_) => FetchDataPathElement::AnyIndex(unioned),
                other => other.clone(),
            }
        })
        .collect()
}

/// `None` when any element is unconditioned, since it already matches every type.
fn union_names<'a>(conditions: impl Iterator<Item = Option<&'a Vec<Name>>>) -> Option<Vec<Name>> {
    let mut names: BTreeSet<&'a Name> = BTreeSet::new();
    for condition in conditions {
        names.extend(condition?.iter());
    }
    Some(names.into_iter().cloned().collect())
}

/// A merge_at path with all type conditions removed, for grouping sibling
/// fetches that differ only in which concrete types they apply to.
pub(super) fn strip_merge_at_conditions(
    merge_at: &[FetchDataPathElement],
) -> Vec<FetchDataPathElement> {
    merge_at
        .iter()
        .map(|element| match element {
            FetchDataPathElement::Key(name, _) => FetchDataPathElement::Key(name.clone(), None),
            FetchDataPathElement::AnyIndex(_) => FetchDataPathElement::AnyIndex(None),
            other => other.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        pub(super) static REACHABILITY_CHECKS: Cell<usize> = const { Cell::new(0) };
    }

    fn dummy_root_type() -> CompositeTypeDefinitionPosition {
        CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: apollo_compiler::name!("Query"),
            },
        )
    }

    #[test]
    fn new_graph_is_empty() {
        let graph = FetchGraph::new();
        assert_eq!(graph.node_count(), 0);
        assert_eq!(graph.edge_count(), 0);
        assert!(graph.groups.is_empty());
    }

    #[test]
    fn get_or_create_root_group_is_idempotent() {
        let mut graph = FetchGraph::new();
        let subgraph: Arc<str> = Arc::from("subgraph_a");
        let root_type = dummy_root_type();

        let id1 = graph.get_or_create_root_group(&subgraph, root_type.clone());
        let id2 = graph.get_or_create_root_group(&subgraph, root_type);

        assert_eq!(id1, id2);
        assert_eq!(graph.node_count(), 1);
    }

    #[test]
    fn add_root_hop_group_round_trips() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let node = graph.add_root_hop_group(
            &sg,
            dummy_root_type(),
            SchemaRootDefinitionKind::Query,
            user_path(None),
            None,
        );
        let FetchGroupKind::RootHop {
            root_kind,
            merge_at,
            ..
        } = &graph.node(node).kind
        else {
            panic!("expected a root hop group");
        };
        assert_eq!(*root_kind, SchemaRootDefinitionKind::Query);
        assert_eq!(merge_at, &user_path(None));
        assert_eq!(graph.merge_at(node), user_path(None));
        assert_eq!(graph.node(node).root_type(), Some(&dummy_root_type()),);
    }

    #[test]
    fn add_entity_group_creates_new_node() {
        let mut graph = FetchGraph::new();
        let subgraph: Arc<str> = Arc::from("subgraph_b");

        let node = graph.add_entity_group(&subgraph, vec![]);
        assert_eq!(graph.node_count(), 1);
        assert!(matches!(
            graph.graph[node].kind,
            FetchGroupKind::Entity { .. }
        ));
    }

    #[test]
    fn add_dependency_creates_edge_with_inputs() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = graph.get_or_create_root_group(&sg, dummy_root_type());
        let entity = graph.add_entity_group(&sg, vec![]);

        let edge = graph.add_dependency(root, entity, vec![]);
        assert_eq!(graph.edge_count(), 1);
        assert!(graph.graph[edge].inputs.is_empty());
    }

    /// Build a real InputContribution from a tiny schema so the append and
    /// undo paths are exercised with representative data.
    fn test_input_contribution() -> InputContribution {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { user: User }
            type User { id: ID }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");
        let op = crate::operation::Operation::parse(schema, r#"{ user { id } }"#, "op.graphql")
            .expect("valid operation");
        InputContribution::Requires {
            source_type_name: apollo_compiler::name!("User"),
            conditions: Arc::new(op.selection_set.clone()),
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        }
    }

    #[test]
    fn add_input_to_edge_appends() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = graph.get_or_create_root_group(&sg, dummy_root_type());
        let entity = graph.add_entity_group(&sg, vec![]);
        let edge = graph.add_dependency(root, entity, vec![]);
        assert_eq!(graph.graph[edge].inputs.len(), 0);

        graph.add_input_to_edge(edge, test_input_contribution());
        assert_eq!(graph.graph[edge].inputs.len(), 1);
        assert_eq!(
            *graph.graph[edge].inputs[0].source_type_name(),
            apollo_compiler::name!("User"),
        );
    }

    #[test]
    fn rollback_removes_appended_edge_input() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = graph.get_or_create_root_group(&sg, dummy_root_type());
        let entity = graph.add_entity_group(&sg, vec![]);
        let edge = graph.add_dependency(root, entity, vec![]);
        graph.add_input_to_edge(edge, test_input_contribution());

        let cp = graph.checkpoint();
        graph.add_input_to_edge(edge, test_input_contribution());
        assert_eq!(graph.graph[edge].inputs.len(), 2);

        graph.rollback(cp);
        assert_eq!(graph.graph[edge].inputs.len(), 1);
    }

    #[test]
    fn rollback_restores_selection_builder_head() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let node = graph.add_entity_group(&sg, vec![]);
        let path = SharedPath::new();

        graph.append_selection(node, &path, None);
        assert_eq!(graph.node(node).selection_builder.entries().len(), 1);

        let cp = graph.checkpoint();
        graph.append_selection(node, &path, None);
        graph.append_selection(node, &path, None);
        assert_eq!(graph.node(node).selection_builder.entries().len(), 3);

        graph.rollback(cp);
        assert_eq!(graph.node(node).selection_builder.entries().len(), 1);
    }

    #[test]
    fn cost_empty_graph_is_zero() {
        let graph = FetchGraph::new();
        assert_eq!(graph.cost(), 0.0);
    }

    #[test]
    fn cost_single_root_is_fetch_cost() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        graph.get_or_create_root_group(&sg, dummy_root_type());
        // Single node at depth 0: FETCH_COST * max(1.0, 0 * PIPELINING_COST) = 1000.0
        assert_eq!(graph.cost(), 1000.0);
    }

    #[test]
    fn cost_accounts_for_depth() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = graph.get_or_create_root_group(&sg, dummy_root_type());
        let child = graph.add_entity_group(&sg, vec![]);
        graph.add_dependency(root, child, vec![]);

        // Depth 0: 1 node x 1000.0 x max(1.0, 0 x 100.0) = 1000.0
        // Depth 1: 1 node x 1000.0 x max(1.0, 1 x 100.0) = 100000.0
        // Total = 101000.0
        assert_eq!(graph.cost(), 101000.0);
    }

    #[test]
    fn merge_at_root_is_empty() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = graph.get_or_create_root_group(&sg, dummy_root_type());
        assert!(graph.merge_at(root).is_empty());
    }

    #[test]
    fn merge_at_entity_returns_path() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let path = vec![FetchDataPathElement::Key(
            apollo_compiler::name!("user"),
            Default::default(),
        )];
        let entity = graph.add_entity_group(&sg, path.clone());
        assert_eq!(graph.merge_at(entity).len(), 1);
    }

    #[test]
    fn clone_produces_independent_copy() {
        let mut graph = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = graph.get_or_create_root_group(&sg, dummy_root_type());

        let snapshot = graph.clone();

        // Mutate original; snapshot should be unaffected.
        graph.add_entity_group(&sg, vec![]);
        assert_eq!(graph.node_count(), 2);
        assert_eq!(snapshot.node_count(), 1);

        // Root group lookup still works on both.
        assert_eq!(graph.get_or_create_root_group(&sg, dummy_root_type()), root);
    }

    // --- Undo log tests ---

    #[test]
    fn checkpoint_rollback_add_entity_group() {
        let mut g = FetchGraph::new();
        let cp = g.checkpoint();
        let sg: Arc<str> = Arc::from("sg");
        g.add_entity_group(&sg, vec![]);
        assert_eq!(g.node_count(), 1);
        g.rollback(cp);
        assert_eq!(g.node_count(), 0);
    }

    #[test]
    fn checkpoint_rollback_add_root_group() {
        let mut g = FetchGraph::new();
        let cp = g.checkpoint();
        let sg: Arc<str> = Arc::from("sg");
        g.get_or_create_root_group(&sg, dummy_root_type());
        assert_eq!(g.node_count(), 1);
        assert!(g.groups.contains_key(&GroupKey::Root(sg.clone(), None)));
        g.rollback(cp);
        assert_eq!(g.node_count(), 0);
        assert!(!g.groups.contains_key(&GroupKey::Root(sg.clone(), None)));

        // Re-creating after rollback should work.
        g.get_or_create_root_group(&sg, dummy_root_type());
        assert_eq!(g.node_count(), 1);
    }

    /// A duplicate node for an occupied slot must not disturb the owner's
    /// registration: the duplicate is added unregistered, and its rollback
    /// leaves the owner both live and findable.
    #[test]
    fn rollback_of_duplicate_keyed_node_keeps_owner_registered() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let key = GroupKey::Root(sg.clone(), None);
        let owner = g.get_or_create_root_group(&sg, dummy_root_type());

        let cp = g.checkpoint();
        let duplicate = g.insert_node(FetchNode::new(
            sg.clone(),
            FetchGroupKind::Root {
                root_type: dummy_root_type(),
            },
        ));
        assert_ne!(owner, duplicate);
        assert_eq!(g.groups.get(&key), Some(&owner));

        g.rollback(cp);
        assert_eq!(g.groups.get(&key), Some(&owner));
        assert_eq!(g.get_or_create_root_group(&sg, dummy_root_type()), owner);
    }

    #[test]
    fn get_or_create_root_hop_group_reuses_same_merge_at() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let kind = SchemaRootDefinitionKind::Query;
        let a = g.get_or_create_root_hop_group(&sg, dummy_root_type(), kind, user_path(None), None);
        let b = g.get_or_create_root_hop_group(&sg, dummy_root_type(), kind, user_path(None), None);
        let c = g.get_or_create_root_hop_group(&sg, dummy_root_type(), kind, vec![], None);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(g.node_count(), 2);
    }

    #[test]
    fn checkpoint_rollback_add_dependency() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let cp = g.checkpoint();
        let child = g.add_entity_group(&sg, vec![]);
        g.add_dependency(root, child, vec![]);
        assert_eq!(g.edge_count(), 1);
        assert_eq!(g.node_count(), 2);
        g.rollback(cp);
        assert_eq!(g.edge_count(), 0);
        assert_eq!(g.node_count(), 1); // only root remains
    }

    #[test]
    fn nested_checkpoints() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let cp1 = g.checkpoint();
        g.add_entity_group(&sg, vec![]);
        let cp2 = g.checkpoint();
        g.add_entity_group(&sg, vec![]);
        assert_eq!(g.node_count(), 2);
        g.rollback(cp2);
        assert_eq!(g.node_count(), 1);
        g.rollback(cp1);
        assert_eq!(g.node_count(), 0);
    }

    #[test]
    fn rollback_then_forward() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let cp = g.checkpoint();
        g.add_entity_group(&sg, vec![]);
        g.rollback(cp);
        g.add_entity_group(&sg, vec![]);
        assert_eq!(g.node_count(), 1);
    }

    #[test]
    fn rollback_preserves_pre_checkpoint_state() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());

        let cp = g.checkpoint();
        let child = g.add_entity_group(&sg, vec![]);
        g.add_dependency(root, child, vec![]);
        assert_eq!(g.node_count(), 2);
        assert_eq!(g.edge_count(), 1);

        g.rollback(cp);
        assert_eq!(g.node_count(), 1);
        assert_eq!(g.edge_count(), 0);
        // Root group still exists.
        assert_eq!(g.get_or_create_root_group(&sg, dummy_root_type()), root);
    }

    #[test]
    fn cost_after_rollback_matches_checkpoint_state() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let cost_before = g.cost();

        let cp = g.checkpoint();
        let child = g.add_entity_group(&sg, vec![]);
        g.add_dependency(root, child, vec![]);
        assert_ne!(g.cost(), cost_before);

        g.rollback(cp);
        assert_eq!(g.cost(), cost_before);
    }

    fn user_path(conditions: Option<Vec<Name>>) -> Vec<FetchDataPathElement> {
        vec![FetchDataPathElement::Key(
            apollo_compiler::name!("user"),
            conditions,
        )]
    }

    #[test]
    fn cost_tracks_depth_changes_through_rollback() {
        // Attaching an existing subtree under a deeper parent deepens the
        // whole chain; rollback must restore the original cost.
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let a = g.add_entity_group(&sg, vec![]);
        g.add_dependency(root, a, vec![]);

        let sg2: Arc<str> = Arc::from("sg2");
        let c = g.add_entity_group(&sg2, vec![]);
        let d = g.add_entity_group(&sg2, user_path(None));
        g.add_dependency(c, d, vec![]);

        // root(0), a(1), c(0), d(1): 2x1000 + 2x100000
        assert_eq!(g.cost(), 202_000.0);

        let cp = g.checkpoint();
        g.add_dependency(a, c, vec![]);
        // root(0), a(1), c(2), d(3): 1000 + 100000 + 200000 + 300000
        assert_eq!(g.cost(), 601_000.0);

        g.rollback(cp);
        assert_eq!(g.cost(), 202_000.0);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "cycle")]
    fn add_dependency_self_loop_panics() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let node = g.add_entity_group(&sg, vec![]);
        g.add_dependency(node, node, vec![]);
    }

    /// A 2-cycle must be rejected up front: raise_depth assumes acyclicity
    /// and recurses forever (stack overflow, in release too) if an edge
    /// closing a cycle is ever inserted.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "cycle")]
    fn add_dependency_two_cycle_panics_instead_of_recursing_forever() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let a = g.add_entity_group(&sg, vec![]);
        let b = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(a, b, vec![]);
        g.add_dependency(b, a, vec![]);
    }

    /// A rolled-back entity group must not leave its reuse slot pointing at
    /// a recycled node index: StableDiGraph reuses removed indices, so a
    /// liveness check on the stale index can resolve to an unrelated node.
    #[test]
    fn rollback_does_not_leak_entity_group_slot_to_reused_index() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let cp = g.checkpoint();
        let original = g.get_or_create_entity_group_with_defer(&sg, user_path(None), None);
        g.rollback(cp);

        // Reuse the freed index for an unrelated group (different merge_at).
        let unrelated = g.add_entity_group(&sg, vec![]);
        assert_eq!(
            unrelated.index(),
            original.index(),
            "test setup requires StableDiGraph to reuse the freed index",
        );

        let looked_up = g.get_or_create_entity_group_with_defer(&sg, user_path(None), None);
        assert_ne!(
            looked_up, unrelated,
            "stale groups slot resolved to an unrelated node",
        );
        let FetchGroupKind::Entity { merge_at } = &g.node(looked_up).kind else {
            panic!("expected an entity group");
        };
        assert_eq!(merge_at, &user_path(None));
    }

    // --- Ordering dependencies ---

    #[test]
    fn add_ordering_dependency_rejects_cycle() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let mid = g.add_entity_group(&sg, vec![]);
        let leaf = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(root, mid, vec![]);
        g.add_dependency(mid, leaf, vec![]);

        // leaf transitively feeds from root, so root must not depend on leaf.
        let result = g.add_ordering_dependency(leaf, root);
        assert!(result.is_err());
        assert_eq!(g.edge_count(), 2);
    }

    #[test]
    fn add_ordering_dependency_noop_cases() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let child = g.add_entity_group(&sg, vec![]);
        g.add_dependency(root, child, vec![]);

        // Self-edge: no-op.
        assert!(g.add_ordering_dependency(root, root).is_ok());
        // Existing edge: no-op.
        assert!(g.add_ordering_dependency(root, child).is_ok());
        assert_eq!(g.edge_count(), 1);

        // New acyclic ordering edge is created.
        let other = g.add_entity_group(&sg, user_path(None));
        assert!(g.add_ordering_dependency(child, other).is_ok());
        assert_eq!(g.edge_count(), 2);
        assert!(g.has_edge(child, other));
    }

    // --- merge_sibling_entities ---

    #[test]
    fn merge_sibling_entities_merges_same_path_siblings() {
        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());
        // Identical merge_at on both siblings: union_merge_at_conditions takes
        // its all-equal early return.
        let e1 = g.add_entity_group(&sg, user_path(None));
        let e2 = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(root, e1, vec![]);
        g.add_dependency(root, e2, vec![]);

        g.merge_sibling_entities();

        assert_eq!(g.node_count(), 2);
        assert_eq!(g.edge_count(), 1);
        assert!(g.has_edge(root, e1));
        assert_eq!(g.merge_at(e1), user_path(None).as_slice());
    }

    #[test]
    fn merge_sibling_entities_unions_differing_merge_at_conditions() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("B");
        // Same subgraph and path, differing only in type conditions: siblings
        // merge and the survivor's merge_at is widened to the stripped path.
        let e1 = g.add_entity_group(&sg, user_path(Some(vec![apollo_compiler::name!("Admin")])));
        let _e2 = g.add_entity_group(&sg, user_path(None));

        g.merge_sibling_entities();

        assert_eq!(g.node_count(), 1);
        assert_eq!(g.merge_at(e1), user_path(None).as_slice());
    }

    #[test]
    fn sibling_merges_preserve_nonterminal_parent_frontiers() {
        for same_parents in [false, true] {
            for early_has_dependents in [false, true] {
                for late_has_dependents in [false, true] {
                    let mut g = FetchGraph::new();
                    let root = g.get_or_create_root_group(&Arc::from("A"), dummy_root_type());
                    let prerequisite = g.add_entity_group(&Arc::from("C"), user_path(None));
                    let early = g.add_entity_group(&Arc::from("B"), user_path(None));
                    let late = g.add_entity_group(&Arc::from("B"), user_path(None));
                    g.add_dependency(root, prerequisite, vec![]);
                    g.add_dependency(root, early, vec![]);
                    g.add_dependency(if same_parents { root } else { prerequisite }, late, vec![]);
                    if early_has_dependents || late_has_dependents {
                        let tail = g.add_entity_group(&Arc::from("D"), user_path(None));
                        if early_has_dependents {
                            g.add_dependency(early, tail, vec![]);
                        }
                        if late_has_dependents {
                            g.add_dependency(late, tail, vec![]);
                        }
                    }
                    let before = g.node_count();
                    g.merge_sibling_entities();
                    let merged = same_parents || !(early_has_dependents || late_has_dependents);
                    assert_eq!(
                        g.node_count(),
                        before - usize::from(merged),
                        "same_parents={same_parents}, early_has_dependents={early_has_dependents}, late_has_dependents={late_has_dependents}"
                    );
                    g.pipeline_depths().unwrap();
                }
            }
        }
    }

    #[test]
    fn terminal_merge_bucket_cannot_hide_a_later_nonterminal_prerequisite() {
        let mut g = FetchGraph::new();
        let root = g.get_or_create_root_group(&Arc::from("A"), dummy_root_type());
        let prerequisite = g.add_entity_group(&Arc::from("C"), user_path(None));
        let early = g.add_entity_group(&Arc::from("B"), user_path(None));
        let late = g.add_entity_group(&Arc::from("B"), user_path(None));
        let nonterminal = g.add_entity_group(&Arc::from("B"), user_path(None));
        let tail = g.add_entity_group(&Arc::from("D"), user_path(None));
        g.add_dependency(root, prerequisite, vec![]);
        g.add_dependency(root, early, vec![]);
        g.add_dependency(prerequisite, late, vec![]);
        g.add_dependency(root, nonterminal, vec![]);
        g.add_dependency(nonterminal, tail, vec![]);
        assert_eq!(
            g.bucket_by_merge_compatibility(vec![early, late, nonterminal]),
            vec![vec![early, late], vec![nonterminal]]
        );
        assert_eq!(
            g.bucket_by_merge_compatibility(vec![nonterminal, early, late]),
            vec![vec![nonterminal, early], vec![late]]
        );
    }

    fn user_input(selections: &str) -> InputContribution {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            "type Query { user: User } type User { id: ID upc: ID }",
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");
        let user = CompositeTypeDefinitionPosition::Object(
            crate::schema::position::ObjectTypeDefinitionPosition {
                type_name: apollo_compiler::name!("User"),
            },
        );
        let conditions = SelectionSet::parse(schema, user, selections).expect("selections parse");
        InputContribution::Requires {
            source_type_name: apollo_compiler::name!("User"),
            conditions: Arc::new(conditions),
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        }
    }

    #[test]
    fn merge_sibling_entities_merges_same_input_split_across_edges() {
        let mut g = FetchGraph::new();
        let root = g.get_or_create_root_group(&Arc::from("A"), dummy_root_type());
        let other = g.add_entity_group(&Arc::from("C"), user_path(None));
        let sg: Arc<str> = Arc::from("B");
        let e1 = g.add_entity_group(&sg, user_path(None));
        let e2 = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(root, other, vec![]);
        g.add_dependency(root, e1, vec![user_input("id upc")]);
        g.add_dependency(root, e2, vec![user_input("id")]);
        g.add_dependency(other, e2, vec![user_input("upc")]);

        g.merge_sibling_entities();

        assert_eq!(g.node_count(), 3);
    }

    #[test]
    fn merge_sibling_entities_does_not_merge_dependent_nodes() {
        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());
        // Three same-key siblings where e1 -> e2 is a dependency: e2 must stay
        // separate (merging it would create a cycle), while e3 joins e1's set.
        let e1 = g.add_entity_group(&sg, user_path(None));
        let e2 = g.add_entity_group(&sg, user_path(None));
        let e3 = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(root, e1, vec![]);
        g.add_dependency(root, e3, vec![]);
        g.add_dependency(e1, e2, vec![]);

        g.merge_sibling_entities();

        // root + merged(e1, e3) + e2.
        assert_eq!(g.node_count(), 3);
        assert!(g.has_edge(e1, e2));
        assert!(g.has_edge(root, e1));
        assert!(!g.has_edge(e1, e1));
    }

    #[test]
    fn merge_sibling_entities_does_not_merge_across_defer_scopes() {
        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());
        // Same subgraph and path but different defer scopes: merging would
        // pull one scope's data into the other's block.
        let primary = g.add_entity_group_with_defer(&sg, user_path(None), None);
        let deferred =
            g.add_entity_group_with_defer(&sg, user_path(None), Some("qp__0".to_string()));
        g.add_dependency(root, primary, vec![]);
        g.add_dependency(root, deferred, vec![]);

        g.merge_sibling_entities();

        assert_eq!(g.node_count(), 3, "defer scopes must not merge");
        assert_eq!(g.node(primary).defer_ref, None);
        assert_eq!(g.node(deferred).defer_ref, Some("qp__0".to_string()));
    }

    #[test]
    fn merge_sibling_entities_does_not_create_cross_set_cycles() {
        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        let sg_c: Arc<str> = Arc::from("C");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());
        // Four same-key siblings in B created in the order a1 < b2 < a2 < b1
        // with chains a1 -> x1 -> b1 and a2 -> x2 -> b2 through C. First-fit
        // partitioning forms {a1, b2} and {a2, b1}; merging both sets closes
        // a cycle between the survivors.
        let a1 = g.add_entity_group(&sg_b, user_path(None));
        let b2 = g.add_entity_group(&sg_b, user_path(None));
        let a2 = g.add_entity_group(&sg_b, user_path(None));
        let b1 = g.add_entity_group(&sg_b, user_path(None));
        let x1 = g.add_entity_group(&sg_c, vec![]);
        let x2 = g.add_entity_group(
            &sg_c,
            vec![FetchDataPathElement::Key(
                apollo_compiler::name!("other"),
                Default::default(),
            )],
        );
        g.add_dependency(root, a1, vec![]);
        g.add_dependency(root, a2, vec![]);
        g.add_dependency(a1, x1, vec![]);
        g.add_dependency(x1, b1, vec![]);
        g.add_dependency(a2, x2, vec![]);
        g.add_dependency(x2, b2, vec![]);

        g.merge_sibling_entities();

        g.pipeline_depths()
            .expect("sibling merging must never create a dependency cycle");
    }

    #[test]
    fn merge_sibling_entities_checks_reachability_linearly_for_independent_siblings() {
        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());
        // Polymorphic fan-out produces one entity fetch per concrete type
        // combination, all leaves under the same parent. Production operations
        // reach 15k such siblings, where a pairwise re-check dominates planning.
        let siblings = 200;
        let first = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(root, first, vec![]);
        for _ in 1..siblings {
            let sibling = g.add_entity_group(&sg, user_path(None));
            g.add_dependency(root, sibling, vec![]);
        }

        REACHABILITY_CHECKS.with(|checks| checks.set(0));
        g.merge_sibling_entities();

        assert_eq!(g.node_count(), 2);
        assert!(g.has_edge(root, first));
        let checks = REACHABILITY_CHECKS.with(|checks| checks.get());
        assert!(
            checks <= siblings,
            "{checks} reachability checks for {siblings} independent siblings",
        );
    }

    #[test]
    fn merge_sibling_entities_separates_conflicting_field_arguments() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { node: Node }
            type Node { value(scale: Int): Int }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let build_selection = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(crate::operation::Selection::Field(node_sel)) =
                op.selection_set.selections.values().next()
            else {
                panic!("expected node field");
            };
            let subs = Arc::new(node_sel.selection_set.clone().expect("has sub-selections"));
            let path =
                SharedPath::new().pushed(Arc::new(OpPathElement::Field(node_sel.field.clone())));
            (path, subs)
        };

        let (p_plain, s_plain) = build_selection(r#"{ node { value } }"#);
        let (p_scaled, s_scaled) = build_selection(r#"{ node { value(scale: 100) } }"#);

        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());

        let e1 = g.add_entity_group(&sg, user_path(None));
        g.append_selection(e1, &p_plain, Some(&s_plain));
        let e2 = g.add_entity_group(&sg, user_path(None));
        g.append_selection(e2, &p_scaled, Some(&s_scaled));
        let e3 = g.add_entity_group(&sg, user_path(None));
        g.append_selection(e3, &p_plain, Some(&s_plain));

        g.add_dependency(root, e1, vec![]);
        g.add_dependency(root, e2, vec![]);
        g.add_dependency(root, e3, vec![]);

        g.merge_sibling_entities();

        // root + merged(e1, e3) + e2 (conflicting nested argument stays separate).
        assert_eq!(g.node_count(), 3);
        assert!(g.has_edge(root, e1));
        assert!(g.has_edge(root, e2));
    }

    #[test]
    fn merge_sibling_entities_handles_identical_arc_and_differing_input_conditions() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { id: ID, email: String, extra: String }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let parse_cond = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            Arc::new(op.selection_set)
        };

        let cond_id_arc = parse_cond("{ id }");
        let cond_id_separate_arc = parse_cond("{ id }");
        assert!(!Arc::ptr_eq(&cond_id_arc, &cond_id_separate_arc));
        let cond_email = parse_cond("{ email }");

        let make_input = |cond: Arc<SelectionSet>| InputContribution::Requires {
            source_type_name: apollo_compiler::name!("User"),
            conditions: cond,
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        };

        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());

        let e_arc_1 = g.add_entity_group(&sg, user_path(None));
        let e_arc_2 = g.add_entity_group(&sg, user_path(None));
        let e_struct_eq = g.add_entity_group(&sg, user_path(None));
        let e_diff_cond = g.add_entity_group(&sg, user_path(None));

        g.add_dependency(root, e_arc_1, vec![make_input(Arc::clone(&cond_id_arc))]);
        g.add_dependency(root, e_arc_2, vec![make_input(Arc::clone(&cond_id_arc))]);
        g.add_dependency(root, e_struct_eq, vec![make_input(cond_id_separate_arc)]);
        g.add_dependency(root, e_diff_cond, vec![make_input(cond_email)]);

        g.merge_sibling_entities();

        // root + merged(e_arc_1, e_arc_2, e_struct_eq) + e_diff_cond.
        assert_eq!(g.node_count(), 3);
        assert!(g.has_edge(root, e_arc_1));
        assert!(g.has_edge(root, e_diff_cond));
    }

    #[test]
    fn merge_sibling_entities_source_type_merge_checks_selections_across_merge_at() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { a: String, b: String, id: ID }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let parse_field_path = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(crate::operation::Selection::Field(sel)) =
                op.selection_set.selections.values().next()
            else {
                panic!("expected field");
            };
            SharedPath::new().pushed(Arc::new(OpPathElement::Field(sel.field.clone())))
        };
        let cond = Arc::new(
            crate::operation::Operation::parse(schema.clone(), "{ id }", "c.graphql")
                .expect("valid operation")
                .selection_set,
        );
        let make_input = || InputContribution::Requires {
            source_type_name: apollo_compiler::name!("User"),
            conditions: Arc::clone(&cond),
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        };

        let path_a = parse_field_path("{ a }");
        let path_b = parse_field_path("{ b }");

        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());

        // Same source type at different merge_at paths: identical selections
        // merge (e1 + e2), whereas a different selection at another merge_at
        // stays separate (e3).
        let e1 = g.add_entity_group(&sg, user_path(Some(vec![apollo_compiler::name!("Admin")])));
        g.append_selection(e1, &path_a, None);
        let e2 = g.add_entity_group(&sg, user_path(Some(vec![apollo_compiler::name!("Member")])));
        g.append_selection(e2, &path_a, None);
        let e3 = g.add_entity_group(&sg, user_path(Some(vec![apollo_compiler::name!("Guest")])));
        g.append_selection(e3, &path_b, None);

        g.add_dependency(root, e1, vec![make_input()]);
        g.add_dependency(root, e2, vec![make_input()]);
        g.add_dependency(root, e3, vec![make_input()]);

        g.merge_sibling_entities();

        // root + merged(e1, e2) + e3.
        assert_eq!(g.node_count(), 3);
        assert!(g.has_edge(root, e1));
        assert!(g.has_edge(root, e3));
    }

    #[test]
    fn merge_sibling_entities_handles_multiple_conditions_and_source_types() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            r#"
            type Query { id: ID, email: String, orgId: ID }
            "#,
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");

        let parse_cond = |query: &str| {
            Arc::new(
                crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                    .expect("valid operation")
                    .selection_set,
            )
        };

        let cond_id = parse_cond("{ id }");
        let cond_email = parse_cond("{ email }");
        let cond_org = parse_cond("{ orgId }");

        let make_input = |ty: Name, cond: Arc<SelectionSet>| InputContribution::Requires {
            source_type_name: ty,
            conditions: cond,
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        };

        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());

        // e1 and e2 both have {id, email} on User (in opposite order) plus {orgId} on Admin -> merge.
        // e3 has only {id} on User -> must stay separate from e1/e2.
        let e1 = g.add_entity_group(&sg, user_path(None));
        let e2 = g.add_entity_group(&sg, user_path(None));
        let e3 = g.add_entity_group(&sg, user_path(None));

        g.add_dependency(
            root,
            e1,
            vec![
                make_input(apollo_compiler::name!("User"), Arc::clone(&cond_id)),
                make_input(apollo_compiler::name!("User"), Arc::clone(&cond_email)),
                make_input(apollo_compiler::name!("Admin"), Arc::clone(&cond_org)),
            ],
        );
        g.add_dependency(
            root,
            e2,
            vec![
                make_input(apollo_compiler::name!("Admin"), parse_cond("{ orgId }")),
                make_input(apollo_compiler::name!("User"), parse_cond("{ email }")),
                make_input(apollo_compiler::name!("User"), parse_cond("{ id }")),
            ],
        );
        g.add_dependency(
            root,
            e3,
            vec![make_input(apollo_compiler::name!("User"), cond_id)],
        );

        g.merge_sibling_entities();

        // root + merged(e1, e2) + e3.
        assert_eq!(g.node_count(), 3);
        assert!(g.has_edge(root, e1));
        assert!(g.has_edge(root, e3));
    }

    #[test]
    fn merge_nodes_into_relocates_edges() {
        let mut g = FetchGraph::new();
        let root_sg: Arc<str> = Arc::from("A");
        let sg: Arc<str> = Arc::from("B");
        let root = g.get_or_create_root_group(&root_sg, dummy_root_type());
        let survivor = g.add_entity_group(&sg, user_path(None));
        let merged = g.add_entity_group(&sg, user_path(None));
        let c1 = g.add_entity_group(&sg, vec![]);
        let c2 = g.add_entity_group(&sg, vec![]);

        // Shared parent (incoming relocation extends the existing root->survivor
        // edge), a child only the merged node had (edge is recreated on the
        // survivor), and a shared child (outgoing relocation extends).
        g.add_dependency(root, survivor, vec![]);
        g.add_dependency(root, merged, vec![]);
        g.add_dependency(merged, c1, vec![]);
        g.add_dependency(survivor, c2, vec![]);
        g.add_dependency(merged, c2, vec![]);
        // Raw edges both ways between survivor and merged exercise the
        // self-edge skips during relocation (raw to avoid depth maintenance
        // rejecting the cycle).
        g.graph
            .add_edge(survivor, merged, FetchEdgeWeight { inputs: vec![] });
        g.graph
            .add_edge(merged, survivor, FetchEdgeWeight { inputs: vec![] });

        g.merge_nodes_into(survivor, &[merged]);

        assert_eq!(g.node_count(), 4); // root, survivor, c1, c2
        assert!(g.has_edge(root, survivor));
        assert!(g.has_edge(survivor, c1));
        assert!(g.has_edge(survivor, c2));
        assert!(!g.has_edge(survivor, survivor));
        assert_eq!(g.edge_count(), 3);
    }

    // --- strip_merge_at_conditions ---

    #[test]
    fn strip_merge_at_conditions_covers_all_variants() {
        let path = vec![
            FetchDataPathElement::Key(
                apollo_compiler::name!("user"),
                Some(vec![apollo_compiler::name!("Admin")]),
            ),
            FetchDataPathElement::AnyIndex(Some(vec![apollo_compiler::name!("Admin")])),
            FetchDataPathElement::TypenameEquals(apollo_compiler::name!("Admin")),
            FetchDataPathElement::Parent,
        ];
        let stripped = strip_merge_at_conditions(&path);
        assert!(matches!(
            &stripped[0],
            FetchDataPathElement::Key(name, None) if name == "user"
        ));
        assert!(matches!(&stripped[1], FetchDataPathElement::AnyIndex(None)));
        assert!(matches!(
            &stripped[2],
            FetchDataPathElement::TypenameEquals(name) if name == "Admin"
        ));
        assert!(matches!(&stripped[3], FetchDataPathElement::Parent));
    }

    #[test]
    fn is_reachable_transitive() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let mid = g.add_entity_group(&sg, vec![]);
        let leaf = g.add_entity_group(&sg, user_path(None));
        g.add_dependency(root, mid, vec![]);
        g.add_dependency(mid, leaf, vec![]);

        assert!(g.is_reachable(root, leaf));
        assert!(g.is_reachable(root, mid));
        assert!(!g.is_reachable(leaf, root));
        assert!(!g.is_reachable(mid, root));
    }

    #[test]
    fn get_or_create_root_group_with_defer_differentiates_labels() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root_type = dummy_root_type();
        let primary = g.get_or_create_root_group(&sg, root_type.clone());
        let deferred = g.get_or_create_root_group_with_defer(
            &sg,
            root_type.clone(),
            Some("label1".to_string()),
        );
        let same_deferred =
            g.get_or_create_root_group_with_defer(&sg, root_type, Some("label1".to_string()));

        assert_ne!(primary, deferred);
        assert_eq!(deferred, same_deferred);
        assert_eq!(g.node_count(), 2);
    }

    #[test]
    fn add_entity_group_with_defer_sets_defer_ref() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let entity = g.add_entity_group_with_defer(&sg, vec![], Some("d1".to_string()));
        assert_eq!(g.graph[entity].defer_ref.as_deref(), Some("d1"));
    }

    #[test]
    fn get_or_create_entity_group_with_defer_is_idempotent() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let path = user_path(None);
        let e1 = g.get_or_create_entity_group_with_defer(&sg, path.clone(), Some("d1".to_string()));
        let e2 = g.get_or_create_entity_group_with_defer(&sg, path, Some("d1".to_string()));
        assert_eq!(e1, e2);
        assert_eq!(g.node_count(), 1);
    }

    #[test]
    fn edge_has_key_input_returns_false_when_empty() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let entity = g.add_entity_group(&sg, vec![]);
        let edge = g.add_dependency(root, entity, vec![]);
        assert!(!g.edge_has_key_input(edge, &test_input_contribution()));
    }

    #[test]
    fn incoming_inputs_empty_for_root() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let root = g.get_or_create_root_group(&sg, dummy_root_type());
        let inputs: Vec<_> = g.incoming_inputs(root).collect();
        assert!(inputs.is_empty());
    }

    #[test]
    fn checkpoint_rollback_root_hop_group() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let cp = g.checkpoint();
        g.add_root_hop_group(
            &sg,
            dummy_root_type(),
            SchemaRootDefinitionKind::Query,
            vec![],
            None,
        );
        assert_eq!(g.node_count(), 1);
        g.rollback(cp);
        assert_eq!(g.node_count(), 0);
    }

    #[test]
    fn checkpoint_rollback_deferred_root_group() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let cp = g.checkpoint();
        g.get_or_create_root_group_with_defer(&sg, dummy_root_type(), Some("d".to_string()));
        assert_eq!(g.node_count(), 1);
        g.rollback(cp);
        assert_eq!(g.node_count(), 0);
    }

    #[test]
    fn checkpoint_rollback_deferred_entity_group() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let cp = g.checkpoint();
        g.get_or_create_entity_group_with_defer(&sg, user_path(None), Some("d".to_string()));
        assert_eq!(g.node_count(), 1);
        g.rollback(cp);
        assert_eq!(g.node_count(), 0);
    }

    #[test]
    fn is_reachable_fast_paths_match_petgraph_for_all_pairs() {
        let mut g = FetchGraph::new();
        let sg_a: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        // Build two disconnected components, a diamond, a deeper branch, and an isolated node:
        //   r0(0) -> a1(1) -> a2(2) -> a3(3)
        //         \-> b1(1) -> a2(2)
        //   r1(0) -> c1(1) -> c2(2) -> c3(3) -> c4(4)
        //   isolated(0)
        let r0 = g.get_or_create_root_group(&sg_a, dummy_root_type());
        let a1 = g.add_entity_group(&sg_a, vec![]);
        let b1 = g.add_entity_group(&sg_b, vec![]);
        let a2 = g.add_entity_group(&sg_a, user_path(None));
        let a3 = g.add_entity_group(&sg_b, user_path(None));
        let r1 = g.get_or_create_root_group(&sg_b, dummy_root_type());
        let c1 = g.add_entity_group(&sg_a, vec![]);
        let c2 = g.add_entity_group(&sg_a, vec![]);
        let c3 = g.add_entity_group(&sg_a, vec![]);
        let c4 = g.add_entity_group(&sg_a, vec![]);
        let isolated = g.add_entity_group(&sg_a, vec![]);

        g.add_dependency(r0, a1, vec![]);
        g.add_dependency(r0, b1, vec![]);
        g.add_dependency(a1, a2, vec![]);
        g.add_dependency(b1, a2, vec![]);
        g.add_dependency(a2, a3, vec![]);
        g.add_dependency(r1, c1, vec![]);
        g.add_dependency(c1, c2, vec![]);
        g.add_dependency(c2, c3, vec![]);
        g.add_dependency(c3, c4, vec![]);

        let nodes = [r0, a1, b1, a2, a3, r1, c1, c2, c3, c4, isolated];
        for &from in &nodes {
            for &to in &nodes {
                let expected = petgraph::algo::has_path_connecting(&g.graph, from, to, None);
                assert_eq!(
                    g.is_reachable(from, to),
                    expected,
                    "mismatch for {from:?} (depth {}) -> {to:?} (depth {})",
                    g.node(from).pipeline_depth,
                    g.node(to).pipeline_depth,
                );
            }
        }
    }

    #[test]
    fn is_reachable_stays_exact_across_depth_raising_and_rollback() {
        let mut g = FetchGraph::new();
        let sg_a: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        let r = g.get_or_create_root_group(&sg_a, dummy_root_type());
        let a = g.add_entity_group(&sg_a, vec![]);
        g.add_dependency(r, a, vec![]);

        let c = g.add_entity_group(&sg_b, vec![]);
        let d = g.add_entity_group(&sg_b, user_path(None));
        g.add_dependency(c, d, vec![]);

        let nodes = [r, a, c, d];
        let cp = g.checkpoint();
        g.add_dependency(a, c, vec![]);

        assert_eq!(g.node(d).pipeline_depth, 3);
        for &from in &nodes {
            for &to in &nodes {
                assert_eq!(
                    g.is_reachable(from, to),
                    petgraph::algo::has_path_connecting(&g.graph, from, to, None),
                );
            }
        }

        g.rollback(cp);
        assert_eq!(g.node(c).pipeline_depth, 0);
        assert_eq!(g.node(d).pipeline_depth, 1);
        for &from in &nodes {
            for &to in &nodes {
                assert_eq!(
                    g.is_reachable(from, to),
                    petgraph::algo::has_path_connecting(&g.graph, from, to, None),
                );
            }
        }
    }

    #[test]
    fn is_reachable_remains_sound_after_merge_nodes_into_stales_depths() {
        let mut g = FetchGraph::new();
        let sg_a: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        let sg_c: Arc<str> = Arc::from("C");
        let root = g.get_or_create_root_group(&sg_a, dummy_root_type());

        // Chain 1 (shallow): root(0) -> a1(1) -> x1(2) -> b1(3)
        // Chain 2 (deep):    root(0) -> p1(1) -> p2(2) -> p3(3) -> a2(4) -> x2(5) -> b2(6)
        // Merging b2 into a1 creates a2 -> x2 -> a1 -> x1 -> b1 even though
        // a2's stale pipeline_depth (4) > b1's stale pipeline_depth (3).
        let a1 = g.add_entity_group(&sg_b, user_path(None));
        let b2 = g.add_entity_group(&sg_b, user_path(None));
        let a2 = g.add_entity_group(&sg_b, user_path(None));
        let b1 = g.add_entity_group(&sg_b, user_path(None));
        let x1 = g.add_entity_group(&sg_c, vec![]);
        let x2 = g.add_entity_group(&sg_c, vec![]);
        let p1 = g.add_entity_group(&sg_c, vec![]);
        let p2 = g.add_entity_group(&sg_c, vec![]);
        let p3 = g.add_entity_group(&sg_c, vec![]);

        g.add_dependency(root, a1, vec![]);
        g.add_dependency(a1, x1, vec![]);
        g.add_dependency(x1, b1, vec![]);

        g.add_dependency(root, p1, vec![]);
        g.add_dependency(p1, p2, vec![]);
        g.add_dependency(p2, p3, vec![]);
        g.add_dependency(p3, a2, vec![]);
        g.add_dependency(a2, x2, vec![]);
        g.add_dependency(x2, b2, vec![]);

        let mut merged_directly = g.clone();
        merged_directly.merge_nodes_into(a1, &[b2]);
        assert!(
            merged_directly.node(a2).pipeline_depth > merged_directly.node(b1).pipeline_depth,
            "test setup requires stale depths where from_depth > to_depth",
        );
        assert!(merged_directly.is_reachable(a2, b1));
        assert!(!merged_directly.is_reachable(b1, a2));

        g.merge_sibling_entities();
        g.pipeline_depths()
            .expect("sibling merging must not create a cycle when depths become stale");
    }

    #[test]
    fn borrowed_group_lookups_and_rollback_preserve_slots() {
        let mut g = FetchGraph::new();
        let sg: Arc<str> = Arc::from("sg");
        let path = user_path(None);
        let kind = SchemaRootDefinitionKind::Query;

        assert_eq!(g.find_entity_group(&sg, &path, None), None);
        assert!(!g.has_entity_group(&sg, &path, None));
        assert_eq!(g.find_root_hop_group(&sg, kind, &path, None), None);

        let cp1 = g.checkpoint();
        let entity_owner = g.add_entity_group_with_defer(&sg, path.clone(), None);
        let entity_deferred =
            g.add_entity_group_with_defer(&sg, path.clone(), Some("d1".to_string()));
        let root_hop_owner = g.add_root_hop_group(&sg, dummy_root_type(), kind, path.clone(), None);

        assert_eq!(g.find_entity_group(&sg, &path, None), Some(entity_owner));
        assert!(g.has_entity_group(&sg, &path, None));
        assert_eq!(
            g.find_entity_group(&sg, &path, Some("d1")),
            Some(entity_deferred)
        );
        assert!(g.has_entity_group(&sg, &path, Some(&"d1".to_string())));
        assert_eq!(
            g.find_root_hop_group(&sg, kind, &path, None),
            Some(root_hop_owner)
        );

        let cp2 = g.checkpoint();
        let dup_entity = g.add_entity_group_with_defer(&sg, path.clone(), None);
        let dup_root_hop = g.add_root_hop_group(&sg, dummy_root_type(), kind, path.clone(), None);
        assert_ne!(dup_entity, entity_owner);
        assert_ne!(dup_root_hop, root_hop_owner);
        assert_eq!(g.find_entity_group(&sg, &path, None), Some(entity_owner));
        assert_eq!(
            g.find_root_hop_group(&sg, kind, &path, None),
            Some(root_hop_owner)
        );

        g.rollback(cp2);
        assert_eq!(g.find_entity_group(&sg, &path, None), Some(entity_owner));
        assert_eq!(
            g.find_root_hop_group(&sg, kind, &path, None),
            Some(root_hop_owner)
        );

        g.rollback(cp1);
        assert_eq!(g.find_entity_group(&sg, &path, None), None);
        assert_eq!(g.find_entity_group(&sg, &path, Some("d1")), None);
        assert_eq!(g.find_root_hop_group(&sg, kind, &path, None), None);
    }

    #[test]
    fn partition_by_reachability_non_leaf_mixed_and_stale_depths() {
        let mut g = FetchGraph::new();
        let sg_a: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        let sg_c: Arc<str> = Arc::from("C");
        let root = g.get_or_create_root_group(&sg_a, dummy_root_type());

        // Group members: a (non-leaf -> mid -> c), b (non-leaf -> other),
        // c (non-leaf -> deep), d (leaf).
        let a = g.add_entity_group(&sg_b, user_path(None));
        let b = g.add_entity_group(&sg_b, user_path(None));
        let mid = g.add_entity_group(&sg_c, vec![]);
        let c = g.add_entity_group(&sg_b, user_path(None));
        let d = g.add_entity_group(&sg_b, user_path(None));
        let other = g.add_entity_group(&sg_c, vec![]);
        let deep = g.add_entity_group(&sg_c, vec![]);

        g.add_dependency(root, a, vec![]);
        g.add_dependency(root, b, vec![]);
        g.add_dependency(root, d, vec![]);
        g.add_dependency(a, mid, vec![]);
        g.add_dependency(mid, c, vec![]);
        g.add_dependency(b, other, vec![]);
        g.add_dependency(c, deep, vec![]);

        assert!(g.depths_valid);
        let group = vec![a, b, c, d];
        assert_eq!(
            g.partition_by_reachability(&group),
            vec![vec![a, b, d], vec![c]]
        );

        // Force stale inverted depths via merge_nodes_into: a2 (stale depth 4)
        // reaches b1 (stale depth 3) after merging b2 into a1.
        let mut stale = FetchGraph::new();
        let r = stale.get_or_create_root_group(&sg_a, dummy_root_type());
        let a1 = stale.add_entity_group(&sg_b, user_path(None));
        let b2 = stale.add_entity_group(&sg_b, user_path(None));
        let a2 = stale.add_entity_group(&sg_b, user_path(None));
        let b1 = stale.add_entity_group(&sg_b, user_path(None));
        let x1 = stale.add_entity_group(&sg_c, vec![]);
        let x2 = stale.add_entity_group(&sg_c, vec![]);
        let p1 = stale.add_entity_group(&sg_c, vec![]);
        let p2 = stale.add_entity_group(&sg_c, vec![]);
        let p3 = stale.add_entity_group(&sg_c, vec![]);

        stale.add_dependency(r, a1, vec![]);
        stale.add_dependency(a1, x1, vec![]);
        stale.add_dependency(x1, b1, vec![]);
        stale.add_dependency(r, p1, vec![]);
        stale.add_dependency(p1, p2, vec![]);
        stale.add_dependency(p2, p3, vec![]);
        stale.add_dependency(p3, a2, vec![]);
        stale.add_dependency(a2, x2, vec![]);
        stale.add_dependency(x2, b2, vec![]);

        stale.merge_nodes_into(a1, &[b2]);
        assert!(!stale.depths_valid);
        assert!(stale.node(a2).pipeline_depth > stale.node(b1).pipeline_depth);
        assert_eq!(
            stale.partition_by_reachability(&[a2, b1]),
            vec![vec![a2], vec![b1]]
        );

        // Fan-out exceeding SMALL_REACHED_LIMIT exercises ReachedPeers::Large.
        let mut wide = FetchGraph::new();
        let hub = wide.add_entity_group(&sg_b, user_path(None));
        let mut wide_group = vec![hub];
        for _ in 0..20 {
            let child = wide.add_entity_group(&sg_b, user_path(None));
            wide.add_dependency(hub, child, vec![]);
            wide_group.push(child);
        }
        assert_eq!(
            wide.partition_by_reachability(&wide_group),
            vec![vec![hub], wide_group[1..].to_vec()]
        );
    }

    #[test]
    fn partition_by_reachability_depth_pruned_and_equal_depth_fast_paths() {
        let mut g = FetchGraph::new();
        let sg_a: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        let sg_c: Arc<str> = Arc::from("C");
        let root = g.get_or_create_root_group(&sg_a, dummy_root_type());

        // Equal-depth non-leaf siblings: all at depth 1 with outgoing edges.
        let e1 = g.add_entity_group(&sg_b, user_path(None));
        let e2 = g.add_entity_group(&sg_b, user_path(None));
        let e3 = g.add_entity_group(&sg_b, user_path(None));
        let c1 = g.add_entity_group(&sg_c, vec![]);
        let c2 = g.add_entity_group(&sg_c, vec![]);
        let c3 = g.add_entity_group(&sg_c, vec![]);
        g.add_dependency(root, e1, vec![]);
        g.add_dependency(root, e2, vec![]);
        g.add_dependency(root, e3, vec![]);
        g.add_dependency(e1, c1, vec![]);
        g.add_dependency(e2, c2, vec![]);
        g.add_dependency(e3, c3, vec![]);

        assert!(g.depths_valid);
        assert_eq!(
            g.partition_by_reachability(&[e1, e2, e3]),
            vec![vec![e1, e2, e3]]
        );

        // Mixed depths where only the deepest member has outgoing edges:
        // depth-1 leaf cannot reach depth-2 non-leaf, and depth-2 non-leaf
        // cannot reach anything at <= max_depth.
        let leaf_d1 = g.add_entity_group(&sg_b, user_path(None));
        let non_leaf_d2 = g.add_entity_group(&sg_b, user_path(None));
        let deep_d3 = g.add_entity_group(&sg_c, vec![]);
        g.add_dependency(root, leaf_d1, vec![]);
        g.add_dependency(c1, non_leaf_d2, vec![]);
        g.add_dependency(non_leaf_d2, deep_d3, vec![]);
        assert_eq!(g.node(leaf_d1).pipeline_depth, 1);
        assert_eq!(g.node(non_leaf_d2).pipeline_depth, 3);
        assert_eq!(
            g.partition_by_reachability(&[leaf_d1, non_leaf_d2]),
            vec![vec![leaf_d1, non_leaf_d2]]
        );

        // Mixed depths with a branch exceeding max_depth and a peer at max_depth:
        // e1 (depth 1) -> c1 (depth 2) -> non_leaf_d2 (depth 3) -> deep_d3 (depth 4).
        // Group [e1 (depth 1), e2 (depth 1), non_leaf_d2 (depth 3)] has max_depth = 3.
        let extra_deep = g.add_entity_group(&sg_c, vec![]);
        let extra_deeper = g.add_entity_group(&sg_c, vec![]);
        g.add_dependency(c2, extra_deep, vec![]);
        g.add_dependency(extra_deep, extra_deeper, vec![]);
        assert_eq!(
            g.partition_by_reachability(&[e1, e2, non_leaf_d2]),
            vec![vec![e1, e2], vec![non_leaf_d2]]
        );
    }

    #[test]
    fn merge_nodes_into_preserves_edge_weight_relocation_order_and_selections() {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            "type Query { f0: String f1: String f2: String f3: String }",
            "schema.graphql",
        )
        .expect("valid schema");
        let schema =
            crate::schema::ValidFederationSchema::new(schema).expect("valid federation schema");
        let field_path = |query: &str| {
            let op = crate::operation::Operation::parse(schema.clone(), query, "q.graphql")
                .expect("valid operation");
            let Some(crate::operation::Selection::Field(sel)) =
                op.selection_set.selections.values().next()
            else {
                panic!("expected field");
            };
            SharedPath::new().pushed(Arc::new(OpPathElement::Field(sel.field.clone())))
        };
        let make_input = |type_name: Name| InputContribution::Requires {
            source_type_name: type_name,
            conditions: Arc::new(
                crate::operation::Operation::parse(schema.clone(), "{ f0 }", "c.graphql")
                    .expect("valid operation")
                    .selection_set,
            ),
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        };

        let mut g = FetchGraph::new();
        let sg_a: Arc<str> = Arc::from("A");
        let sg_b: Arc<str> = Arc::from("B");
        let sg_c: Arc<str> = Arc::from("C");

        let p1 = g.get_or_create_root_group(&sg_a, dummy_root_type());
        let p2 = g.add_entity_group(&sg_a, vec![]);
        let unrelated1 = g.add_entity_group(&sg_c, vec![]);
        let survivor = g.add_entity_group(&sg_b, user_path(None));
        let m1 = g.add_entity_group(&sg_b, user_path(None));
        let m2 = g.add_entity_group(&sg_b, user_path(None));
        let m3 = g.add_entity_group(&sg_b, user_path(None));
        let unrelated2 = g.add_entity_group(&sg_c, vec![]);
        let c1 = g.add_entity_group(&sg_c, vec![]);
        let c2 = g.add_entity_group(&sg_c, vec![]);

        g.append_selection(survivor, &field_path("{ f0 }"), None);
        g.append_selection(m1, &field_path("{ f1 }"), None);
        g.append_selection(m2, &field_path("{ f2 }"), None);
        g.append_selection(m3, &field_path("{ f3 }"), None);

        g.add_dependency(p1, unrelated1, vec![]);
        g.add_dependency(p1, survivor, vec![make_input(apollo_compiler::name!("I0"))]);
        g.add_dependency(p1, m1, vec![make_input(apollo_compiler::name!("I1"))]);
        g.add_dependency(p1, m2, vec![make_input(apollo_compiler::name!("I3"))]);
        g.add_dependency(p1, m3, vec![make_input(apollo_compiler::name!("I5"))]);
        g.add_dependency(p1, unrelated2, vec![]);

        g.add_dependency(p2, m1, vec![make_input(apollo_compiler::name!("I2"))]);
        g.add_dependency(p2, m2, vec![make_input(apollo_compiler::name!("I4"))]);

        g.add_dependency(survivor, c1, vec![make_input(apollo_compiler::name!("O0"))]);
        g.add_dependency(m1, c1, vec![make_input(apollo_compiler::name!("O1"))]);
        g.add_dependency(m1, c2, vec![make_input(apollo_compiler::name!("O2"))]);
        g.add_dependency(m2, c1, vec![make_input(apollo_compiler::name!("O3"))]);
        g.add_dependency(m2, c2, vec![make_input(apollo_compiler::name!("O4"))]);
        g.add_dependency(m3, c2, vec![make_input(apollo_compiler::name!("O5"))]);

        g.merge_nodes_into(survivor, &[m1, m2, m3]);

        let selection_fields: Vec<_> = g
            .node(survivor)
            .selection_builder
            .entries()
            .iter()
            .map(|e| match e.path().last().unwrap().as_ref() {
                OpPathElement::Field(f) => f.name().as_str().to_string(),
                other => panic!("unexpected element: {other:?}"),
            })
            .collect();
        assert_eq!(selection_fields, vec!["f0", "f1", "f2", "f3"]);

        let edge_input_names = |from: NodeIndex, to: NodeIndex| -> Vec<String> {
            let edge = g.find_edge(from, to).expect("edge must exist");
            g.edge_weight_raw(edge)
                .inputs
                .iter()
                .map(|i| i.source_type_name().as_str().to_string())
                .collect()
        };
        assert_eq!(edge_input_names(p1, survivor), vec!["I0", "I1", "I3", "I5"]);
        assert_eq!(edge_input_names(p2, survivor), vec!["I2", "I4"]);
        assert_eq!(edge_input_names(survivor, c1), vec!["O0", "O1", "O3"]);
        assert_eq!(edge_input_names(survivor, c2), vec!["O2", "O4", "O5"]);

        let p1_targets: Vec<NodeIndex> = g
            .graph
            .edges_directed(p1, Direction::Outgoing)
            .map(|e| e.target())
            .collect();
        assert_eq!(p1_targets, vec![unrelated2, survivor, unrelated1]);
    }

    #[test]
    fn covers_every_combination_handles_equal_cartesian_and_partial_sets() {
        let path_ab = |first: &str, second: &str| {
            vec![
                FetchDataPathElement::Key(
                    apollo_compiler::name!("a"),
                    Some(vec![Name::new(first).unwrap()]),
                ),
                FetchDataPathElement::Key(
                    apollo_compiler::name!("b"),
                    Some(vec![Name::new(second).unwrap()]),
                ),
            ]
        };

        let ax = path_ab("A", "X");
        let ay = path_ab("A", "Y");
        let bx = path_ab("B", "X");
        let by = path_ab("B", "Y");

        assert!(covers_every_combination(&[]));
        assert!(covers_every_combination(&[ax.as_slice()]));
        assert!(covers_every_combination(&[ax.as_slice(), ax.as_slice()]));
        assert!(covers_every_combination(&[
            ax.as_slice(),
            ay.as_slice(),
            ax.as_slice()
        ]));
        assert!(covers_every_combination(&[
            ax.as_slice(),
            ay.as_slice(),
            bx.as_slice(),
            by.as_slice(),
            bx.as_slice(),
        ]));
        assert!(!covers_every_combination(&[
            ax.as_slice(),
            ay.as_slice(),
            bx.as_slice(),
        ]));
        assert!(!covers_every_combination(&[ax.as_slice(), by.as_slice()]));
    }
}
