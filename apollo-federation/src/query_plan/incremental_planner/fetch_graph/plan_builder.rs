//! Materializing the winning fetch graph into a query plan: nested
//! Sequence/Parallel nodes that start each fetch at its pipeline level, one
//! subgraph operation per fetch group, entity representations from edge
//! inputs, and @defer partitioning.

use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::BuildHasher;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
#[cfg(test)]
use apollo_compiler::executable;
use apollo_compiler::executable::VariableDefinition;
use hashbrown::DefaultHashBuilder;
use hashbrown::HashTable;
use indexmap::IndexMap;
use petgraph::Direction;
use petgraph::algo::toposort;
use petgraph::stable_graph::NodeIndex;
use petgraph::unionfind::UnionFind;
use petgraph::visit::EdgeRef;

use super::super::defer::DeferInfo;
use super::super::shared_path::SharedPathNode;
use super::FETCH_COST;
use super::FetchGraph;
use super::FetchGroupKind;
use super::pipelining_factor;
use super::selection_builder::SelectionEntry;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::operation::DirectiveList;
use crate::operation::FieldSelection;
use crate::operation::HasSelectionKey;
use crate::operation::InlineFragment;
use crate::operation::InlineFragmentSelection;
use crate::operation::Selection;
use crate::operation::SelectionId;
use crate::operation::SelectionKey;
use crate::operation::SelectionMap;
use crate::operation::SelectionSet;
use crate::operation::TYPENAME_FIELD;
use crate::operation::VariableCollector;
use crate::query_graph::QueryGraph;
use crate::query_graph::graph_path::operation::OpGraphPathContext;
use crate::query_graph::graph_path::operation::OpPathElement;
use crate::query_plan::DeferNode;
use crate::query_plan::DeferredDeferBlock;
use crate::query_plan::DeferredDependency;
use crate::query_plan::FetchDataPathElement;
use crate::query_plan::FetchDataRewrite;
use crate::query_plan::NodeId;
use crate::query_plan::PlanNode;
use crate::query_plan::PrimaryDeferBlock;
use crate::query_plan::QueryPlanCost;
use crate::query_plan::conditions::ConditionKind;
use crate::query_plan::conditions::Conditions;
use crate::query_plan::conditions::remove_conditions_from_selection_set;
use crate::query_plan::fetch_dependency_graph::FetchIdGenerator;
use crate::query_plan::fetch_dependency_graph::compute_input_rewrites_on_key_fetch;
use crate::query_plan::fetch_dependency_graph::operation_for_entities_fetch;
use crate::query_plan::fetch_dependency_graph::operation_for_query_fetch;
use crate::query_plan::fetch_dependency_graph::wrap_input_selections;
use crate::query_plan::fetch_dependency_graph_processor::to_valid_graphql_name;
use crate::query_plan::query_planner::GreedyMerge;
use crate::query_plan::query_planner::SubgraphOperationCompression;
use crate::query_plan::requires_selection;
use crate::query_plan::serializable_document::SerializableDocument;
use crate::schema::ValidFederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::INTROSPECTION_TYPENAME_FIELD_NAME;
use crate::schema::position::SchemaRootDefinitionKind;

/// Everything plan generation needs from the surrounding operation.
pub(crate) struct PlanBuildContext<'a> {
    pub(crate) supergraph_schema: &'a ValidFederationSchema,
    pub(crate) query_graph: &'a Arc<QueryGraph>,
    pub(crate) root_kind: SchemaRootDefinitionKind,
    pub(crate) variable_definitions: &'a [Node<VariableDefinition>],
    pub(crate) operation_directives: &'a DirectiveList,
    pub(crate) operation_name: &'a Option<Name>,
    pub(crate) operation_compression: &'a mut SubgraphOperationCompression,
    /// Numbers generated subgraph operations (`{name}__{subgraph}__{n}`).
    pub(crate) operation_counter: u32,
    /// Numbers fetch nodes referenced by deferred blocks' `depends`; spans
    /// the whole plan so per-field mutation planning cannot collide ids.
    pub(crate) fetch_id_counter: u64,
    /// Draws the id of each node in the plan, from ids shared by the whole plan.
    pub(crate) fetch_id_generator: Arc<FetchIdGenerator>,
    /// When true, generated subgraph operations skip document validation
    /// and selection-set validation (valid by construction).
    pub(crate) skip_validation: bool,
    /// Set for the greedy strategy: group compatible entity fetches by step
    /// before scheduling batches according to their own dependencies.
    /// The value picks each fetch's batching step.
    pub(crate) steps: Option<GreedyMerge>,
}

/// Per-node metadata for materializing one plan's slice of the graph (the
/// whole graph, the primary part, or one deferred block).
struct PlanScope<'a> {
    /// Pipeline depth per node over the whole graph, for cost scaling.
    depth: &'a [u32],
    /// Fetch IDs for defer dependency tracking.
    fetch_ids: Option<&'a HashMap<NodeIndex, u64>>,
}

#[derive(Default)]
struct MaterializeCache {
    rebased_inputs:
        hashbrown::HashMap<(Name, usize), (CompositeTypeDefinitionPosition, SelectionSet)>,
    interface_object_types: hashbrown::HashMap<(usize, Name), bool>,
}

impl MaterializeCache {
    fn get_or_rebase_input(
        &mut self,
        supergraph_schema: &ValidFederationSchema,
        source_type_name: &Name,
        conditions: &Arc<SelectionSet>,
    ) -> Result<&(CompositeTypeDefinitionPosition, SelectionSet), FederationError> {
        let cond_ptr = Arc::as_ptr(conditions) as usize;
        let key = (source_type_name.clone(), cond_ptr);
        if !self.rebased_inputs.contains_key(&key) {
            let input_type: CompositeTypeDefinitionPosition =
                supergraph_schema.get_type(source_type_name)?.try_into()?;
            let mut input_sel =
                SelectionSet::for_composite_type(supergraph_schema.clone(), input_type.clone());
            input_sel.add_selection_set(conditions)?;
            self.rebased_inputs
                .insert(key.clone(), (input_type, input_sel));
        }
        Ok(&self.rebased_inputs[&key])
    }

    fn is_interface_object_type(
        &mut self,
        schema: &ValidFederationSchema,
        type_pos: &CompositeTypeDefinitionPosition,
    ) -> Result<bool, FederationError> {
        let schema_ptr = std::ptr::from_ref(schema) as usize;
        let key = (schema_ptr, type_pos.type_name().clone());
        if let Some(&cached) = self.interface_object_types.get(&key) {
            return Ok(cached);
        }
        let is_iface_obj = schema.is_interface_object_type(type_pos.clone().into())?;
        self.interface_object_types.insert(key, is_iface_obj);
        Ok(is_iface_obj)
    }
}

fn is_plain_typename(selection: &Selection) -> bool {
    matches!(
        selection,
        Selection::Field(field)
            if field.field.name() == &*INTROSPECTION_TYPENAME_FIELD_NAME
                && field.field.alias.is_none()
                && field.field.directives.is_empty()
    )
}

fn wrap_supergraph_input_selections(
    supergraph_schema: &ValidFederationSchema,
    wrapping_type: &CompositeTypeDefinitionPosition,
    selections: SelectionSet,
    context: &OpGraphPathContext,
) -> SelectionSet {
    if context.is_empty() {
        let fragment = InlineFragment {
            schema: supergraph_schema.clone(),
            parent_type_position: wrapping_type.clone(),
            type_condition_position: Some(wrapping_type.clone()),
            directives: Default::default(),
            selection_id: SelectionId::new(),
        };
        let selection = InlineFragmentSelection::new(fragment, selections);
        return SelectionSet::from_selection(wrapping_type.clone(), selection.into());
    }
    wrap_input_selections(supergraph_schema, wrapping_type, selections, context)
}

/// Stamp a fetch ID on the innermost FetchNode: bare, Flatten-wrapped, or
/// gated behind variable @skip/@include Condition wrappers.
fn stamp_fetch_id(plan_node: &mut PlanNode, id: u64) {
    match plan_node {
        PlanNode::Fetch(fetch) => {
            fetch.id = Some(id);
        }
        PlanNode::Flatten(flatten) => {
            for member in &mut flatten.members {
                member.fetch.id = Some(id);
            }
        }
        PlanNode::Condition(condition) => {
            if let Some(node) = condition.if_clause.as_deref_mut() {
                stamp_fetch_id(node, id);
            }
            if let Some(node) = condition.else_clause.as_deref_mut() {
                stamp_fetch_id(node, id);
            }
        }
        _ => {}
    }
}

/// Whether a node with `defer_ref` is planned in the block for `label` or in
/// a block nested inside it.
fn is_within_defer_block<'a>(
    defer_info: &'a DeferInfo,
    mut defer_ref: Option<&'a str>,
    label: &str,
) -> bool {
    while let Some(current) = defer_ref {
        if current == label {
            return true;
        }
        defer_ref = defer_info
            .blocks
            .get(current)
            .and_then(|block| block.parent_label.as_deref());
    }
    false
}

/// Which wavefront fetch's branch a fetch belongs to: the one wavefront
/// fetch it depends on (by position in the wavefront), or none when it
/// depends on several.
#[derive(Clone, Copy, PartialEq)]
enum BranchAssignment {
    Branch(usize),
    Shared,
}

struct BatchSchedule {
    parents: Vec<Vec<usize>>,
    levels: Vec<u32>,
    plans: Vec<Option<PlanNode>>,
}

impl BatchSchedule {
    fn plan(&mut self, nodes: &[usize], ids: &FetchIdGenerator) -> Option<PlanNode> {
        let positions: HashMap<_, _> = nodes.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let mut parts = UnionFind::new(nodes.len());
        for (i, &node) in nodes.iter().enumerate() {
            for parent in &self.parents[node] {
                if let Some(&j) = positions.get(parent) {
                    parts.union(i, j);
                }
            }
        }
        let mut components: IndexMap<_, Vec<_>> = IndexMap::new();
        for (i, &node) in nodes.iter().enumerate() {
            components.entry(parts.find_mut(i)).or_default().push(node);
        }
        let mut parallel = Vec::new();
        for component in components.into_values() {
            if let Some(plan) = self.plan_component(&component, ids) {
                push_into_parallel(&mut parallel, plan);
            }
        }
        reduce_parallel(parallel, ids)
    }

    fn plan_component(&mut self, nodes: &[usize], ids: &FetchIdGenerator) -> Option<PlanNode> {
        let level = nodes.iter().map(|&n| self.levels[n]).min()?;
        let (wavefront, rest): (Vec<_>, Vec<_>) = nodes
            .iter()
            .copied()
            .partition(|&n| self.levels[n] == level);
        let mut assignments: HashMap<_, _> = wavefront
            .iter()
            .enumerate()
            .map(|(i, &node)| (node, BranchAssignment::Branch(i)))
            .collect();
        for &node in &rest {
            let assignment = self.parents[node]
                .iter()
                .filter_map(|parent| assignments.get(parent).copied())
                .reduce(|a, b| if a == b { a } else { BranchAssignment::Shared });
            assignments.insert(node, assignment.unwrap_or(BranchAssignment::Shared));
        }
        let shared_level = rest
            .iter()
            .filter(|node| assignments[node] == BranchAssignment::Shared)
            .map(|&node| self.levels[node])
            .min();
        let mut branches = vec![Vec::new(); wavefront.len()];
        let mut after = Vec::new();
        for node in rest {
            match assignments[&node] {
                BranchAssignment::Branch(i)
                    if shared_level.is_none_or(|level| self.levels[node] < level) =>
                {
                    branches[i].push(node);
                }
                _ => after.push(node),
            }
        }
        let mut parallel = Vec::new();
        for (node, branch) in wavefront.into_iter().zip(branches) {
            let mut sequence = Vec::new();
            if let Some(plan) = self.plans[node].take() {
                push_into_sequence(&mut sequence, plan);
            }
            if let Some(plan) = self.plan(&branch, ids) {
                push_into_sequence(&mut sequence, plan);
            }
            if let Some(plan) = reduce_sequence(sequence, ids) {
                push_into_parallel(&mut parallel, plan);
            }
        }
        let mut sequence = Vec::new();
        if let Some(plan) = reduce_parallel(parallel, ids) {
            push_into_sequence(&mut sequence, plan);
        }
        if let Some(plan) = self.plan(&after, ids) {
            push_into_sequence(&mut sequence, plan);
        }
        reduce_sequence(sequence, ids)
    }
}

/// Push onto a Sequence child list, splicing a nested Sequence's children
/// in rather than nesting it.
fn push_into_sequence(nodes: &mut Vec<PlanNode>, plan_node: PlanNode) {
    match plan_node {
        PlanNode::Sequence(inner) => nodes.extend(inner.nodes),
        other => nodes.push(other),
    }
}

/// Push onto a Parallel child list, splicing a nested Parallel's children
/// in rather than nesting it.
fn push_into_parallel(nodes: &mut Vec<PlanNode>, plan_node: PlanNode) {
    match plan_node {
        PlanNode::Parallel(inner) => nodes.extend(inner.nodes),
        other => nodes.push(other),
    }
}

/// None for no nodes, the node itself for one, a SequenceNode otherwise.
fn reduce_sequence(mut nodes: Vec<PlanNode>, ids: &FetchIdGenerator) -> Option<PlanNode> {
    match nodes.len() {
        0 => None,
        1 => nodes.pop(),
        _ => Some(PlanNode::Sequence(crate::query_plan::SequenceNode {
            nodes,
            node_id: NodeId(ids.next_id()),
        })),
    }
}

/// None for no nodes, the node itself for one, a ParallelNode otherwise.
fn reduce_parallel(mut nodes: Vec<PlanNode>, ids: &FetchIdGenerator) -> Option<PlanNode> {
    match nodes.len() {
        0 => None,
        1 => nodes.pop(),
        _ => Some(PlanNode::Parallel(crate::query_plan::ParallelNode {
            nodes,
            node_id: NodeId(ids.next_id()),
        })),
    }
}

impl FetchGraph {
    /// Generate a PlanNode tree from the winning fetch graph, wrapped in a
    /// DeferNode when defer info is provided. Each fetch starts at its level,
    /// one past its latest parent, so the plan's depth equals the graph's
    /// critical path. Disconnected parts run in Parallel and never wait on
    /// each other.
    pub(crate) fn to_query_plan_with_defer(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        defer_info: Option<&DeferInfo>,
    ) -> Result<(Option<PlanNode>, QueryPlanCost), FederationError> {
        let depth = self.pipeline_depths()?;

        // Deterministic (dependency-order) node listing; acyclicity was
        // already checked by pipeline_depths.
        let sorted = toposort(&self.graph, None)
            .map_err(|_| FederationError::internal("cycle in FetchGraph"))?;
        if sorted.is_empty() {
            return Ok((None, 0.0));
        }

        // A Defer wrapper is needed whenever the operation has @defer
        // blocks, even if no fetch node carries a defer_ref: a deferred
        // selection whose data rides the primary fetches still needs a
        // data-only block so the router delivers it as a separate chunk.
        let has_defer_blocks = defer_info.is_some_and(|di| !di.blocks.is_empty());
        let mut cache = MaterializeCache::default();

        if !has_defer_blocks {
            return self.plan_for_nodes(ctx, &sorted, &depth, None, &mut cache);
        }

        let defer_info = defer_info.unwrap();

        // Partition nodes by defer_ref.
        let mut primary_nodes: Vec<NodeIndex> = Vec::new();
        let mut deferred_nodes: IndexMap<String, Vec<NodeIndex>> = IndexMap::new();
        for &node_idx in &sorted {
            match &self.graph[node_idx].defer_ref {
                None => primary_nodes.push(node_idx),
                Some(label) => {
                    deferred_nodes
                        .entry(label.clone())
                        .or_default()
                        .push(node_idx);
                }
            }
        }

        // Assign fetch IDs to nodes that parent a node with a different
        // defer_ref (None->Some and Some->Some alike), covering
        // primary-to-deferred and deferred-to-nested-deferred edges.
        let mut node_fetch_ids: HashMap<NodeIndex, u64> = HashMap::new();
        for &node_idx in &sorted {
            let this_defer = self.graph[node_idx].defer_ref.as_deref();
            for edge in self.graph.edges_directed(node_idx, Direction::Outgoing) {
                let child_defer = self.graph[edge.target()].defer_ref.as_deref();
                if child_defer != this_defer {
                    node_fetch_ids.entry(node_idx).or_insert_with(|| {
                        let id = ctx.fetch_id_counter;
                        ctx.fetch_id_counter += 1;
                        id
                    });
                    break;
                }
            }
        }

        // Every label in the operation gets a block, even with no fetch
        // nodes of its own: data riding an enclosing fetch still needs a
        // data-only block (node: None). Labels with fetch nodes come first,
        // in operation order; node-less labels are appended in sorted order.
        let all_labels: Vec<String> = {
            let mut labels: Vec<String> = deferred_nodes.keys().cloned().collect();
            // Synthesized labels follow operation order, so sibling blocks
            // are emitted in the order the client wrote them.
            labels.sort_by_key(|label| {
                defer_info
                    .client_labels
                    .get_index_of(label.as_str())
                    .unwrap_or(usize::MAX)
            });
            let mut node_less: Vec<&String> = defer_info
                .blocks
                .keys()
                .filter(|label| !deferred_nodes.contains_key(*label))
                .collect();
            node_less.sort();
            labels.extend(node_less.into_iter().cloned());
            labels
        };
        let top_level_labels: Vec<String> = all_labels
            .iter()
            .filter(|label| {
                defer_info
                    .blocks
                    .get(label.as_str())
                    .and_then(|bi| bi.parent_label.as_ref())
                    .is_none()
            })
            .cloned()
            .collect();

        // Build child label index: parent_label -> [child_labels]
        let mut children_of: HashMap<String, Vec<String>> = HashMap::new();
        for label in &all_labels {
            if let Some(parent) = defer_info
                .blocks
                .get(label.as_str())
                .and_then(|bi| bi.parent_label.as_ref())
            {
                children_of
                    .entry(parent.clone())
                    .or_default()
                    .push(label.clone());
            }
        }

        // Build primary plan.
        let (primary_plan, total_cost) = self.plan_for_nodes(
            ctx,
            &primary_nodes,
            &depth,
            Some(&node_fetch_ids),
            &mut cache,
        )?;

        // Recursively build deferred blocks.
        let deferred_blocks = self.build_deferred_blocks(
            ctx,
            &top_level_labels,
            &deferred_nodes,
            defer_info,
            &node_fetch_ids,
            &children_of,
            &depth,
            &mut cache,
        )?;

        let primary_sub_selection = defer_info
            .primary_sub_selection
            .as_deref()
            .map(|s| s.to_owned());

        let defer_node = PlanNode::Defer(DeferNode {
            primary: PrimaryDeferBlock {
                sub_selection: primary_sub_selection,
                node: primary_plan.map(Box::new),
            },
            deferred: deferred_blocks,
            node_id: NodeId(ctx.fetch_id_generator.next_id()),
        });

        Ok((Some(defer_node), total_cost))
    }

    /// Build a plan for a subset of nodes (the whole graph, the primary
    /// part, or one deferred block's nodes). Parents outside the subset are
    /// treated as already satisfied; they execute in an enclosing or
    /// earlier defer block.
    fn plan_for_nodes(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        nodes: &[NodeIndex],
        depth: &[u32],
        fetch_ids: Option<&HashMap<NodeIndex, u64>>,
        cache: &mut MaterializeCache,
    ) -> Result<(Option<PlanNode>, QueryPlanCost), FederationError> {
        if nodes.is_empty() {
            return Ok((None, 0.0));
        }

        // Top-level mutation fields execute serially, but root groups are
        // merged per subgraph, so their interleaving is no longer
        // representable. The entry point plans one top-level field per
        // search, which keeps this to a single root group; fail loudly
        // rather than parallelize if that assumption is ever violated.
        if ctx.root_kind != SchemaRootDefinitionKind::Query {
            let root_groups = nodes.iter().filter(|n| depth[n.index()] == 0).count();
            if root_groups > 1 {
                return Err(FederationError::internal(format!(
                    "cannot order {} root fetch groups under a {} operation",
                    root_groups, ctx.root_kind,
                )));
            }
        }

        let scope = PlanScope { depth, fetch_ids };
        let mut cost: QueryPlanCost = 0.0;
        if let Some(merge) = ctx.steps {
            let plan = self.plan_by_step(ctx, nodes, merge, &scope, &mut cost, cache)?;
            return Ok((plan, cost));
        }

        let members: HashSet<NodeIndex> = nodes.iter().copied().collect();

        // Levels count only parents inside this subset; parents outside it
        // run in an enclosing or earlier defer block. `nodes` is in
        // dependency order, so every member parent already has a level.
        let mut levels: HashMap<NodeIndex, u32> = HashMap::with_capacity(nodes.len());
        for &node in nodes {
            let mut level = 0;
            for edge in self.graph.edges_directed(node, Direction::Incoming) {
                let parent = edge.source();
                if !members.contains(&parent) {
                    continue;
                }
                let parent_level = levels.get(&parent).ok_or_else(|| {
                    FederationError::internal("fetch groups are not in dependency order")
                })?;
                level = level.max(parent_level + 1);
            }
            levels.insert(node, level);
        }

        let plan = self.plan_by_level(ctx, nodes, &levels, &scope, &mut cost, cache)?;
        Ok((plan, cost))
    }

    /// Recursively build `DeferredDeferBlock`s for a set of labels; a label
    /// with children (nested @defer) wraps its fetch nodes and child blocks
    /// in a nested `DeferNode`.
    #[allow(clippy::too_many_arguments)]
    fn build_deferred_blocks(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        labels: &[String],
        deferred_nodes: &IndexMap<String, Vec<NodeIndex>>,
        defer_info: &DeferInfo,
        node_fetch_ids: &HashMap<NodeIndex, u64>,
        children_of: &HashMap<String, Vec<String>>,
        depth: &[u32],
        cache: &mut MaterializeCache,
    ) -> Result<Vec<DeferredDeferBlock>, FederationError> {
        let mut blocks: Vec<DeferredDeferBlock> = Vec::new();

        for label in labels {
            // A label with no fetch nodes (data rides an enclosing fetch)
            // is emitted with node: None; the router delivers the chunk
            // from already-fetched data via the block's sub_selection.
            let nodes = deferred_nodes.get(label).map(Vec::as_slice).unwrap_or(&[]);
            let block_info = defer_info.blocks.get(label.as_str());
            let child_labels = children_of.get(label);

            // Dependencies: parent-scope nodes feeding this label's nodes.
            // Parents planned inside this block only run once it starts, so
            // waiting on them would hold the block until the enclosing
            // primary finishes.
            let mut depends: Vec<DeferredDependency> = Vec::new();
            for &deferred_idx in nodes {
                for edge in self.graph.edges_directed(deferred_idx, Direction::Incoming) {
                    let parent_idx = edge.source();
                    if is_within_defer_block(
                        defer_info,
                        self.graph[parent_idx].defer_ref.as_deref(),
                        label,
                    ) {
                        continue;
                    }
                    if let Some(&fetch_id) = node_fetch_ids.get(&parent_idx)
                        && !depends.iter().any(|d| d.id == fetch_id.to_string())
                    {
                        depends.push(DeferredDependency {
                            id: fetch_id.to_string(),
                        });
                    }
                }
            }

            let query_path = block_info
                .map(|bi| bi.query_path.clone())
                .unwrap_or_default();

            // Planning labels are normalization-synthesized; emit the
            // client-visible label they stand for (None when the client
            // left the @defer unlabeled).
            let visible_label = defer_info
                .client_labels
                .get(label.as_str())
                .cloned()
                .flatten();

            let node_plan = if let Some(child_labels) = child_labels
                && !child_labels.is_empty()
            {
                let (inner_plan, _cost) =
                    self.plan_for_nodes(ctx, nodes, depth, Some(node_fetch_ids), cache)?;
                let inner_deferred = self.build_deferred_blocks(
                    ctx,
                    child_labels,
                    deferred_nodes,
                    defer_info,
                    node_fetch_ids,
                    children_of,
                    depth,
                    cache,
                )?;

                // The nested DeferNode's primary carries the block's own
                // (non-deferred) content; the deferred children re-select
                // their pieces via their blocks.
                let nested_defer = PlanNode::Defer(DeferNode {
                    primary: PrimaryDeferBlock {
                        sub_selection: block_info
                            .and_then(|bi| bi.sub_selection.as_deref())
                            .map(|s| s.to_owned()),
                        node: inner_plan.map(Box::new),
                    },
                    deferred: inner_deferred,
                    node_id: NodeId(ctx.fetch_id_generator.next_id()),
                });
                Some(Box::new(nested_defer))
            } else if nodes.is_empty() {
                None
            } else {
                // Leaf blocks still stamp assigned ids: a sibling block can
                // depend on a fetch planned here.
                let (deferred_plan, _cost) =
                    self.plan_for_nodes(ctx, nodes, depth, Some(node_fetch_ids), cache)?;
                deferred_plan.map(Box::new)
            };

            // For nested DeferNodes, sub_selection was consumed above;
            // leaf blocks use it directly.
            let sub_selection = if child_labels.is_some_and(|c| !c.is_empty()) {
                None
            } else {
                block_info
                    .and_then(|bi| bi.sub_selection.as_deref())
                    .map(|s| s.to_owned())
            };

            blocks.push(DeferredDeferBlock {
                depends,
                label: visible_label,
                query_path,
                sub_selection,
                node: node_plan,
            });
        }

        Ok(blocks)
    }

    /// Group batchable fetches to one subgraph at one step as siblings,
    /// then schedule each group after its own dependencies. The batch pass
    /// can send each group as one request without making unrelated groups
    /// wait for a whole step to finish.
    fn plan_by_step(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        nodes: &[NodeIndex],
        merge: GreedyMerge,
        scope: &PlanScope<'_>,
        cost: &mut QueryPlanCost,
        cache: &mut MaterializeCache,
    ) -> Result<Option<PlanNode>, FederationError> {
        let node_steps = self.steps(nodes, merge);
        let mut batches = IndexMap::new();
        let mut groups: Vec<Vec<PlanNode>> = Vec::new();
        let mut group_for_node = HashMap::with_capacity(nodes.len());
        let mut group_steps = Vec::new();
        for (&node, &step) in nodes.iter().zip(&node_steps) {
            let plan = self.materialize(ctx, node, scope, cost, cache)?;
            let subgraph = plan
                .as_ref()
                .and_then(crate::query_plan::entity_batch::batchable_subgraph);
            let next = groups.len();
            let group = match subgraph {
                Some(subgraph) => *batches.entry((step, subgraph)).or_insert(next),
                None => next,
            };
            if group == next {
                groups.push(Vec::new());
                group_steps.push(step);
            }
            if let Some(plan) = plan {
                groups[group].push(plan);
            }
            group_for_node.insert(node, group);
        }
        let mut parents = vec![Vec::new(); groups.len()];
        for &node in nodes {
            let child = group_for_node[&node];
            for edge in self.graph.edges_directed(node, Direction::Incoming) {
                if let Some(&parent) = group_for_node.get(&edge.source()) {
                    parents[child].push(parent);
                }
            }
        }
        let mut order: Vec<_> = (0..groups.len()).collect();
        order.sort_by_key(|&group| group_steps[group]);
        let mut levels = vec![0; groups.len()];
        for &group in &order {
            parents[group].sort_unstable();
            parents[group].dedup();
            levels[group] = parents[group]
                .iter()
                .map(|&parent| levels[parent] + 1)
                .max()
                .unwrap_or(0);
        }
        let mut schedule = BatchSchedule {
            parents,
            levels,
            plans: groups
                .into_iter()
                .map(|group| reduce_parallel(group, &ctx.fetch_id_generator))
                .collect(),
        };
        Ok(schedule.plan(&order, &ctx.fetch_id_generator))
    }

    /// Plan `nodes` so each fetch starts at its level, the length of its
    /// longest chain of parents within the subset. Disconnected parts run in
    /// Parallel, so unrelated branches never wait on each other, and the
    /// plan's depth equals the fetch graph's critical path.
    fn plan_by_level(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        nodes: &[NodeIndex],
        levels: &HashMap<NodeIndex, u32>,
        scope: &PlanScope<'_>,
        cost: &mut QueryPlanCost,
        cache: &mut MaterializeCache,
    ) -> Result<Option<PlanNode>, FederationError> {
        let mut parallel = Vec::new();
        for component in self.connected_components(nodes) {
            if let Some(plan_node) =
                self.plan_component(ctx, &component, levels, scope, cost, cache)?
            {
                push_into_parallel(&mut parallel, plan_node);
            }
        }
        Ok(reduce_parallel(parallel, &ctx.fetch_id_generator))
    }

    /// Run a connected part's wavefront (its lowest-level fetches), each
    /// followed by its branch, then plan the rest after them all. See
    /// `assign_branches` for which fetches go in a branch.
    fn plan_component(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        component: &[NodeIndex],
        levels: &HashMap<NodeIndex, u32>,
        scope: &PlanScope<'_>,
        cost: &mut QueryPlanCost,
        cache: &mut MaterializeCache,
    ) -> Result<Option<PlanNode>, FederationError> {
        let wavefront_level = component
            .iter()
            .map(|node| levels[node])
            .min()
            .unwrap_or_default();
        let (wavefront, rest): (Vec<NodeIndex>, Vec<NodeIndex>) = component
            .iter()
            .partition(|node| levels[*node] == wavefront_level);
        let (branches, after) = self.assign_branches(&wavefront, &rest, levels);

        let mut parallel = Vec::new();
        for (&wavefront_node, branch) in wavefront.iter().zip(&branches) {
            let mut sequence = Vec::new();
            if let Some(plan_node) = self.materialize(ctx, wavefront_node, scope, cost, cache)? {
                push_into_sequence(&mut sequence, plan_node);
            }
            if let Some(plan_node) = self.plan_by_level(ctx, branch, levels, scope, cost, cache)? {
                push_into_sequence(&mut sequence, plan_node);
            }
            if let Some(plan_node) = reduce_sequence(sequence, &ctx.fetch_id_generator) {
                push_into_parallel(&mut parallel, plan_node);
            }
        }

        let mut sequence = Vec::new();
        if let Some(plan_node) = reduce_parallel(parallel, &ctx.fetch_id_generator) {
            push_into_sequence(&mut sequence, plan_node);
        }
        if let Some(plan_node) = self.plan_by_level(ctx, &after, levels, scope, cost, cache)? {
            push_into_sequence(&mut sequence, plan_node);
        }
        Ok(reduce_sequence(sequence, &ctx.fetch_id_generator))
    }

    /// Assign each fetch after the wavefront to the branch of the one
    /// wavefront fetch it depends on, or run it after every branch.
    ///
    /// ```text
    /// fetches:  w1 -> p1 -> p2    w2 -> q1    p1, q1 -> s
    /// plan:     Parallel(w1 -> p1, w2 -> q1) -> Parallel(s, p2)
    /// ```
    ///
    /// `s` needs both wavefront fetches, so it is shared. Branches stop
    /// below its level, so `p2` waits for the join rather than delaying it.
    fn assign_branches(
        &self,
        wavefront: &[NodeIndex],
        rest: &[NodeIndex],
        levels: &HashMap<NodeIndex, u32>,
    ) -> (Vec<Vec<NodeIndex>>, Vec<NodeIndex>) {
        // `rest` is in dependency order, so a fetch's parents in the part
        // are assigned before it is. Parents outside the part are already
        // done and do not constrain it.
        let mut assignments: HashMap<NodeIndex, BranchAssignment> = wavefront
            .iter()
            .enumerate()
            .map(|(i, node)| (*node, BranchAssignment::Branch(i)))
            .collect();
        for &node in rest {
            let mut assignment = None;
            for edge in self.graph.edges_directed(node, Direction::Incoming) {
                let Some(&parent) = assignments.get(&edge.source()) else {
                    continue;
                };
                assignment = match assignment {
                    None => Some(parent),
                    Some(current) if current == parent => Some(current),
                    Some(_) => Some(BranchAssignment::Shared),
                };
            }
            assignments.insert(node, assignment.unwrap_or(BranchAssignment::Shared));
        }

        let first_shared_level = rest
            .iter()
            .filter(|node| assignments[*node] == BranchAssignment::Shared)
            .map(|node| levels[node])
            .min();
        let mut branches = vec![Vec::new(); wavefront.len()];
        let mut after = Vec::new();
        for &node in rest {
            match assignments[&node] {
                BranchAssignment::Branch(i)
                    if first_shared_level.is_none_or(|shared| levels[&node] < shared) =>
                {
                    branches[i].push(node);
                }
                _ => after.push(node),
            }
        }
        (branches, after)
    }

    /// Weakly connected parts of `nodes` over the edges between them. Parts,
    /// and the nodes within each part, keep `nodes` order.
    fn connected_components(&self, nodes: &[NodeIndex]) -> Vec<Vec<NodeIndex>> {
        let position: HashMap<NodeIndex, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, node)| (*node, i))
            .collect();
        let mut parts = UnionFind::new(nodes.len());
        for (i, node) in nodes.iter().enumerate() {
            for edge in self.graph.edges_directed(*node, Direction::Outgoing) {
                if let Some(&j) = position.get(&edge.target()) {
                    parts.union(i, j);
                }
            }
        }

        // Keyed by each part's representative, in order of the part's first
        // node, so the plan keeps a stable order.
        let mut components: IndexMap<usize, Vec<NodeIndex>> = IndexMap::new();
        for (i, node) in nodes.iter().enumerate() {
            components.entry(parts.find_mut(i)).or_default().push(*node);
        }
        components.into_values().collect()
    }

    /// Materialize one node, adding its pipelined cost and its defer fetch
    /// ID.
    fn materialize(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        node_idx: NodeIndex,
        scope: &PlanScope<'_>,
        cost: &mut QueryPlanCost,
        cache: &mut MaterializeCache,
    ) -> Result<Option<PlanNode>, FederationError> {
        Ok(self
            .node_to_plan_node(ctx, node_idx, cache)?
            .map(|(mut plan_node, node_cost)| {
                *cost += node_cost * pipelining_factor(scope.depth[node_idx.index()]);
                // Fetch IDs are used for defer dependency tracking.
                if let Some(&fetch_id) = scope.fetch_ids.and_then(|ids| ids.get(&node_idx)) {
                    stamp_fetch_id(&mut plan_node, fetch_id);
                }
                plan_node
            }))
    }

    /// Convert a single FetchGraph node into a PlanNode.
    fn node_to_plan_node(
        &self,
        ctx: &mut PlanBuildContext<'_>,
        node_idx: NodeIndex,
        cache: &mut MaterializeCache,
    ) -> Result<Option<(PlanNode, QueryPlanCost)>, FederationError> {
        let node = &self.graph[node_idx];
        let is_entity = matches!(node.kind, FetchGroupKind::Entity { .. });
        // Entity fetches resolve through _entities on the subgraph's Query
        // root regardless of the surrounding operation; a root hop carries
        // its own kind.
        let node_root_kind = match &node.kind {
            FetchGroupKind::Entity { .. } => SchemaRootDefinitionKind::Query,
            FetchGroupKind::Root { .. } => ctx.root_kind,
            FetchGroupKind::RootHop { root_kind, .. } => *root_kind,
        };
        let subgraph_schema = ctx.query_graph.schema_by_source(&node.subgraph)?;

        // Parent type for the selection set; selections are materialized
        // against the subgraph schema (add_at_path rebases supergraph
        // OpPathElements onto it).
        let parent_type: CompositeTypeDefinitionPosition = match &node.kind {
            FetchGroupKind::Root { root_type } | FetchGroupKind::RootHop { root_type, .. } => {
                root_type.clone()
            }
            FetchGroupKind::Entity { .. } => subgraph_schema
                .entity_type()?
                .ok_or_else(|| {
                    FederationError::internal(format!(
                        "Subgraph `{}` has no entities defined",
                        node.subgraph
                    ))
                })?
                .into(),
        };

        // 1. Materialize selection from the builder.
        let selection_set = materialize_selection_entries(
            subgraph_schema,
            &parent_type,
            node.selection_builder.entries(),
        )?;

        if selection_set.selections.is_empty() {
            return Ok(None);
        }

        let selection_cost = selection_set.cost(1.0);
        let node_cost = FETCH_COST + selection_cost;

        // Group-level @skip/@include: when every selection is gated by the
        // shared variable conditions, hoist them out of the operation and
        // gate the fetch itself (ConditionNodes below). Execution can then
        // skip the fetch entirely. Unlike the reference planner, no
        // handled-conditions set is threaded through: descendants are
        // sequenced after their parent rather than nested inside its
        // ConditionNode, so every node self-gates.
        let group_conditions = common_selection_conditions(&selection_set)?;
        if let Conditions::Boolean(false) = group_conditions {
            return Ok(None);
        }

        // 2. Finalize selection: strip conditions, flatten, add __typename
        //    and aliases.
        let (finalized_selection, output_rewrites) = Self::finalize_selection(
            &selection_set,
            &group_conditions,
            is_entity,
            &parent_type,
            subgraph_schema,
            ctx.variable_definitions,
            ctx.skip_validation,
        )?;

        // 3. Materialize entity inputs from incoming edges.
        let (requires_selection, input_rewrites) = if is_entity {
            let (sel, rewrites) = self.materialize_entity_inputs(
                ctx,
                node_idx,
                subgraph_schema,
                &parent_type,
                &group_conditions,
                cache,
            )?;
            // Without representations the router can fetch nothing; an
            // entity group reachable only through input-less edges is an
            // upstream bug, not a plannable fetch.
            if sel.selections.is_empty() {
                return Err(FederationError::internal(format!(
                    "entity fetch group for subgraph {} has no representation inputs",
                    node.subgraph,
                )));
            }
            (Some(sel), rewrites)
        } else {
            (None, Vec::new())
        };

        // 4. Collect variable definitions narrowed to those actually used.
        let (variable_definitions, variable_usages) = Self::collect_used_variable_definitions(
            &node.context_variables,
            ctx.variable_definitions,
            ctx.operation_directives,
            &finalized_selection,
        );

        // 5. Build the subgraph operation.
        let op_name = ctx
            .operation_name
            .as_ref()
            .map(|name| {
                let c = ctx.operation_counter;
                ctx.operation_counter += 1;
                let subgraph = to_valid_graphql_name(&node.subgraph).unwrap_or("".into());
                Name::new(&format!("{name}__{subgraph}__{c}"))
                    .map_err(|e| FederationError::internal(e.to_string()))
            })
            .transpose()?;
        let operation = if is_entity {
            operation_for_entities_fetch(
                subgraph_schema,
                finalized_selection,
                variable_definitions,
                ctx.operation_directives,
                &op_name,
            )?
        } else {
            operation_for_query_fetch(
                subgraph_schema,
                node_root_kind,
                finalized_selection,
                variable_definitions,
                ctx.operation_directives,
                &op_name,
            )?
        };
        let operation_document = ctx
            .operation_compression
            .compress(operation, ctx.skip_validation)?;

        // 6. Build requires (trim to the router-expected format).
        let requires = requires_selection
            .as_ref()
            .map(trim_requires)
            .unwrap_or_default();

        let kind = if is_entity {
            crate::query_plan::FetchKind::Entities(crate::query_plan::EntitySelection {
                requires,
                input_rewrites: Arc::new(input_rewrites),
                context_rewrites: node
                    .context_rewrites
                    .iter()
                    .cloned()
                    .map(|r| Arc::new(r.into()))
                    .collect(),
            })
        } else if node.context_rewrites.is_empty() {
            crate::query_plan::FetchKind::Root
        } else {
            return Err(FederationError::internal(format!(
                "root fetch to {} reads context values, which only entity fetches can",
                node.subgraph,
            )));
        };

        // 7. Construct FetchNode. Connector fetches carry the connector's
        // synthetic service name, the same name expansion would have given
        // its virtual subgraph, because the router dispatches fetches to
        // connectors by service name.
        let fetch = crate::query_plan::FetchNode {
            subgraph_name: match &node.connector {
                Some(c) => Arc::from(c.id.synthetic_name()),
                None => node.subgraph.clone(),
            },
            protocol: match &node.connector {
                Some(c) => crate::query_plan::FetchProtocol::Connector {
                    coordinate: c.id.coordinate(),
                },
                None => Default::default(),
            },
            id: None,
            variable_usages,
            kind,
            operation_document: SerializableDocument::from_parsed(operation_document),
            operation_name: op_name,
            operation_kind: node_root_kind.into(),
            output_rewrites,
            node_id: NodeId(ctx.fetch_id_generator.next_id()),
        };

        // 8. Wrap entity/root-hop fetches in FlattenNode.
        let mut plan_node = match &node.kind {
            FetchGroupKind::Entity { merge_at } | FetchGroupKind::RootHop { merge_at, .. } => {
                PlanNode::Flatten(crate::query_plan::FlattenNode::at_path(
                    merge_at.clone(),
                    fetch,
                    NodeId(ctx.fetch_id_generator.next_id()),
                ))
            }
            FetchGroupKind::Root { .. } => PlanNode::Fetch(Box::new(fetch)),
        };

        // 9. Gate the fetch on its hoisted group conditions.
        if let Conditions::Variables(variables) = &group_conditions {
            for (name, kind) in variables.iter() {
                let (if_clause, else_clause) = match kind {
                    ConditionKind::Skip => (None, Some(Box::new(plan_node))),
                    ConditionKind::Include => (Some(Box::new(plan_node)), None),
                };
                plan_node = PlanNode::Condition(Box::new(crate::query_plan::ConditionNode {
                    condition_variable: name.clone(),
                    if_clause,
                    else_clause,
                    node_id: NodeId(ctx.fetch_id_generator.next_id()),
                }));
            }
        }
        Ok(Some((plan_node, node_cost)))
    }

    /// Strip @skip/@include conditions, flatten unnecessary fragments, add
    /// `__typename` on abstract types, and alias non-merging fields.
    ///
    /// Invariant: an entity fetch's top-level inline fragments are never
    /// flattened, only their contents. Each top-level cast must stay the
    /// exact type its representations name in `__typename` (as produced by
    /// the edge inputs and their rewrites, e.g. an @interfaceObject or
    /// @key'ed interface jump), because the subgraph matches
    /// representations to these casts. Flattening can rewrite a fragment's
    /// type condition, say narrowing an interface cast to its runtime
    /// object types, which would desync the operation's entity cases from
    /// the requires/representations built in materialize_entity_inputs.
    fn finalize_selection(
        selection_set: &SelectionSet,
        group_conditions: &Conditions,
        is_entity: bool,
        parent_type: &CompositeTypeDefinitionPosition,
        subgraph_schema: &ValidFederationSchema,
        variable_definitions: &[Node<VariableDefinition>],
        skip_validation: bool,
    ) -> Result<(SelectionSet, Vec<Arc<FetchDataRewrite>>), FederationError> {
        let stripped = remove_conditions_from_selection_set(selection_set, group_conditions)?;
        let stripped = if is_entity {
            drop_covered_condition_fragments_in_casts(&stripped)?
        } else {
            drop_covered_condition_fragments(&stripped)?
        };
        let selection_without_conditions = if is_entity {
            let mut updated_selections: Option<SelectionMap> = None;
            for (idx, selection) in stripped.selections.values().enumerate() {
                let updated = match selection {
                    Selection::InlineFragment(frag_sel) => {
                        let casted = frag_sel.inline_fragment.casted_type();
                        let flattened = frag_sel
                            .selection_set
                            .flatten_unnecessary_fragments(&casted, subgraph_schema)?;
                        if Arc::ptr_eq(&flattened.selections, &frag_sel.selection_set.selections) {
                            None
                        } else {
                            Some(Selection::InlineFragment(Arc::new(
                                InlineFragmentSelection::new(
                                    frag_sel.inline_fragment.clone(),
                                    flattened,
                                ),
                            )))
                        }
                    }
                    _ => None,
                };
                if let Some(updated_sel) = updated {
                    let map = updated_selections.get_or_insert_with(|| {
                        let mut m = SelectionMap::new();
                        for prev in stripped.selections.values().take(idx) {
                            m.insert(prev.clone());
                        }
                        m
                    });
                    map.insert(updated_sel);
                } else if let Some(map) = updated_selections.as_mut() {
                    map.insert(selection.clone());
                }
            }
            match updated_selections {
                None => stripped,
                Some(selections) => SelectionSet {
                    schema: stripped.schema,
                    type_position: stripped.type_position,
                    selections: Arc::new(selections),
                },
            }
        } else {
            stripped.flatten_unnecessary_fragments(parent_type, subgraph_schema)?
        };
        let selection_with_typenames =
            selection_without_conditions.add_typename_field_for_abstract_types(None)?;
        let (finalized_selection, output_rewrites) =
            selection_with_typenames.add_aliases_for_non_merging_fields()?;
        if !skip_validation {
            finalized_selection.validate(variable_definitions)?;
        }
        Ok((finalized_selection, output_rewrites))
    }

    /// Collect entity representation inputs from an entity group's incoming
    /// edges: the merged requires `SelectionSet` plus the `FetchDataRewrite`
    /// entries for typename and alias rewrites.
    fn materialize_entity_inputs(
        &self,
        ctx: &PlanBuildContext<'_>,
        node_idx: NodeIndex,
        subgraph_schema: &ValidFederationSchema,
        parent_type: &CompositeTypeDefinitionPosition,
        group_conditions: &Conditions,
        cache: &mut MaterializeCache,
    ) -> Result<(SelectionSet, Vec<Arc<FetchDataRewrite>>), FederationError> {
        struct GroupedEntityInput {
            input_type: CompositeTypeDefinitionPosition,
            selection_set: SelectionSet,
            first_cond_ptr: usize,
            extra_cond_ptrs: Vec<usize>,
        }

        let node_subgraph = &self.graph[node_idx].subgraph;
        let empty_context = OpGraphPathContext::default();
        let mut grouped: IndexMap<(&Name, &OpGraphPathContext), GroupedEntityInput> =
            IndexMap::default();
        let mut rewrites: Vec<Arc<FetchDataRewrite>> = Vec::new();

        let mut edge_iter = self.graph.edges_directed(node_idx, Direction::Incoming);
        let mut multi_edges = Vec::new();
        let single_edge = match (edge_iter.next(), edge_iter.next()) {
            (None, _) => None,
            (Some(first), None) => Some(first),
            (Some(first), Some(second)) => {
                multi_edges.push(first);
                multi_edges.push(second);
                multi_edges.extend(edge_iter);
                multi_edges.reverse();
                None
            }
        };
        for edge in single_edge.into_iter().chain(multi_edges) {
            for input in &edge.weight().inputs {
                let source_type_name = input.source_type_name();
                let needed_under = input.needed_under().unwrap_or(&empty_context);
                let conditions = input.conditions();
                let cond_ptr = Arc::as_ptr(conditions) as usize;

                match grouped.entry((source_type_name, needed_under)) {
                    indexmap::map::Entry::Occupied(mut occupied) => {
                        let group = occupied.get_mut();
                        if group.first_cond_ptr != cond_ptr
                            && !group.extra_cond_ptrs.contains(&cond_ptr)
                        {
                            let (_, rebased) = cache.get_or_rebase_input(
                                ctx.supergraph_schema,
                                source_type_name,
                                conditions,
                            )?;
                            for sel in rebased.selections.values() {
                                if !is_plain_typename(sel) {
                                    group.selection_set.add_local_selection(sel)?;
                                }
                            }
                            group.extra_cond_ptrs.push(cond_ptr);
                        }
                    }
                    indexmap::map::Entry::Vacant(vacant) => {
                        let (input_type, rebased) = cache.get_or_rebase_input(
                            ctx.supergraph_schema,
                            source_type_name,
                            conditions,
                        )?;
                        vacant.insert(GroupedEntityInput {
                            input_type: input_type.clone(),
                            selection_set: rebased.clone(),
                            first_cond_ptr: cond_ptr,
                            extra_cond_ptrs: Vec::new(),
                        });
                    }
                }

                if let Some(info) = input.rewrite_info() {
                    let dest_schema = if info.dest_subgraph == *node_subgraph {
                        subgraph_schema
                    } else {
                        ctx.query_graph.schema_by_source(&info.dest_subgraph)?
                    };
                    let needs_rewrite = info.dest_type.is_interface_type()
                        || cache.is_interface_object_type(dest_schema, &info.dest_type)?;
                    if needs_rewrite
                        && let Some(r) = compute_input_rewrites_on_key_fetch(
                            source_type_name,
                            &info.dest_type,
                            dest_schema,
                        )?
                    {
                        // An input split between parents carries its rewrites on each part.
                        for rewrite in r {
                            if !rewrites.contains(&rewrite) {
                                rewrites.push(rewrite);
                            }
                        }
                    }
                }
                for (alias, original_name) in input.condition_alias_rewrites() {
                    let rewrite = Arc::new(FetchDataRewrite::KeyRenamer(
                        crate::query_plan::FetchDataKeyRenamer {
                            path: vec![FetchDataPathElement::Key(
                                alias.clone(),
                                Default::default(),
                            )],
                            rename_key_to: original_name.clone(),
                        },
                    ));
                    if !rewrites.contains(&rewrite) {
                        rewrites.push(rewrite);
                    }
                }
            }
        }

        let strip_conditions = matches!(group_conditions, Conditions::Variables(_));
        let selections = if grouped.len() == 1 {
            let ((_, needed_under), group) = grouped.into_iter().next().unwrap();
            let wrapped = wrap_supergraph_input_selections(
                ctx.supergraph_schema,
                &group.input_type,
                group.selection_set,
                needed_under,
            );
            // The fetch is gated on the conditions all its selections are
            // under, so the representation needn't check them again.
            let wrapped = if strip_conditions {
                remove_conditions_from_selection_set(&wrapped, group_conditions)?
            } else {
                wrapped
            };
            let selection_set = drop_covered_condition_fragments_in_casts(&wrapped)?;
            if !ctx.skip_validation {
                selection_set.validate(ctx.variable_definitions)?;
            }
            selection_set.selections
        } else {
            let mut per_type: IndexMap<CompositeTypeDefinitionPosition, SelectionSet> =
                IndexMap::default();
            for ((_, needed_under), group) in grouped {
                let wrapped = wrap_supergraph_input_selections(
                    ctx.supergraph_schema,
                    &group.input_type,
                    group.selection_set,
                    needed_under,
                );
                // The fetch is gated on the conditions all its selections are
                // under, so the representation needn't check them again.
                let wrapped = if strip_conditions {
                    remove_conditions_from_selection_set(&wrapped, group_conditions)?
                } else {
                    wrapped
                };
                match per_type.entry(wrapped.type_position.clone()) {
                    indexmap::map::Entry::Vacant(vacant) => {
                        vacant.insert(wrapped);
                    }
                    indexmap::map::Entry::Occupied(mut occupied) => {
                        occupied.get_mut().add_local_selection_set(&wrapped)?;
                    }
                }
            }

            if per_type.len() == 1 {
                let selection_set = per_type.into_values().next().unwrap();
                let selection_set = drop_covered_condition_fragments_in_casts(&selection_set)?;
                if !ctx.skip_validation {
                    selection_set.validate(ctx.variable_definitions)?;
                }
                selection_set.selections
            } else {
                let mut merged_selections = SelectionMap::new();
                for selection_set in per_type.values() {
                    let selection_set = drop_covered_condition_fragments_in_casts(selection_set)?;
                    if !ctx.skip_validation {
                        selection_set.validate(ctx.variable_definitions)?;
                    }
                    merged_selections.extend_ref(&selection_set.selections);
                }
                Arc::new(merged_selections)
            }
        };
        let result = SelectionSet {
            schema: ctx.supergraph_schema.clone(),
            type_position: parent_type.clone(),
            selections,
        };
        Ok((result, rewrites))
    }

    /// Filter the operation's variable definitions to those actually
    /// referenced by the finalized selection and operation directives.
    fn collect_used_variable_definitions(
        context_variables: &[(Name, Node<apollo_compiler::ast::Type>)],
        operation_variable_definitions: &[Node<VariableDefinition>],
        operation_directives: &DirectiveList,
        finalized_selection: &SelectionSet,
    ) -> (Vec<Node<VariableDefinition>>, Vec<Name>) {
        if operation_variable_definitions.is_empty() && context_variables.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut collector = VariableCollector::new();
        collector.visit_directive_list(operation_directives);
        collector.visit_selection_set(finalized_selection);
        let used = collector.into_inner();
        if used.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut variable_definitions = Vec::with_capacity(used.len());
        for v in operation_variable_definitions {
            if used.contains(&v.name) {
                variable_definitions.push(v.clone());
            }
        }
        for (name, ty) in context_variables {
            if used.contains(name) {
                variable_definitions.push(Node::new(VariableDefinition {
                    name: name.clone(),
                    ty: ty.clone(),
                    default_value: None,
                    directives: Default::default(),
                    description: None,
                }));
            }
        }
        let mut variable_usages: Vec<Name> = variable_definitions
            .iter()
            .map(|v| v.name.clone())
            .collect();
        variable_usages.sort();
        (variable_definitions, variable_usages)
    }
}

struct PrefixNode<'a> {
    type_position: CompositeTypeDefinitionPosition,
    element: Option<OpPathElement>,
    actions: Vec<PrefixAction<'a>>,
}

enum PrefixAction<'a> {
    Child(usize),
    Leaf(&'a Arc<OpPathElement>),
    SubSelections(&'a Arc<SelectionSet>),
    RootSelectionSet(&'a Arc<SelectionSet>),
}

struct ChildEntry {
    parent_idx: usize,
    child_idx: usize,
    hash: u64,
}

fn hash_child(hash_builder: &DefaultHashBuilder, parent_idx: usize, key: SelectionKey<'_>) -> u64 {
    hash_builder.hash_one((parent_idx, key))
}

fn can_reuse_prefix_element(
    parent_type: &CompositeTypeDefinitionPosition,
    schema: &ValidFederationSchema,
    ele: &OpPathElement,
    existing: &OpPathElement,
) -> Result<bool, FederationError> {
    match (ele, existing) {
        (OpPathElement::Field(field), OpPathElement::Field(existing_field)) => {
            if existing_field.name() != field.name() {
                return Ok(false);
            }
            if field.name() == &TYPENAME_FIELD {
                return Ok(false);
            }
            let field_parent = field.field_position.parent();
            if field.schema == *schema && field_parent == *parent_type {
                return Ok(true);
            }
            if field_parent.type_name() == parent_type.type_name()
                || field_parent.is_interface_type()
            {
                return Ok(true);
            }
            if field.schema.is_interface_object_type(field_parent.into())? {
                return Ok(true);
            }
            schema.is_interface_object_type(parent_type.clone().into())
        }
        (OpPathElement::InlineFragment(inline), OpPathElement::InlineFragment(_)) => {
            if let Some(tc) = &inline.type_condition_position
                && tc.type_name() == parent_type.type_name()
                && schema.is_root_type(tc.type_name())
                && (inline.schema != *schema || inline.parent_type_position != *parent_type)
            {
                return Ok(false);
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

struct PrefixTrie<'a> {
    schema: &'a ValidFederationSchema,
    nodes: Vec<PrefixNode<'a>>,
    shared_node_to_trie: hashbrown::HashMap<usize, usize>,
    hash_builder: DefaultHashBuilder,
    child_table: HashTable<ChildEntry>,
    unseen_scratch: Vec<SharedPathNode<'a, Arc<OpPathElement>>>,
}

impl<'a> PrefixTrie<'a> {
    fn new(
        schema: &'a ValidFederationSchema,
        root_type: CompositeTypeDefinitionPosition,
        entry_count: usize,
    ) -> Self {
        let mut nodes = Vec::with_capacity(entry_count.min(32) + 1);
        nodes.push(PrefixNode {
            type_position: root_type,
            element: None,
            actions: Vec::new(),
        });
        Self {
            schema,
            nodes,
            shared_node_to_trie: hashbrown::HashMap::new(),
            hash_builder: Default::default(),
            child_table: HashTable::new(),
            unseen_scratch: Vec::new(),
        }
    }

    fn ensure_prefix(
        &mut self,
        tip: SharedPathNode<'a, Arc<OpPathElement>>,
        check_tip_field_conflict: bool,
    ) -> Result<usize, FederationError> {
        if let Some(&idx) = self.shared_node_to_trie.get(&tip.id()) {
            if check_tip_field_conflict {
                self.check_field_position_conflict(tip.value(), idx)?;
            }
            return Ok(idx);
        }

        self.unseen_scratch.clear();
        let mut cursor = Some(tip);
        let mut current_trie_idx = 0usize;
        while let Some(path_node) = cursor {
            if let Some(&cached_idx) = self.shared_node_to_trie.get(&path_node.id()) {
                current_trie_idx = cached_idx;
                break;
            }
            self.unseen_scratch.push(path_node);
            cursor = path_node.parent();
        }

        while let Some(path_node) = self.unseen_scratch.pop() {
            let is_tip = self.unseen_scratch.is_empty();
            let ele = path_node.value();
            let ele_key = ele.key();
            let ele_hash = hash_child(&self.hash_builder, current_trie_idx, ele_key);

            if let Some(entry) = self.child_table.find(ele_hash, |e| {
                e.parent_idx == current_trie_idx
                    && self.nodes[e.child_idx]
                        .element
                        .as_ref()
                        .is_some_and(|existing| existing.key() == ele_key)
            }) {
                let existing_idx = entry.child_idx;
                if let Some(existing_ele) = self.nodes[existing_idx].element.as_ref()
                    && can_reuse_prefix_element(
                        &self.nodes[current_trie_idx].type_position,
                        self.schema,
                        ele,
                        existing_ele,
                    )?
                {
                    self.shared_node_to_trie
                        .insert(path_node.id(), existing_idx);
                    current_trie_idx = existing_idx;
                    continue;
                }
            }

            let rebased = ele.rebase_on_for_incremental_planner(
                &self.nodes[current_trie_idx].type_position,
                self.schema,
            )?;
            let Some(sub_type) = rebased.sub_selection_type_position()? else {
                let msg = if is_tip && check_tip_field_conflict {
                    "Element has a selection set with non-composite base type"
                } else {
                    "add_at_path encountered a non-composite field type"
                };
                return Err(FederationError::internal(msg));
            };
            let rebased_key = rebased.key();
            let rebased_hash = if rebased_key == ele_key {
                ele_hash
            } else {
                hash_child(&self.hash_builder, current_trie_idx, rebased_key)
            };
            let child_idx = if let Some(entry) = self.child_table.find(rebased_hash, |e| {
                e.parent_idx == current_trie_idx
                    && self.nodes[e.child_idx]
                        .element
                        .as_ref()
                        .is_some_and(|existing| existing.key() == rebased_key)
            }) {
                let existing_idx = entry.child_idx;
                if is_tip && check_tip_field_conflict {
                    check_rebased_field_conflict(
                        &rebased,
                        self.nodes[existing_idx].element.as_ref(),
                    )?;
                }
                existing_idx
            } else {
                let new_idx = self.nodes.len();
                self.nodes.push(PrefixNode {
                    type_position: sub_type,
                    element: Some(rebased),
                    actions: Vec::new(),
                });
                self.child_table.insert_unique(
                    rebased_hash,
                    ChildEntry {
                        parent_idx: current_trie_idx,
                        child_idx: new_idx,
                        hash: rebased_hash,
                    },
                    |e| e.hash,
                );
                self.nodes[current_trie_idx]
                    .actions
                    .push(PrefixAction::Child(new_idx));
                new_idx
            };
            self.shared_node_to_trie.insert(path_node.id(), child_idx);
            current_trie_idx = child_idx;
        }

        Ok(current_trie_idx)
    }

    fn check_field_position_conflict(
        &self,
        ele: &OpPathElement,
        existing_idx: usize,
    ) -> Result<(), FederationError> {
        if let (OpPathElement::Field(new_field), Some(OpPathElement::Field(existing_field))) =
            (ele, self.nodes[existing_idx].element.as_ref())
            && new_field.name() != existing_field.name()
        {
            let rebased = new_field.rebase_on_for_incremental_planner(
                &existing_field.field_position.parent(),
                self.schema,
            )?;
            return check_rebased_field_conflict(
                &OpPathElement::Field(rebased),
                self.nodes[existing_idx].element.as_ref(),
            );
        }
        Ok(())
    }

    fn insert_entry(&mut self, entry: &'a SelectionEntry) -> Result<(), FederationError> {
        let selections = entry.selections();
        match entry.path().head_node() {
            None => {
                if let Some(sel) = selections {
                    self.nodes[0]
                        .actions
                        .push(PrefixAction::RootSelectionSet(sel));
                }
            }
            Some(tip) => match selections {
                Some(sel) if !sel.is_empty() => {
                    let tip_idx = self.ensure_prefix(tip, true)?;
                    self.nodes[tip_idx]
                        .actions
                        .push(PrefixAction::SubSelections(sel));
                }
                _ => {
                    let parent_idx = match tip.parent() {
                        Some(parent) => self.ensure_prefix(parent, false)?,
                        None => 0,
                    };
                    self.nodes[parent_idx]
                        .actions
                        .push(PrefixAction::Leaf(tip.value()));
                }
            },
        }
        Ok(())
    }
}

fn check_rebased_field_conflict(
    rebased: &OpPathElement,
    existing: Option<&OpPathElement>,
) -> Result<(), FederationError> {
    if let (OpPathElement::Field(other_field), Some(OpPathElement::Field(self_field))) =
        (rebased, existing)
        && other_field.field_position != self_field.field_position
    {
        return Err(SingleFederationError::InternalUnmergeableFields {
            message: format!(
                "Cannot merge field selection for field \"{}\" into a field selection for \
                field \"{}\".",
                other_field.field_position, self_field.field_position,
            ),
        }
        .into());
    }
    Ok(())
}

fn materialize_prefix_node(
    nodes: &mut [PrefixNode<'_>],
    node_idx: usize,
    target: &mut SelectionSet,
) -> Result<(), FederationError> {
    let actions = std::mem::take(&mut nodes[node_idx].actions);
    for action in actions {
        match action {
            PrefixAction::Child(child_idx) => {
                let element = nodes[child_idx]
                    .element
                    .take()
                    .ok_or_else(|| FederationError::internal("prefix node materialized twice"))?;
                let sub_type = nodes[child_idx].type_position.clone();
                let sub_target = target.get_or_insert_rebased_container(element, sub_type)?;
                materialize_prefix_node(nodes, child_idx, sub_target)?;
            }
            PrefixAction::Leaf(ele) => {
                target.add_leaf_element_for_incremental_planner(ele)?;
            }
            PrefixAction::SubSelections(sel) => {
                target.add_rebased_selections_for_incremental_planner(sel)?;
            }
            PrefixAction::RootSelectionSet(sel) => {
                target.add_selection_set(sel)?;
            }
        }
    }
    Ok(())
}

fn descend_single_prefix<'a>(
    target: &'a mut SelectionSet,
    node: SharedPathNode<'_, Arc<OpPathElement>>,
) -> Result<&'a mut SelectionSet, FederationError> {
    let parent_target = match node.parent() {
        Some(parent) => descend_single_prefix(target, parent)?,
        None => target,
    };
    let rebased = node
        .value()
        .rebase_on_for_incremental_planner(&parent_target.type_position, &parent_target.schema)?;
    let Some(sub_type) = rebased.sub_selection_type_position()? else {
        return Err(FederationError::internal(
            "add_at_path encountered a non-composite field type",
        ));
    };
    parent_target.get_or_insert_rebased_container(rebased, sub_type)
}

fn materialize_single_entry(
    subgraph_schema: &ValidFederationSchema,
    parent_type: &CompositeTypeDefinitionPosition,
    entry: &SelectionEntry,
) -> Result<SelectionSet, FederationError> {
    let mut selection_set = SelectionSet::empty(subgraph_schema.clone(), parent_type.clone());
    let selections = entry.selections();
    match entry.path().head_node() {
        None => {
            if let Some(sel) = selections {
                selection_set.add_selection_set(sel)?;
            }
        }
        Some(tip) => {
            let parent_target = match tip.parent() {
                Some(parent) => descend_single_prefix(&mut selection_set, parent)?,
                None => &mut selection_set,
            };
            match selections {
                Some(sel) if !sel.is_empty() => {
                    let rebased = tip.value().rebase_on_for_incremental_planner(
                        &parent_target.type_position,
                        &parent_target.schema,
                    )?;
                    let Some(sub_type) = rebased.sub_selection_type_position()? else {
                        return Err(FederationError::internal(
                            "Element has a selection set with non-composite base type",
                        ));
                    };
                    let sub_target =
                        parent_target.get_or_insert_rebased_container(rebased, sub_type)?;
                    sub_target.add_rebased_selections_for_incremental_planner(sel)?;
                }
                _ => {
                    parent_target.add_leaf_element_for_incremental_planner(tip.value())?;
                }
            }
        }
    }
    Ok(selection_set)
}

/// Materialize all `SelectionEntry` items into a single `SelectionSet` by
/// collapsing shared `SharedPath` prefixes into a trie so each prefix is
/// rebased and looked up once instead of once per leaf entry.
fn materialize_selection_entries(
    subgraph_schema: &ValidFederationSchema,
    parent_type: &CompositeTypeDefinitionPosition,
    entries: &[SelectionEntry],
) -> Result<SelectionSet, FederationError> {
    match entries {
        [] => Ok(SelectionSet::empty(
            subgraph_schema.clone(),
            parent_type.clone(),
        )),
        [single] => materialize_single_entry(subgraph_schema, parent_type, single),
        _ => {
            let mut selection_set =
                SelectionSet::empty(subgraph_schema.clone(), parent_type.clone());
            let mut trie = PrefixTrie::new(subgraph_schema, parent_type.clone(), entries.len());
            for entry in entries {
                trie.insert_entry(entry)?;
            }
            materialize_prefix_node(&mut trie.nodes, 0, &mut selection_set)?;
            Ok(selection_set)
        }
    }
}

fn common_selection_conditions(
    selection_set: &SelectionSet,
) -> Result<Conditions, FederationError> {
    let mut common = Conditions::never();
    for selection in selection_set.selections.values() {
        let conditions = match selection {
            Selection::Field(field) => Conditions::from_directives(&field.field.directives)?,
            Selection::InlineFragment(fragment) => {
                Conditions::from_directives(&fragment.inline_fragment.directives)?
                    .merge(common_selection_conditions(&fragment.selection_set)?)
            }
        };
        common = common.common_factors_with(conditions);
        if common == Conditions::always() {
            break;
        }
    }
    Ok(common)
}

/// `selection_set` without the condition-only fragments (no type condition,
/// or the parent's own, and only @skip/@include) whose selections it already
/// makes unconditionally, e.g. the `... @include(if: $a) { __typename id }`
/// a gated key input leaves next to an unconditional `__typename id`. Such
/// fragments left with no directives once the fetch's own conditions are
/// removed are inlined.
fn drop_covered_condition_fragments(
    selection_set: &SelectionSet,
) -> Result<SelectionSet, FederationError> {
    let is_condition_only = |selection: &Selection| match selection {
        Selection::InlineFragment(frag_sel) => {
            let fragment = &frag_sel.inline_fragment;
            fragment
                .type_condition_position
                .as_ref()
                .is_none_or(|type_condition| *type_condition == selection_set.type_position)
                && fragment
                    .directives
                    .iter()
                    .all(|d| d.name == "skip" || d.name == "include")
        }
        Selection::Field(_) => false,
    };
    let has_condition_only = selection_set.selections.values().any(is_condition_only);
    if !has_condition_only {
        let mut updated_selections: Option<SelectionMap> = None;
        for (idx, selection) in selection_set.selections.values().enumerate() {
            let updated = match selection {
                Selection::Field(field_sel) => match &field_sel.selection_set {
                    Some(sub) => {
                        let new_sub = drop_covered_condition_fragments(sub)?;
                        if Arc::ptr_eq(&new_sub.selections, &sub.selections) {
                            None
                        } else {
                            Some(Selection::Field(Arc::new(FieldSelection {
                                field: field_sel.field.clone(),
                                selection_set: Some(new_sub),
                            })))
                        }
                    }
                    None => None,
                },
                Selection::InlineFragment(frag_sel) => {
                    let new_sub = drop_covered_condition_fragments(&frag_sel.selection_set)?;
                    if Arc::ptr_eq(&new_sub.selections, &frag_sel.selection_set.selections) {
                        None
                    } else {
                        Some(Selection::InlineFragment(Arc::new(
                            InlineFragmentSelection::new(frag_sel.inline_fragment.clone(), new_sub),
                        )))
                    }
                }
            };
            if let Some(updated_sel) = updated {
                let map = updated_selections.get_or_insert_with(|| {
                    let mut m = SelectionMap::new();
                    for prev in selection_set.selections.values().take(idx) {
                        m.insert(prev.clone());
                    }
                    m
                });
                map.insert(updated_sel);
            } else if let Some(map) = updated_selections.as_mut() {
                map.insert(selection.clone());
            }
        }
        return match updated_selections {
            None => Ok(selection_set.clone()),
            Some(map) => Ok(SelectionSet {
                schema: selection_set.schema.clone(),
                type_position: selection_set.type_position.clone(),
                selections: Arc::new(map),
            }),
        };
    }

    let empty = || {
        SelectionSet::empty(
            selection_set.schema.clone(),
            selection_set.type_position.clone(),
        )
    };
    let mut selections = Vec::with_capacity(selection_set.selections.len());
    let mut unconditional = empty();
    for selection in selection_set.selections.values() {
        let selection = match selection {
            Selection::Field(field_sel) => match &field_sel.selection_set {
                Some(sub) => Selection::Field(Arc::new(FieldSelection {
                    field: field_sel.field.clone(),
                    selection_set: Some(drop_covered_condition_fragments(sub)?),
                })),
                None => selection.clone(),
            },
            Selection::InlineFragment(frag_sel) => {
                Selection::InlineFragment(Arc::new(InlineFragmentSelection::new(
                    frag_sel.inline_fragment.clone(),
                    drop_covered_condition_fragments(&frag_sel.selection_set)?,
                )))
            }
        };
        match &selection {
            Selection::InlineFragment(frag_sel) if is_condition_only(&selection) => {
                if frag_sel.inline_fragment.directives.is_empty() {
                    unconditional.add_local_selection_set(&frag_sel.selection_set)?;
                }
            }
            _ => unconditional.add_local_selection(&selection)?,
        }
        selections.push(selection);
    }
    let mut result = empty();
    for selection in &selections {
        match selection {
            Selection::InlineFragment(frag_sel) if is_condition_only(selection) => {
                if frag_sel.inline_fragment.directives.is_empty() {
                    result.add_local_selection_set(&frag_sel.selection_set)?;
                } else if !unconditional.contains(&frag_sel.selection_set) {
                    result.add_local_selection(selection)?;
                }
            }
            _ => result.add_local_selection(selection)?,
        }
    }
    Ok(result)
}

/// [`drop_covered_condition_fragments`] within the top-level casts of an
/// entity selection, which stay as they are (see `finalize_selection`),
/// except that a cast gated only by @skip/@include is dropped when an
/// ungated cast to the same type already selects what it does.
fn drop_covered_condition_fragments_in_casts(
    selection_set: &SelectionSet,
) -> Result<SelectionSet, FederationError> {
    let has_gated_cast = selection_set.selections.values().any(|selection| {
        matches!(
            selection,
            Selection::InlineFragment(frag_sel)
                if !frag_sel.inline_fragment.directives.is_empty()
                    && frag_sel
                        .inline_fragment
                        .directives
                        .iter()
                        .all(|d| d.name == "skip" || d.name == "include")
        )
    });
    if !has_gated_cast {
        let mut updated_selections: Option<SelectionMap> = None;
        for (idx, selection) in selection_set.selections.values().enumerate() {
            let updated = match selection {
                Selection::InlineFragment(frag_sel) => {
                    let new_sub = drop_covered_condition_fragments(&frag_sel.selection_set)?;
                    if Arc::ptr_eq(&new_sub.selections, &frag_sel.selection_set.selections) {
                        None
                    } else {
                        Some(Selection::InlineFragment(Arc::new(
                            InlineFragmentSelection::new(frag_sel.inline_fragment.clone(), new_sub),
                        )))
                    }
                }
                Selection::Field(_) => None,
            };
            if let Some(updated_sel) = updated {
                let map = updated_selections.get_or_insert_with(|| {
                    let mut m = SelectionMap::new();
                    for prev in selection_set.selections.values().take(idx) {
                        m.insert(prev.clone());
                    }
                    m
                });
                map.insert(updated_sel);
            } else if let Some(map) = updated_selections.as_mut() {
                map.insert(selection.clone());
            }
        }
        return match updated_selections {
            None => Ok(selection_set.clone()),
            Some(map) => Ok(SelectionSet {
                schema: selection_set.schema.clone(),
                type_position: selection_set.type_position.clone(),
                selections: Arc::new(map),
            }),
        };
    }

    let mut selections = Vec::with_capacity(selection_set.selections.len());
    for selection in selection_set.selections.values() {
        selections.push(match selection {
            Selection::InlineFragment(frag_sel) => {
                Selection::InlineFragment(Arc::new(InlineFragmentSelection::new(
                    frag_sel.inline_fragment.clone(),
                    drop_covered_condition_fragments(&frag_sel.selection_set)?,
                )))
            }
            Selection::Field(_) => selection.clone(),
        });
    }
    let ungated_casts: Vec<_> = selections
        .iter()
        .filter_map(|selection| match selection {
            Selection::InlineFragment(frag_sel)
                if frag_sel.inline_fragment.directives.is_empty() =>
            {
                Some(frag_sel)
            }
            _ => None,
        })
        .collect();
    let is_covered = |selection: &Selection| match selection {
        Selection::InlineFragment(frag_sel) => {
            let fragment = &frag_sel.inline_fragment;
            !fragment.directives.is_empty()
                && fragment
                    .directives
                    .iter()
                    .all(|d| d.name == "skip" || d.name == "include")
                && ungated_casts.iter().any(|cast| {
                    cast.inline_fragment.type_condition_position == fragment.type_condition_position
                        && cast.selection_set.contains(&frag_sel.selection_set)
                })
        }
        Selection::Field(_) => false,
    };
    let mut result = SelectionMap::new();
    for selection in &selections {
        if !is_covered(selection) {
            result.insert(selection.clone());
        }
    }
    Ok(SelectionSet {
        schema: selection_set.schema.clone(),
        type_position: selection_set.type_position.clone(),
        selections: Arc::new(result),
    })
}

/// Trim a `SelectionSet` down to the router's `requires_selection` format,
/// preserving plain `__typename`-first ordering.
fn trim_requires(selection_set: &SelectionSet) -> Vec<requires_selection::Selection> {
    let selections = selection_set.selections.values().as_slice();
    if selections.is_empty() {
        return vec![requires_selection::Selection::Field(
            requires_selection::Field {
                alias: None,
                name: Name::new_unchecked("..."),
                selections: Vec::new(),
            },
        )];
    }
    let mut result = Vec::with_capacity(selections.len());
    for selection in selections {
        match selection {
            Selection::Field(field_sel) => {
                let is_plain = field_sel.field.name() == &*INTROSPECTION_TYPENAME_FIELD_NAME
                    && field_sel.field.directives.is_empty()
                    && field_sel.field.alias.is_none();
                let trimmed = requires_selection::Selection::Field(requires_selection::Field {
                    alias: field_sel.field.alias.clone(),
                    name: field_sel.field.name().clone(),
                    selections: field_sel
                        .selection_set
                        .as_ref()
                        .map(trim_requires)
                        .unwrap_or_default(),
                });
                if is_plain {
                    result.insert(0, trimmed);
                } else {
                    result.push(trimmed);
                }
            }
            Selection::InlineFragment(inline_sel) => {
                let type_condition = inline_sel
                    .inline_fragment
                    .type_condition_position
                    .as_ref()
                    .map(|pos| pos.type_name().clone());
                let conditions = inline_sel
                    .inline_fragment
                    .directives
                    .iter()
                    .filter_map(|directive| {
                        requires_selection::Condition::from_directive(directive)
                            .ok()
                            .flatten()
                    })
                    .collect();
                result.push(requires_selection::Selection::InlineFragment(
                    requires_selection::InlineFragment {
                        type_condition,
                        conditions,
                        selections: trim_requires(&inline_sel.selection_set),
                    },
                ));
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use apollo_compiler::name;

    use super::super::InputContribution;
    use super::*;
    use crate::Supergraph;
    use crate::query_graph::build_federated_query_graph;
    use crate::query_plan::FetchDataPathElement;
    use crate::schema::position::ObjectTypeDefinitionPosition;
    use crate::subgraph::Subgraph;

    fn setup() -> (ValidFederationSchema, Arc<QueryGraph>) {
        let s1 = Subgraph::parse_and_expand(
            "S1",
            "http://s1",
            r#"
            type Query { t: T }
            type Mutation { m1: Int }
            type T @key(fields: "k") { k: ID }
            "#,
        )
        .expect("S1 parses");
        let s2 = Subgraph::parse_and_expand(
            "S2",
            "http://s2",
            r#"
            type Query { q2: Int }
            type Mutation { m2: Int }
            type T @key(fields: "k") { k: ID a: Int }
            "#,
        )
        .expect("S2 parses");
        let supergraph = Supergraph::compose(vec![&s1, &s2]).expect("composes");
        let api = supergraph
            .to_api_schema(Default::default())
            .expect("api schema");
        let qg = build_federated_query_graph(supergraph.schema.clone(), api, None, None)
            .expect("query graph");
        (supergraph.schema, Arc::new(qg))
    }

    fn mutation_pos() -> CompositeTypeDefinitionPosition {
        CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: name!("Mutation"),
        })
    }

    fn append_parsed_selection(
        graph: &mut FetchGraph,
        node: NodeIndex,
        schema: &ValidFederationSchema,
        parent: CompositeTypeDefinitionPosition,
        text: &str,
    ) {
        let selection =
            Arc::new(SelectionSet::parse(schema.clone(), parent, text).expect("selection parses"));
        graph.append_selection(node, &super::super::SharedPath::new(), Some(&selection));
    }

    /// Top-level mutation fields must execute serially, but the fetch graph
    /// merges root groups per subgraph and cannot represent interleaving.
    /// Rather than silently emitting a ParallelNode, the builder must fail.
    #[test]
    fn multiple_mutation_roots_error_instead_of_parallel() {
        let (supergraph_schema, qg) = setup();
        let mut graph = FetchGraph::new();
        let s1: Arc<str> = Arc::from("S1");
        let s2: Arc<str> = Arc::from("S2");
        let r1 = graph.get_or_create_root_group(&s1, mutation_pos());
        let r2 = graph.get_or_create_root_group(&s2, mutation_pos());
        let s1_schema = qg.schema_by_source(&s1).expect("S1 schema").clone();
        let s2_schema = qg.schema_by_source(&s2).expect("S2 schema").clone();
        append_parsed_selection(&mut graph, r1, &s1_schema, mutation_pos(), "m1");
        append_parsed_selection(&mut graph, r2, &s2_schema, mutation_pos(), "m2");

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let mut ctx = PlanBuildContext {
            supergraph_schema: &supergraph_schema,
            query_graph: &qg,
            root_kind: SchemaRootDefinitionKind::Mutation,
            variable_definitions: &[],
            operation_directives: &directives,
            operation_name: &None,
            operation_compression: &mut compression,
            operation_counter: 0,
            fetch_id_counter: 0,
            fetch_id_generator: Arc::new(FetchIdGenerator::new()),
            skip_validation: false,
            steps: None,
        };

        let err = graph
            .to_query_plan_with_defer(&mut ctx, None)
            .expect_err("two mutation root groups cannot be ordered");
        assert!(
            err.to_string().contains("cannot order"),
            "expected the root-ordering error, got: {err}",
        );
    }

    /// An entity group whose incoming edges carry no inputs cannot build
    /// representations; materializing it must error rather than emit an
    /// _entities fetch with an empty requires.
    #[test]
    fn entity_group_without_inputs_errors() {
        let (supergraph_schema, qg) = setup();
        let mut graph = FetchGraph::new();
        let s1: Arc<str> = Arc::from("S1");
        let s2: Arc<str> = Arc::from("S2");
        let root = graph.get_or_create_root_group(&s1, mutation_pos());
        let s1_schema = qg.schema_by_source(&s1).expect("S1 schema").clone();
        let s2_schema = qg.schema_by_source(&s2).expect("S2 schema").clone();
        append_parsed_selection(&mut graph, root, &s1_schema, mutation_pos(), "m1");

        let entity = graph.add_entity_group(
            &s2,
            vec![FetchDataPathElement::Key(name!("t"), Default::default())],
        );
        let entity_parent: CompositeTypeDefinitionPosition = s2_schema
            .entity_type()
            .expect("entity type lookup")
            .expect("S2 has entities")
            .into();
        append_parsed_selection(
            &mut graph,
            entity,
            &s2_schema,
            entity_parent,
            "... on T { a }",
        );
        // Ordering-only edge: no key inputs ever attached.
        graph
            .add_ordering_dependency(root, entity)
            .expect("acyclic");

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let mut ctx = PlanBuildContext {
            supergraph_schema: &supergraph_schema,
            query_graph: &qg,
            root_kind: SchemaRootDefinitionKind::Mutation,
            variable_definitions: &[],
            operation_directives: &directives,
            operation_name: &None,
            operation_compression: &mut compression,
            operation_counter: 0,
            fetch_id_counter: 0,
            fetch_id_generator: Arc::new(FetchIdGenerator::new()),
            skip_validation: false,
            steps: None,
        };
        assert!(
            graph.to_query_plan_with_defer(&mut ctx, None).is_err(),
            "an entity fetch without representations must not materialize",
        );
    }

    /// Entity fetches always target the subgraph's Query root, whatever the
    /// top-level operation kind is; only the root fetch carries the
    /// operation's own kind. Also pins the two-layer materialized shape.
    #[test]
    fn entity_fetch_under_mutation_is_query_kind() {
        let (supergraph_schema, qg) = setup();
        let mut graph = FetchGraph::new();
        let s1: Arc<str> = Arc::from("S1");
        let s2: Arc<str> = Arc::from("S2");
        let root = graph.get_or_create_root_group(&s1, mutation_pos());
        let s1_schema = qg.schema_by_source(&s1).expect("S1 schema").clone();
        let s2_schema = qg.schema_by_source(&s2).expect("S2 schema").clone();
        append_parsed_selection(&mut graph, root, &s1_schema, mutation_pos(), "m1");

        let entity = graph.add_entity_group(
            &s2,
            vec![FetchDataPathElement::Key(name!("t"), Default::default())],
        );
        let entity_parent: CompositeTypeDefinitionPosition = s2_schema
            .entity_type()
            .expect("entity type lookup")
            .expect("S2 has entities")
            .into();
        append_parsed_selection(
            &mut graph,
            entity,
            &s2_schema,
            entity_parent,
            "... on T { a }",
        );

        let t_pos: CompositeTypeDefinitionPosition = supergraph_schema
            .get_type(&name!("T"))
            .expect("T exists")
            .try_into()
            .expect("T is composite");
        let key_conditions = Arc::new(
            SelectionSet::parse(supergraph_schema.clone(), t_pos, "k").expect("key parses"),
        );
        graph.add_dependency(
            root,
            entity,
            vec![InputContribution::Requires {
                source_type_name: name!("T"),
                conditions: key_conditions,
                condition_alias_rewrites: Vec::new(),
                needed_under: Default::default(),
            }],
        );

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let mut ctx = PlanBuildContext {
            supergraph_schema: &supergraph_schema,
            query_graph: &qg,
            root_kind: SchemaRootDefinitionKind::Mutation,
            variable_definitions: &[],
            operation_directives: &directives,
            operation_name: &None,
            operation_compression: &mut compression,
            operation_counter: 0,
            fetch_id_counter: 0,
            fetch_id_generator: Arc::new(FetchIdGenerator::new()),
            skip_validation: false,
            steps: None,
        };

        let (plan, cost) = graph
            .to_query_plan_with_defer(&mut ctx, None)
            .expect("plan builds");
        assert!(cost > 0.0);
        let PlanNode::Sequence(seq) = plan.expect("non-empty plan") else {
            panic!("expected a two-stage Sequence");
        };
        assert_eq!(seq.nodes.len(), 2);
        let PlanNode::Fetch(root_fetch) = &seq.nodes[0] else {
            panic!("expected root Fetch first");
        };
        assert_eq!(
            root_fetch.operation_kind,
            executable::OperationType::Mutation,
            "root fetch carries the operation's kind",
        );
        let PlanNode::Flatten(flatten) = &seq.nodes[1] else {
            panic!("expected Flatten(entity fetch) second");
        };
        let (_, entity_fetch) = flatten.single().expect("one entity fetch at one path");
        assert_eq!(
            entity_fetch.operation_kind,
            executable::OperationType::Query,
            "entity fetches target the subgraph Query root even under a mutation",
        );
        assert!(
            matches!(entity_fetch.kind, crate::query_plan::FetchKind::Entities(_)),
            "entity fetch carries the key representation requires",
        );
    }

    fn query_pos() -> CompositeTypeDefinitionPosition {
        CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: name!("Query"),
        })
    }

    fn query_ctx<'a>(
        supergraph_schema: &'a ValidFederationSchema,
        qg: &'a Arc<QueryGraph>,
        compression: &'a mut SubgraphOperationCompression,
        directives: &'a DirectiveList,
    ) -> PlanBuildContext<'a> {
        PlanBuildContext {
            supergraph_schema,
            query_graph: qg,
            root_kind: SchemaRootDefinitionKind::Query,
            variable_definitions: &[],
            operation_directives: directives,
            operation_name: &None,
            operation_compression: compression,
            operation_counter: 0,
            fetch_id_counter: 0,
            fetch_id_generator: Arc::new(FetchIdGenerator::new()),
            skip_validation: false,
            steps: None,
        }
    }

    fn add_keyed_entity_dependency(
        graph: &mut FetchGraph,
        parent: NodeIndex,
        entity: NodeIndex,
        supergraph_schema: &ValidFederationSchema,
    ) {
        let t_pos: CompositeTypeDefinitionPosition = supergraph_schema
            .get_type(&name!("T"))
            .expect("T exists")
            .try_into()
            .expect("T is composite");
        let key_conditions = Arc::new(
            SelectionSet::parse(supergraph_schema.clone(), t_pos, "k").expect("key parses"),
        );
        graph.add_dependency(
            parent,
            entity,
            vec![InputContribution::Requires {
                source_type_name: name!("T"),
                conditions: key_conditions,
                condition_alias_rewrites: Vec::new(),
                needed_under: Default::default(),
            }],
        );
    }

    /// A dependency chain must nest under its own root rather than layer
    /// globally: an unrelated root fetch runs in parallel with the whole
    /// chain instead of gating its second link.
    #[test]
    fn independent_branch_does_not_gate_another_branches_chain() {
        let (supergraph_schema, qg) = setup();
        let mut graph = FetchGraph::new();
        let s1: Arc<str> = Arc::from("S1");
        let s2: Arc<str> = Arc::from("S2");
        let s1_schema = qg.schema_by_source(&s1).expect("S1 schema").clone();
        let s2_schema = qg.schema_by_source(&s2).expect("S2 schema").clone();

        let r1 = graph.get_or_create_root_group(&s1, query_pos());
        append_parsed_selection(&mut graph, r1, &s1_schema, query_pos(), "t { k }");
        let r2 = graph.get_or_create_root_group(&s2, query_pos());
        append_parsed_selection(&mut graph, r2, &s2_schema, query_pos(), "q2");

        let entity = graph.add_entity_group(
            &s2,
            vec![FetchDataPathElement::Key(name!("t"), Default::default())],
        );
        let entity_parent: CompositeTypeDefinitionPosition = s2_schema
            .entity_type()
            .expect("entity type lookup")
            .expect("S2 has entities")
            .into();
        append_parsed_selection(
            &mut graph,
            entity,
            &s2_schema,
            entity_parent,
            "... on T { a }",
        );
        add_keyed_entity_dependency(&mut graph, r1, entity, &supergraph_schema);

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let mut ctx = query_ctx(&supergraph_schema, &qg, &mut compression, &directives);

        let (plan, _cost) = graph
            .to_query_plan_with_defer(&mut ctx, None)
            .expect("plan builds");
        let PlanNode::Parallel(par) = plan.expect("non-empty plan") else {
            panic!("expected top-level Parallel of independent branches");
        };
        assert_eq!(par.nodes.len(), 2);
        let chain = par
            .nodes
            .iter()
            .find_map(|n| match n {
                PlanNode::Sequence(seq) => Some(seq),
                _ => None,
            })
            .expect("one branch is the root->entity Sequence");
        assert_eq!(chain.nodes.len(), 2);
        assert!(matches!(chain.nodes[0], PlanNode::Fetch(_)));
        assert!(matches!(chain.nodes[1], PlanNode::Flatten(_)));
        assert!(
            par.nodes.iter().any(|n| matches!(n, PlanNode::Fetch(_))),
            "the unrelated root fetch is a plain parallel branch",
        );
    }

    /// A node with parents in two different branches is sequenced after
    /// both branches complete.
    #[test]
    fn multi_parent_node_sequences_after_all_parent_branches() {
        let (supergraph_schema, qg) = setup();
        let mut graph = FetchGraph::new();
        let s1: Arc<str> = Arc::from("S1");
        let s2: Arc<str> = Arc::from("S2");
        let s1_schema = qg.schema_by_source(&s1).expect("S1 schema").clone();
        let s2_schema = qg.schema_by_source(&s2).expect("S2 schema").clone();

        let r1 = graph.get_or_create_root_group(&s1, query_pos());
        append_parsed_selection(&mut graph, r1, &s1_schema, query_pos(), "t { k }");
        let r2 = graph.get_or_create_root_group(&s2, query_pos());
        append_parsed_selection(&mut graph, r2, &s2_schema, query_pos(), "q2");

        let entity = graph.add_entity_group(
            &s2,
            vec![FetchDataPathElement::Key(name!("t"), Default::default())],
        );
        let entity_parent: CompositeTypeDefinitionPosition = s2_schema
            .entity_type()
            .expect("entity type lookup")
            .expect("S2 has entities")
            .into();
        append_parsed_selection(
            &mut graph,
            entity,
            &s2_schema,
            entity_parent,
            "... on T { a }",
        );
        add_keyed_entity_dependency(&mut graph, r1, entity, &supergraph_schema);
        graph.add_ordering_dependency(r2, entity).expect("acyclic");

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let mut ctx = query_ctx(&supergraph_schema, &qg, &mut compression, &directives);

        let (plan, _cost) = graph
            .to_query_plan_with_defer(&mut ctx, None)
            .expect("plan builds");
        let PlanNode::Sequence(seq) = plan.expect("non-empty plan") else {
            panic!("expected Sequence of parents then join node");
        };
        assert_eq!(seq.nodes.len(), 2);
        assert!(
            matches!(&seq.nodes[0], PlanNode::Parallel(par) if par.nodes.len() == 2),
            "both parent roots run in parallel first",
        );
        assert!(
            matches!(&seq.nodes[1], PlanNode::Flatten(_)),
            "the multi-parent entity fetch runs after both",
        );
    }

    fn materialize_via_add_at_path(
        schema: &ValidFederationSchema,
        parent_type: &CompositeTypeDefinitionPosition,
        entries: &[SelectionEntry],
    ) -> Result<SelectionSet, FederationError> {
        let mut expected = SelectionSet::empty(schema.clone(), parent_type.clone());
        for entry in entries {
            let path_vec = entry.path().to_vec();
            expected.add_at_path_for_incremental_planner(&path_vec, entry.selections())?;
        }
        Ok(expected)
    }

    fn field_elem(
        schema: &ValidFederationSchema,
        type_name: &str,
        field_name: &str,
    ) -> Arc<OpPathElement> {
        let pos = crate::schema::position::ObjectFieldDefinitionPosition {
            type_name: Name::new(type_name).unwrap(),
            field_name: Name::new(field_name).unwrap(),
        };
        Arc::new(OpPathElement::Field(
            crate::operation::Field::from_position(
                schema,
                crate::schema::position::FieldDefinitionPosition::Object(pos),
            ),
        ))
    }

    fn aliased_field_elem(
        schema: &ValidFederationSchema,
        type_name: &str,
        alias: &str,
        field_name: &str,
    ) -> Arc<OpPathElement> {
        let pos = crate::schema::position::ObjectFieldDefinitionPosition {
            type_name: Name::new(type_name).unwrap(),
            field_name: Name::new(field_name).unwrap(),
        };
        let mut field = crate::operation::Field::from_position(
            schema,
            crate::schema::position::FieldDefinitionPosition::Object(pos),
        );
        field.alias = Some(Name::new(alias).unwrap());
        Arc::new(OpPathElement::Field(field))
    }

    fn inline_fragment_elem(
        schema: &ValidFederationSchema,
        parent_type: CompositeTypeDefinitionPosition,
        type_condition: Option<CompositeTypeDefinitionPosition>,
        directives: DirectiveList,
    ) -> Arc<OpPathElement> {
        Arc::new(OpPathElement::InlineFragment(InlineFragment {
            schema: schema.clone(),
            parent_type_position: parent_type,
            type_condition_position: type_condition,
            directives,
            selection_id: SelectionId::new(),
        }))
    }

    fn parse_schema(sdl: &str) -> ValidFederationSchema {
        crate::subgraph::test_utils::build_and_validate(sdl)
            .validated_schema()
            .clone()
    }

    #[test]
    fn materialize_shared_and_distinct_prefixes_preserves_exact_order() {
        let super_schema = parse_schema(
            r#"
            type Query { viewer: Viewer other: String }
            type Viewer { account: Account name: String }
            type Account { id: ID! email: String tier: String }
            "#,
        );
        let sub_schema = parse_schema(
            r#"
            type Query { viewer: Viewer other: String }
            type Viewer { account: Account name: String }
            type Account { id: ID! email: String tier: String }
            "#,
        );

        let viewer = field_elem(&super_schema, "Query", "viewer");
        let account = field_elem(&super_schema, "Viewer", "account");
        let id = field_elem(&super_schema, "Account", "id");
        let email = field_elem(&super_schema, "Account", "email");
        let tier = field_elem(&super_schema, "Account", "tier");
        let name = field_elem(&super_schema, "Viewer", "name");
        let other = field_elem(&super_schema, "Query", "other");
        let typename = Arc::new(OpPathElement::Field(
            crate::operation::Field::new_introspection_typename(
                &super_schema,
                &CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
                    type_name: name!("Account"),
                }),
                None,
            ),
        ));

        // Shared spine for viewer -> account
        let shared_viewer = super::super::SharedPath::new().pushed(viewer.clone());
        let shared_account = shared_viewer.pushed(account.clone());
        // Distinct spine (e.g. from SelectionBuilder::merge_from) for the same logical prefix
        let distinct_account = super::super::SharedPath::from_vec(vec![viewer, account]);

        let mut builder = super::super::selection_builder::SelectionBuilder::default();
        builder.insert(&shared_account.pushed(id.clone()), None);
        builder.insert(&super::super::SharedPath::new().pushed(other), None);
        builder.insert(&distinct_account.pushed(email), None);
        builder.insert(&shared_account.pushed(tier), None);
        // Duplicate leaf fields on both shared and distinct spines
        builder.insert(&shared_account.pushed(id), None);
        builder.insert(&distinct_account.pushed(typename.clone()), None);
        builder.insert(&shared_account.pushed(typename), None);
        builder.insert(&shared_viewer.pushed(name), None);

        let actual = materialize_selection_entries(&sub_schema, &query_pos(), builder.entries())
            .expect("trie materialization succeeds");
        let expected = materialize_via_add_at_path(&sub_schema, &query_pos(), builder.entries())
            .expect("reference materialization succeeds");

        assert_eq!(actual, expected);
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(
            actual.to_string(),
            "{ viewer { account { __typename id email tier } name } other }",
        );
        // Also verify exact underlying insertion order (Display hoists __typename).
        let account_fields: Vec<&str> = actual
            .selections
            .values()
            .find_map(|s| match s {
                Selection::Field(f) if f.field.name() == "viewer" => f.selection_set.as_ref(),
                _ => None,
            })
            .unwrap()
            .selections
            .values()
            .find_map(|s| match s {
                Selection::Field(f) if f.field.name() == "account" => f.selection_set.as_ref(),
                _ => None,
            })
            .unwrap()
            .selections
            .values()
            .map(|s| match s {
                Selection::Field(f) => f.field.response_name().as_str(),
                Selection::InlineFragment(_) => panic!("expected field"),
            })
            .collect();
        assert_eq!(account_fields, vec!["id", "email", "tier", "__typename"]);
    }

    #[test]
    fn materialize_inline_fragments_and_root_type_condition_stripping() {
        let super_schema = parse_schema(
            r#"
            type Query { node: Node rootField: String otherRoot: String }
            interface Node { id: ID! }
            type User implements Node { id: ID! name: String bio: String }
            type Bot implements Node { id: ID! handle: String }
            "#,
        );
        let sub_schema = parse_schema(
            r#"
            type Query { node: Node rootField: String otherRoot: String }
            interface Node { id: ID! }
            type User implements Node { id: ID! name: String bio: String }
            type Bot implements Node { id: ID! handle: String }
            "#,
        );

        let node_pos: CompositeTypeDefinitionPosition = super_schema
            .get_type(&name!("Node"))
            .unwrap()
            .try_into()
            .unwrap();
        let user_pos: CompositeTypeDefinitionPosition = super_schema
            .get_type(&name!("User"))
            .unwrap()
            .try_into()
            .unwrap();
        let bot_pos: CompositeTypeDefinitionPosition = super_schema
            .get_type(&name!("Bot"))
            .unwrap()
            .try_into()
            .unwrap();

        let node = field_elem(&super_schema, "Query", "node");
        let on_user = inline_fragment_elem(
            &super_schema,
            node_pos.clone(),
            Some(user_pos),
            Default::default(),
        );
        let on_bot =
            inline_fragment_elem(&super_schema, node_pos, Some(bot_pos), Default::default());
        let on_query = inline_fragment_elem(
            &super_schema,
            query_pos(),
            Some(query_pos()),
            Default::default(),
        );
        let bare_root_frag =
            inline_fragment_elem(&super_schema, query_pos(), None, Default::default());

        let node_path = super::super::SharedPath::new().pushed(node);
        let user_path = node_path.pushed(on_user);
        let bot_path = node_path.pushed(on_bot);

        let mut builder = super::super::selection_builder::SelectionBuilder::default();
        builder.insert(
            &user_path.pushed(field_elem(&super_schema, "User", "name")),
            None,
        );
        builder.insert(
            &bot_path.pushed(field_elem(&super_schema, "Bot", "handle")),
            None,
        );
        builder.insert(
            &user_path.pushed(field_elem(&super_schema, "User", "bio")),
            None,
        );
        // `... on Query` rebases onto subgraph `Query` with type_condition stripped to `None`,
        // so it merges with the bare `...` inline fragment.
        builder.insert(
            &super::super::SharedPath::new()
                .pushed(on_query)
                .pushed(field_elem(&super_schema, "Query", "rootField")),
            None,
        );
        builder.insert(
            &super::super::SharedPath::new()
                .pushed(bare_root_frag)
                .pushed(field_elem(&super_schema, "Query", "otherRoot")),
            None,
        );

        let actual = materialize_selection_entries(&sub_schema, &query_pos(), builder.entries())
            .expect("trie materialization succeeds");
        let expected = materialize_via_add_at_path(&sub_schema, &query_pos(), builder.entries())
            .expect("reference materialization succeeds");

        assert_eq!(actual, expected);
        assert_eq!(actual.to_string(), expected.to_string());
    }

    #[test]
    fn materialize_interface_object_rebasing_preserves_semantics() {
        let interface_schema = parse_schema(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key"])
            type Query { i: I }
            interface I @key(fields: "id") { id: ID! nested: Nested x: Int y: Int }
            type A implements I @key(fields: "id") { id: ID! nested: Nested x: Int y: Int }
            type Nested { a: String b: String }
            "#,
        );
        let iface_obj_schema = parse_schema(
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@interfaceObject"])
            type Query { is1: [I] }
            type I @interfaceObject @key(fields: "id") { id: ID! nested: Nested x: Int y: Int }
            type Nested { a: String b: String }
            "#,
        );

        let iface_obj_target =
            CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
                type_name: name!("I"),
            });
        let plain_iface_target = CompositeTypeDefinitionPosition::Interface(
            crate::schema::position::InterfaceTypeDefinitionPosition {
                type_name: name!("I"),
            },
        );

        let concrete_nested = field_elem(&interface_schema, "A", "nested");
        let concrete_x = field_elem(&interface_schema, "A", "x");
        let concrete_y = field_elem(&interface_schema, "A", "y");
        let nested_a = field_elem(&interface_schema, "Nested", "a");
        let nested_b = field_elem(&interface_schema, "Nested", "b");

        let nested_prefix = super::super::SharedPath::new().pushed(concrete_nested);

        // Multi-entry case: prefix + leaf + duplicate leaf + sub-selections on @interfaceObject
        let mut builder = super::super::selection_builder::SelectionBuilder::default();
        builder.insert(&nested_prefix.pushed(nested_a), None);
        builder.insert(&nested_prefix.pushed(nested_b), None);
        builder.insert(
            &super::super::SharedPath::new().pushed(concrete_x.clone()),
            None,
        );
        builder.insert(
            &super::super::SharedPath::new().pushed(concrete_x.clone()),
            None,
        );
        builder.insert(&super::super::SharedPath::new().pushed(concrete_y), None);

        let actual =
            materialize_selection_entries(&iface_obj_schema, &iface_obj_target, builder.entries())
                .expect("concrete-to-@interfaceObject rebasing succeeds");
        let expected =
            materialize_via_add_at_path(&iface_obj_schema, &iface_obj_target, builder.entries())
                .expect("reference @interfaceObject rebasing succeeds");
        assert_eq!(actual, expected);
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(actual.to_string(), "{ nested { a b } x y }");

        // Single-entry fast path also rebases onto @interfaceObject
        let mut single_builder = super::super::selection_builder::SelectionBuilder::default();
        single_builder.insert(&super::super::SharedPath::new().pushed(concrete_x), None);
        let single_actual = materialize_selection_entries(
            &iface_obj_schema,
            &iface_obj_target,
            single_builder.entries(),
        )
        .expect("single-entry @interfaceObject rebasing succeeds");
        assert_eq!(single_actual.to_string(), "{ x }");

        // Plain interface target (without @interfaceObject) must still be rejected
        assert!(
            materialize_selection_entries(
                &interface_schema,
                &plain_iface_target,
                builder.entries()
            )
            .is_err(),
            "concrete field must not rebase onto a plain interface",
        );
    }

    #[test]
    fn materialize_empty_and_non_terminal_entries_preserve_order() {
        let schema = parse_schema(
            r#"
            type Query { a: A c: String d: String }
            type A { b: String }
            "#,
        );

        // 1. Completely empty builder
        let empty_builder = super::super::selection_builder::SelectionBuilder::default();
        let empty_ss =
            materialize_selection_entries(&schema, &query_pos(), empty_builder.entries())
                .expect("empty builder succeeds");
        assert!(empty_ss.selections.is_empty());

        // 2. Non-terminal entry `[a]` with None before `[c]`, followed later by `[a, b]`
        //    must NOT insert `a` early: root order must stay `[c, a]`.
        let a = field_elem(&schema, "Query", "a");
        let b = field_elem(&schema, "A", "b");
        let c = field_elem(&schema, "Query", "c");
        let d = field_elem(&schema, "Query", "d");
        let empty_sel = Arc::new(SelectionSet::empty(
            schema.clone(),
            CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
                type_name: name!("A"),
            }),
        ));

        let mut builder = super::super::selection_builder::SelectionBuilder::default();
        builder.insert(&super::super::SharedPath::new(), None);
        builder.insert(&super::super::SharedPath::new().pushed(a.clone()), None);
        builder.insert(
            &super::super::SharedPath::new().pushed(a.clone()),
            Some(&empty_sel),
        );
        builder.insert(&super::super::SharedPath::new().pushed(c), None);
        builder.insert(&super::super::SharedPath::new().pushed(a).pushed(b), None);
        let root_d = Arc::new(SelectionSet::parse(schema.clone(), query_pos(), "d").unwrap());
        builder.insert(&super::super::SharedPath::new(), Some(&root_d));

        let actual = materialize_selection_entries(&schema, &query_pos(), builder.entries())
            .expect("materialization succeeds");
        let expected = materialize_via_add_at_path(&schema, &query_pos(), builder.entries())
            .expect("reference materialization succeeds");
        assert_eq!(actual, expected);
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(actual.to_string(), "{ c a { b } d }");

        // 3. Single non-terminal entry with None produces an empty selection set
        let mut non_term_only = super::super::selection_builder::SelectionBuilder::default();
        non_term_only.insert(
            &super::super::SharedPath::new().pushed(field_elem(&schema, "Query", "a")),
            None,
        );
        let non_term_ss =
            materialize_selection_entries(&schema, &query_pos(), non_term_only.entries())
                .expect("single non-terminal entry is a no-op");
        assert!(non_term_ss.selections.is_empty());

        // 4. Single empty-path entry with root selections
        let mut root_only = super::super::selection_builder::SelectionBuilder::default();
        root_only.insert(
            &super::super::SharedPath::new(),
            Some(&Arc::new(
                SelectionSet::parse(schema.clone(), query_pos(), "d").unwrap(),
            )),
        );
        let root_ss = materialize_selection_entries(&schema, &query_pos(), root_only.entries())
            .expect("single root selection succeeds");
        assert_eq!(root_ss.to_string(), "{ d }");
        drop(d);
    }

    #[test]
    fn materialize_interleaved_sub_selections_and_conflict_detection() {
        let schema = parse_schema(
            r#"
            type Query { a: A alt: A }
            type A { x: String y: String z: String b: B }
            type B { p: String q: String }
            "#,
        );

        let a_pos = CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: name!("A"),
        });
        let a_elem = field_elem(&schema, "Query", "a");
        let a_path = super::super::SharedPath::new().pushed(a_elem);
        let b_elem = field_elem(&schema, "A", "b");

        let sub_x =
            Arc::new(SelectionSet::parse(schema.clone(), a_pos.clone(), "x b { p }").unwrap());
        let sub_z = Arc::new(SelectionSet::parse(schema.clone(), a_pos, "z").unwrap());

        let mut builder = super::super::selection_builder::SelectionBuilder::default();
        builder.insert(&a_path, Some(&sub_x));
        builder.insert(&a_path.pushed(field_elem(&schema, "A", "y")), None);
        builder.insert(
            &a_path.pushed(b_elem).pushed(field_elem(&schema, "B", "q")),
            None,
        );
        builder.insert(&a_path, Some(&sub_z));

        let actual = materialize_selection_entries(&schema, &query_pos(), builder.entries())
            .expect("interleaved materialization succeeds");
        let expected = materialize_via_add_at_path(&schema, &query_pos(), builder.entries())
            .expect("reference materialization succeeds");
        assert_eq!(actual, expected);
        assert_eq!(actual.to_string(), expected.to_string());
        assert_eq!(actual.to_string(), "{ a { x b { p q } y z } }");

        // Conflicting alias on SubSelections must still error with InternalUnmergeableFields
        let mut conflict_builder = super::super::selection_builder::SelectionBuilder::default();
        conflict_builder.insert(
            &super::super::SharedPath::new()
                .pushed(aliased_field_elem(&schema, "Query", "same", "a")),
            Some(&sub_x),
        );
        conflict_builder.insert(
            &super::super::SharedPath::new()
                .pushed(aliased_field_elem(&schema, "Query", "same", "alt")),
            Some(&sub_z),
        );
        assert!(
            materialize_selection_entries(&schema, &query_pos(), conflict_builder.entries())
                .is_err(),
            "conflicting aliases on sub-selections must fail to merge",
        );
    }

    #[test]
    fn materialize_entity_inputs_deduplicates_shared_keys_and_merges_requires() {
        let s1 = Subgraph::parse_and_expand(
            "S1",
            "http://s1",
            r#"
            type Query { t: T }
            type T @key(fields: "k") { k: ID r: Int }
            "#,
        )
        .expect("S1 parses");
        let s2 = Subgraph::parse_and_expand(
            "S2",
            "http://s2",
            r#"
            extend schema @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@requires", "@external"])
            type Query { q2: Int }
            type T @key(fields: "k") { k: ID r: Int @external a: Int @requires(fields: "r") }
            "#,
        )
        .expect("S2 parses");
        let supergraph = Supergraph::compose(vec![&s1, &s2]).expect("composes");
        let api = supergraph.to_api_schema(Default::default()).expect("api");
        let qg = Arc::new(
            build_federated_query_graph(supergraph.schema.clone(), api, None, None)
                .expect("query graph"),
        );

        let mut graph = FetchGraph::new();
        let s1_name: Arc<str> = Arc::from("S1");
        let s2_name: Arc<str> = Arc::from("S2");
        let s1_schema = qg.schema_by_source(&s1_name).unwrap().clone();
        let s2_schema = qg.schema_by_source(&s2_name).unwrap().clone();

        let r1 = graph.get_or_create_root_group(&s1_name, query_pos());
        let r2 = graph.get_or_create_root_group(&s2_name, query_pos());
        append_parsed_selection(&mut graph, r1, &s1_schema, query_pos(), "t { k r }");
        append_parsed_selection(&mut graph, r2, &s2_schema, query_pos(), "q2");

        let entity = graph.add_entity_group(
            &s2_name,
            vec![FetchDataPathElement::Key(name!("t"), Default::default())],
        );
        let entity_parent: CompositeTypeDefinitionPosition =
            s2_schema.entity_type().unwrap().unwrap().into();
        append_parsed_selection(
            &mut graph,
            entity,
            &s2_schema,
            entity_parent.clone(),
            "... on T { a }",
        );

        let t_pos: CompositeTypeDefinitionPosition = supergraph
            .schema
            .get_type(&name!("T"))
            .unwrap()
            .try_into()
            .unwrap();
        let shared_key =
            Arc::new(SelectionSet::parse(supergraph.schema.clone(), t_pos.clone(), "k").unwrap());
        let req_sel = Arc::new(SelectionSet::parse(supergraph.schema.clone(), t_pos, "r").unwrap());

        // Two incoming edges share the exact same key Arc<SelectionSet>, plus a @requires input.
        graph.add_dependency(
            r1,
            entity,
            vec![
                InputContribution::Requires {
                    source_type_name: name!("T"),
                    conditions: shared_key.clone(),
                    condition_alias_rewrites: Vec::new(),
                    needed_under: Default::default(),
                },
                InputContribution::Requires {
                    source_type_name: name!("T"),
                    conditions: req_sel,
                    condition_alias_rewrites: Vec::new(),
                    needed_under: Default::default(),
                },
            ],
        );
        graph.add_dependency(
            r2,
            entity,
            vec![InputContribution::Requires {
                source_type_name: name!("T"),
                conditions: shared_key,
                condition_alias_rewrites: Vec::new(),
                needed_under: Default::default(),
            }],
        );

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let ctx = query_ctx(&supergraph.schema, &qg, &mut compression, &directives);

        let mut cache = MaterializeCache::default();
        let (requires_ss, rewrites) = graph
            .materialize_entity_inputs(
                &ctx,
                entity,
                &s2_schema,
                &entity_parent,
                &Conditions::Boolean(true),
                &mut cache,
            )
            .expect("materialize_entity_inputs succeeds");
        assert!(rewrites.is_empty());
        assert_eq!(requires_ss.to_string(), "{ ... on T { __typename k r } }");
    }

    #[test]
    fn add_at_path_for_incremental_planner_reuses_existing_prefixes_and_detects_conflicts() {
        let schema = parse_schema(
            r#"
            type Query { a: A alt: A leaf: String }
            type A { x: String y: String z: String }
            "#,
        );
        let a_pos = CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
            type_name: name!("A"),
        });

        let a = field_elem(&schema, "Query", "a");
        let x = field_elem(&schema, "A", "x");
        let y = field_elem(&schema, "A", "y");
        let sub_z = Arc::new(SelectionSet::parse(schema.clone(), a_pos, "z").unwrap());

        let mut ss = SelectionSet::empty(schema.clone(), query_pos());
        ss.add_at_path_for_incremental_planner(&[a.clone(), x.clone()], None)
            .unwrap();
        // Hits existing prefix `a` fast path
        ss.add_at_path_for_incremental_planner(&[a.clone(), y], None)
            .unwrap();
        // Hits duplicate leaf `x` fast path
        ss.add_at_path_for_incremental_planner(&[a.clone(), x], None)
            .unwrap();
        // Hits existing container `a` fast path with non-empty sub-selections
        ss.add_at_path_for_incremental_planner(&[a], Some(&sub_z))
            .unwrap();
        assert_eq!(ss.to_string(), "{ a { x y z } }");

        // Conflicting alias on existing container with sub-selections must still fail
        let same_a = aliased_field_elem(&schema, "Query", "same", "a");
        let same_alt = aliased_field_elem(&schema, "Query", "same", "alt");
        let mut conflict_ss = SelectionSet::empty(schema.clone(), query_pos());
        conflict_ss
            .add_at_path_for_incremental_planner(&[same_a], Some(&sub_z))
            .unwrap();
        assert!(
            conflict_ss
                .add_at_path_for_incremental_planner(&[same_alt], Some(&sub_z))
                .is_err(),
            "conflicting alias at existing key must not silently reuse",
        );

        // Conflicting alias on existing scalar leaf must still fail
        let dup_x = aliased_field_elem(&schema, "A", "dup", "x");
        let dup_y = aliased_field_elem(&schema, "A", "dup", "y");
        let mut leaf_conflict = SelectionSet::empty(
            schema,
            CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
                type_name: name!("A"),
            }),
        );
        leaf_conflict
            .add_at_path_for_incremental_planner(&[dup_x], None)
            .unwrap();
        assert!(
            leaf_conflict
                .add_at_path_for_incremental_planner(&[dup_y], None)
                .is_err(),
            "conflicting alias on scalar leaf must not silently reuse",
        );
    }

    #[test]
    fn prefix_trie_reuses_distinct_inline_fragment_spines_without_rebasing_twice() {
        let super_schema = parse_schema(
            r#"
            type Query { entity: Entity }
            union Entity = Product
            type Product { id: ID! name: String details: Details }
            type Details { weight: Int color: String }
            "#,
        );
        let sub_schema = parse_schema(
            r#"
            type Query { entity: Entity }
            union Entity = Product
            type Product { id: ID! name: String details: Details }
            type Details { weight: Int color: String }
            "#,
        );

        let entity_pos: CompositeTypeDefinitionPosition = super_schema
            .get_type(&name!("Entity"))
            .unwrap()
            .try_into()
            .unwrap();
        let product_pos: CompositeTypeDefinitionPosition = super_schema
            .get_type(&name!("Product"))
            .unwrap()
            .try_into()
            .unwrap();
        let sub_entity_pos: CompositeTypeDefinitionPosition = sub_schema
            .get_type(&name!("Entity"))
            .unwrap()
            .try_into()
            .unwrap();

        let cast1 = inline_fragment_elem(
            &super_schema,
            entity_pos.clone(),
            Some(product_pos.clone()),
            DirectiveList::default(),
        );
        let cast2 = inline_fragment_elem(
            &super_schema,
            entity_pos.clone(),
            Some(product_pos.clone()),
            DirectiveList::default(),
        );
        let details1 = field_elem(&super_schema, "Product", "details");
        let details2 = field_elem(&super_schema, "Product", "details");
        let id = field_elem(&super_schema, "Product", "id");
        let name_field = field_elem(&super_schema, "Product", "name");
        let weight = field_elem(&super_schema, "Details", "weight");
        let color = field_elem(&super_schema, "Details", "color");

        let p1 = super::super::SharedPath::new()
            .pushed(cast1.clone())
            .pushed(id);
        let p2 = super::super::SharedPath::new()
            .pushed(cast2.clone())
            .pushed(name_field);
        let p3 = super::super::SharedPath::new()
            .pushed(cast1)
            .pushed(details1)
            .pushed(weight);
        let p4 = super::super::SharedPath::new()
            .pushed(cast2)
            .pushed(details2)
            .pushed(color);

        let mut builder = super::super::selection_builder::SelectionBuilder::default();
        builder.insert(&p1, None);
        builder.insert(&p2, None);
        builder.insert(&p3, None);
        builder.insert(&p4, None);

        let materialized =
            materialize_selection_entries(&sub_schema, &sub_entity_pos, builder.entries()).unwrap();
        assert_eq!(
            materialized.to_string(),
            "{ ... on Product { id name details { weight color } } }"
        );
    }

    #[test]
    fn materialize_cache_and_direct_trim_requires_match_executable_conversion() {
        let (supergraph_schema, qg) = setup();
        let mut graph = FetchGraph::new();
        let s1: Arc<str> = Arc::from("S1");
        let s2: Arc<str> = Arc::from("S2");
        let s1_schema = qg.schema_by_source(&s1).unwrap().clone();
        let s2_schema = qg.schema_by_source(&s2).unwrap().clone();

        let root = graph.get_or_create_root_group(&s1, query_pos());
        append_parsed_selection(&mut graph, root, &s1_schema, query_pos(), "t { k }");

        let entity_parent: CompositeTypeDefinitionPosition =
            s2_schema.entity_type().unwrap().unwrap().into();
        let t_pos: CompositeTypeDefinitionPosition =
            s1_schema.get_type(&name!("T")).unwrap().try_into().unwrap();
        let shared_key = Arc::new(SelectionSet::parse(s1_schema.clone(), t_pos, "k").unwrap());

        let e1 = graph.add_entity_group(
            &s2,
            vec![FetchDataPathElement::Key(name!("t"), Default::default())],
        );
        let e2 = graph.add_entity_group(
            &s2,
            vec![FetchDataPathElement::Key(name!("t2"), Default::default())],
        );
        for entity in [e1, e2] {
            append_parsed_selection(
                &mut graph,
                entity,
                &s2_schema,
                entity_parent.clone(),
                "... on T { a }",
            );
            graph.add_dependency(
                root,
                entity,
                vec![InputContribution::Requires {
                    source_type_name: name!("T"),
                    conditions: shared_key.clone(),
                    condition_alias_rewrites: Vec::new(),
                    needed_under: Default::default(),
                }],
            );
        }

        let mut compression = SubgraphOperationCompression::Disabled;
        let directives = DirectiveList::default();
        let ctx = query_ctx(&supergraph_schema, &qg, &mut compression, &directives);
        let mut cache = MaterializeCache::default();

        let (req1, _) = graph
            .materialize_entity_inputs(
                &ctx,
                e1,
                &s2_schema,
                &entity_parent,
                &Conditions::Boolean(true),
                &mut cache,
            )
            .unwrap();
        let (req2, _) = graph
            .materialize_entity_inputs(
                &ctx,
                e2,
                &s2_schema,
                &entity_parent,
                &Conditions::Boolean(true),
                &mut cache,
            )
            .unwrap();

        assert_eq!(cache.rebased_inputs.len(), 1);
        assert_eq!(req1.to_string(), "{ ... on T { __typename k } }");
        assert_eq!(req2.to_string(), "{ ... on T { __typename k } }");

        let trimmed = trim_requires(&req1);
        assert_eq!(trimmed.len(), 1);
        let requires_selection::Selection::InlineFragment(frag) = &trimmed[0] else {
            panic!("expected inline fragment");
        };
        assert_eq!(frag.type_condition.as_ref(), Some(&name!("T")));
        assert_eq!(frag.selections.len(), 2);
        assert!(matches!(
            &frag.selections[0],
            requires_selection::Selection::Field(f) if f.name == "__typename"
        ));
        assert!(matches!(
            &frag.selections[1],
            requires_selection::Selection::Field(f) if f.name == "k"
        ));
    }
}
