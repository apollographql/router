//! Field-by-field query planner using BULB (Beam search Using Limited
//! discrepancy Backtracking).
//!
//! The planner walks the operation one selection at a time, routing each
//! field or inline fragment to a subgraph via the federated query graph.
//! Each multi-option selection is a decision point; BULB revisits
//! alternatives under a fuel budget that only starts burning once a first
//! complete plan exists.
//!
//! # Architecture
//!
//! The system is layered bottom-up:
//!
//! - `bulb_search`: Generic beam search engine parameterized by a
//!   `BulbSearchSpace` trait. Knows nothing about federation.
//!
//! - `shared_path`: Immutable, structurally-shared path segments used
//!   by the fetch graph to track where selections sit in the response.
//!
//! - `fetch_graph`: Mutable graph of fetch groups (subgraph calls)
//!   with an undo log for checkpoint/rollback during search. Each node
//!   is a fetch group; edges encode data dependencies.
//!
//! - `field_routing`: The `BulbSearchSpace` implementation. Routes
//!   selections through the query graph, enumerating subgraph edges and
//!   key hops as options, committing choices into the fetch graph, and
//!   managing the pending-selection stack.
//!
//! - This module: entry point (`build_bulb_plan`) that seeds the
//!   initial state from the operation root and materializes the
//!   finished fetch graph into a `QueryPlan`.
//!

pub mod bulb_search;
pub(crate) mod defer;
pub(crate) mod fetch_graph;
pub(crate) mod field_routing;
pub mod shared_path;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use bulb_search::BulbConfig;
use bulb_search::BulbTermination;
use bulb_search::bulb_search;
use fetch_graph::FetchGraph;
use field_routing::FieldRoutingSearchSpace;
use field_routing::state::PendingSelection;
use field_routing::state::PlanState;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use tracing::debug;

use crate::error::FederationError;
use crate::operation::DirectiveList;
use crate::operation::Field;
use crate::operation::FieldSelection;
use crate::operation::HasSelectionKey;
use crate::operation::InlineFragment;
use crate::operation::InlineFragmentSelection;
use crate::operation::Selection;
use crate::operation::SelectionId;
use crate::operation::SelectionSet;
use crate::query_graph::QueryGraphNodeType;
use crate::query_plan::PlanNode;
use crate::query_plan::QueryPlanCost;
use crate::query_plan::query_planner::IncrementalPlannerConfig;
use crate::query_plan::query_planner::SubgraphOperationCompression;
use crate::query_plan::query_planning_traversal::QueryPlanningParameters;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;

/// The BULB planner's result: the materialized plan (None when the
/// operation resolves to nothing) and its structural cost.
pub(crate) struct BulbPlan {
    pub(crate) plan: Option<PlanNode>,
    pub(crate) cost: QueryPlanCost,
}

/// Subgraph operation naming state spanning one whole query plan. Mutation
/// planning runs one BULB search per group of root fields; sharing this across
/// those searches keeps generated operation names (`{name}__{subgraph}__{n}`)
/// and fetch ids (referenced by deferred blocks' `depends`) unique per plan
/// instead of restarting the counters per search.
pub(crate) struct OperationNaming {
    compression: SubgraphOperationCompression,
    counter: u32,
    fetch_id_counter: u64,
}

impl OperationNaming {
    pub(crate) fn new(generate_query_fragments: bool) -> Self {
        Self {
            compression: if generate_query_fragments {
                SubgraphOperationCompression::GenerateFragments
            } else {
                SubgraphOperationCompression::Disabled
            },
            counter: 0,
            fetch_id_counter: 0,
        }
    }
}

/// Fuel and deadline shared by every search of one operation.
pub(crate) struct BulbBudget {
    fuel: u64,
    deadline: Option<Instant>,
    started: bool,
}

impl BulbBudget {
    pub(crate) fn new(config: &IncrementalPlannerConfig) -> Self {
        Self {
            fuel: config.fuel,
            deadline: config.timeout.map(|timeout| Instant::now() + timeout),
            started: false,
        }
    }
}

/// Entry point for the field-routing BULB planner: drives query planning
/// field-by-field via BULB on the `FieldRoutingSearchSpace`.
#[tracing::instrument(level = "debug", skip_all, name = "build_bulb_plan")]
pub(crate) fn build_bulb_plan(
    parameters: &QueryPlanningParameters,
    selection_set: &SelectionSet,
    root_kind: SchemaRootDefinitionKind,
    naming: &mut OperationNaming,
    budget: &mut BulbBudget,
    has_defers: bool,
) -> Result<BulbPlan, FederationError> {
    debug!(
        selections = selection_set.selections.len(),
        root_kind = ?root_kind,
        "entering build_bulb_plan",
    );

    let query_graph = &parameters.federated_query_graph;
    let supergraph_schema = &parameters.supergraph_schema;

    // Normalization skips the sibling-typename strip for the incremental
    // planner (see `normalize_operation`), so __typename selections arrive
    // inline and route like any other field.
    let search_space = FieldRoutingSearchSpace {
        cached_query_graph: field_routing::cached_query_graph::CachedQueryGraph::new(
            query_graph.clone(),
            parameters.override_conditions.clone(),
        ),
        supergraph_schema: supergraph_schema.clone(),
        inconsistent_abstract_types: parameters
            .abstract_types_with_inconsistent_runtime_types
            .clone(),
        connector_index: parameters.connector_index.clone(),
        caches: field_routing::PlannerCaches::new(),
        disabled_subgraphs: parameters.disabled_subgraphs.clone(),
        // The whole operation, not just this search's selections: mutation
        // planning runs one search per group of root fields.
        response_keys: field_routing::response_keys::OperationResponseKeys::new(
            &parameters.operation.selection_set,
            supergraph_schema,
        ),
    };

    let root_qg_node = parameters.head;
    let root_node_data = query_graph.node_weight(root_qg_node)?;
    let initial = match &root_node_data.type_ {
        QueryGraphNodeType::SchemaType(pos) => {
            let root_type: CompositeTypeDefinitionPosition = pos.clone().try_into()?;
            let mut graph = FetchGraph::new();
            let fetch_node = graph.get_or_create_root_group(&root_node_data.source, root_type);
            let pending = root_pending_selections(selection_set, root_qg_node, fetch_node);
            PlanState::with_graph(graph, pending)
        }
        // A FederatedRootType head fans out to per-subgraph roots via
        // SubgraphEnteringTransition edges; commit_choice creates the root
        // fetch group from the chosen subgraph, so the placeholder is unused.
        QueryGraphNodeType::FederatedRootType(_) => PlanState::new(root_pending_selections(
            selection_set,
            root_qg_node,
            NodeIndex::end(),
        )),
    };
    run_bulb_and_finalize(
        &search_space,
        parameters,
        selection_set,
        initial,
        naming,
        budget,
        has_defers,
    )
}

/// Run BULB search on the initial state and finalize into a `BulbPlan`.
#[tracing::instrument(level = "debug", skip_all, name = "run_bulb_and_finalize")]
fn run_bulb_and_finalize(
    search_space: &FieldRoutingSearchSpace,
    parameters: &QueryPlanningParameters,
    selection_set: &SelectionSet,
    initial: PlanState,
    naming: &mut OperationNaming,
    budget: &mut BulbBudget,
    has_defers: bool,
) -> Result<BulbPlan, FederationError> {
    let config = BulbConfig {
        beam_width: parameters.config.incremental_planner.beam_width,
        fuel: budget.fuel,
        timeout: budget
            .deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now())),
    };

    debug!(
        pending = initial.pending.len(),
        beam_width = config.beam_width,
        fuel = config.fuel,
        "starting BULB search",
    );

    // A later search can start too close to the shared deadline to find a
    // first plan. It then gets the configured timeout for one, as the first
    // search did.
    let retry = (budget.started && budget.deadline.is_some()).then(|| initial.clone());
    budget.started = true;
    let (mut result, mut stats) = bulb_search(
        search_space,
        initial,
        config,
        parameters.check_for_cooperative_cancellation,
    );
    if let Some(initial) = retry
        && result.is_none()
        && stats.termination == BulbTermination::TimedOut
    {
        let first_plan_only = BulbConfig {
            beam_width: parameters.config.incremental_planner.beam_width,
            fuel: 0,
            timeout: parameters.config.incremental_planner.timeout,
        };
        (result, stats) = bulb_search(
            search_space,
            initial,
            first_plan_only,
            parameters.check_for_cooperative_cancellation,
        );
    }

    // Accumulate: mutation planning runs one search per group of root fields and
    // the statistics span the whole operation. `evaluated_plan_count` counts
    // terminal candidates; `evaluated_plan_paths` counts decision points
    // expanded and scored, the beam-search analog of the exhaustive
    // planner's evaluated-path count (both measure how much of the search
    // space was explored).
    let evaluated = &parameters.statistics.evaluated_plan_count;
    evaluated.set(evaluated.get() + stats.evaluated_plans);
    let evaluated_paths = &parameters.statistics.evaluated_plan_paths;
    evaluated_paths.set(evaluated_paths.get() + stats.expansions);
    // The searches of one operation draw on one budget, so each spends what
    // the previous ones left.
    if let Some(consumed) = stats.fuel_consumed() {
        budget.fuel = budget.fuel.saturating_sub(consumed);
        let fuel_consumed = &parameters.statistics.fuel_consumed;
        fuel_consumed.set(Some(fuel_consumed.get().unwrap_or(0) + consumed));
        parameters.statistics.fuel_remaining.set(Some(budget.fuel));
    }

    if matches!(stats.termination, BulbTermination::Cancelled) {
        return Err(crate::error::SingleFederationError::PlanningCancelled.into());
    }

    let (mut result, stats) =
        unwrap_plan(result, stats, !parameters.disabled_subgraphs.is_empty())?;

    debug!(
        pending_remaining = result.pending.len(),
        dropped_fields = result.dropped_fields,
        evaluated_plans = stats.evaluated_plans,
        expansions = stats.expansions,
        effort = stats.effort,
        termination = ?stats.termination,
        fetch_nodes = result.graph.node_count(),
        fetch_edges = result.graph.edge_count(),
        "BULB search complete",
    );

    // Unreachable: bulb_search only records candidates that pass
    // is_complete, which for PlanState is exactly this condition. Kept as a
    // hard internal error (never a plausible planner outcome like
    // NoPlanFoundWithDisabledSubgraphs) so an engine bug cannot masquerade
    // as an expected planning result.
    debug_assert!(
        result.dropped_fields == 0 && result.pending.is_empty(),
        "bulb_search returned an incomplete candidate as best",
    );
    if result.dropped_fields > 0 || !result.pending.is_empty() {
        return Err(FederationError::internal(format!(
            "BULB planner returned an incomplete plan: \
             {} dropped selection(s), {} unplanned selection(s)",
            result.dropped_fields,
            result.pending.len(),
        )));
    }

    result
        .graph
        .absorb_covered_connector_fetches(&parameters.connector_index);
    result.graph.merge_and_batch();

    // Build DeferInfo from the selection set actually being planned (already
    // typename-restored): for mutations that is one group of root fields
    // split from the operation, so each sequential step only sees its own
    // defer blocks.
    let defer_info = has_defers
        .then(|| defer::build_defer_info(selection_set, parameters.client_labels.clone()))
        .transpose()?;

    let mut build_ctx = fetch_graph::plan_builder::PlanBuildContext {
        supergraph_schema: &parameters.supergraph_schema,
        query_graph: &parameters.federated_query_graph,
        root_kind: parameters.operation.root_kind,
        variable_definitions: &parameters.operation.variables,
        operation_directives: &parameters.operation.directives,
        operation_name: &parameters.operation.name,
        operation_compression: &mut naming.compression,
        operation_counter: naming.counter,
        fetch_id_counter: naming.fetch_id_counter,
        fetch_id_generator: parameters.fetch_id_generator.clone(),
        // Generated subgraph operations are valid by construction, so
        // production always skips the O(n) re-validation. Debug builds
        // still assert validity in into_document_unchecked /
        // generate_fragments_unchecked; unit tests flip this flag to
        // exercise the validating path.
        skip_validation: true,
    };
    let (plan, cost) = result
        .graph
        .to_query_plan_with_defer(&mut build_ctx, defer_info.as_ref())?;
    naming.counter = build_ctx.operation_counter;
    naming.fetch_id_counter = build_ctx.fetch_id_counter;

    Ok(BulbPlan { plan, cost })
}

/// Root fields of a mutation, split into groups planned by one search each.
/// Mutation root fields execute serially in document order, so the groups
/// keep that order and their fetches run one after another. Consecutive
/// unconditional fields that a single GraphQL subgraph resolves share a
/// group, and a guarded repeat of one of them folds into it. Any other field
/// is its own group.
pub(crate) fn mutation_root_groups(
    parameters: &QueryPlanningParameters,
    has_defers: bool,
) -> Result<Vec<SelectionSet>, FederationError> {
    // With subgraphs disabled, a group could tie a field that cannot plan to
    // the routing choices of the fields before it.
    let grouping = !has_defers && parameters.disabled_subgraphs.is_empty();
    let mut groups: Vec<SelectionSet> = Vec::new();
    let mut open_owner = None;
    let mut open_names = HashSet::new();
    for split in parameters
        .operation
        .selection_set
        .clone()
        .split_top_level_fields()
    {
        let root = grouping.then(|| root_field(&split)).flatten();
        let owner = match &root {
            Some((field, _)) => root_field_owner(parameters, &field.field)?,
            None => None,
        };
        let name = root
            .as_ref()
            .map(|(field, _)| field.field.response_name().clone());
        let unconditional = root
            .as_ref()
            .is_some_and(|(_, guards)| guards.iter().all(|d| d.is_empty()));
        let own_guards_only = root
            .as_ref()
            .is_some_and(|(_, guards)| guarded_only_on_the_field(guards));
        let unguarded = root
            .filter(|_| !unconditional)
            .and_then(|(field, guards)| guards_moved_to_children(field, guards));
        let joins = owner.is_some() && owner == open_owner;
        let repeat = unguarded.filter(|field| {
            joins
                && groups
                    .last()
                    .is_some_and(|group| group.selections.contains_key(field.key()))
        });
        let new_name = name.as_ref().is_some_and(|name| !open_names.contains(name));
        match (groups.last_mut(), repeat) {
            (Some(group), Some(repeat)) => group.add_local_selection(&repeat)?,
            (Some(group), None) if joins && own_guards_only && new_name => {
                group.add_local_selection_set(&split)?;
                open_names.extend(name);
            }
            _ => {
                open_owner = owner.filter(|_| own_guards_only);
                open_names = name.into_iter().collect();
                groups.push(split);
            }
        }
    }
    Ok(groups)
}

/// The field of a split root selection, with the directives of each
/// fragment around it and then its own.
fn root_field(split: &SelectionSet) -> Option<(&FieldSelection, Vec<DirectiveList>)> {
    let mut guards = Vec::new();
    let mut selection = split.selections.values().next()?;
    loop {
        match selection {
            Selection::Field(field) => {
                guards.push(field.field.directives.clone());
                return Some((field, guards));
            }
            Selection::InlineFragment(fragment) => {
                guards.push(fragment.inline_fragment.directives.clone());
                selection = fragment.selection_set.selections.values().next()?;
            }
        }
    }
}

/// Whether the only guards are `@include`/`@skip` on the field itself. Those
/// stay on the field inside the shared fetch, so the subgraph applies them.
fn guarded_only_on_the_field(guards: &[DirectiveList]) -> bool {
    let Some((own, fragments)) = guards.split_last() else {
        return false;
    };
    fragments.iter().all(|directives| directives.is_empty())
        && own
            .iter()
            .all(|directive| directive.name == "include" || directive.name == "skip")
}

/// The field without its `@include`/`@skip` guards, which wrap its
/// sub-selections instead. Merged into an earlier unconditional selection
/// of the same response key, the mutation then runs once.
fn guards_moved_to_children(
    field: &FieldSelection,
    guards: Vec<DirectiveList>,
) -> Option<Selection> {
    let only_conditions = guards
        .iter()
        .flat_map(|directives| directives.iter())
        .all(|directive| directive.name == "include" || directive.name == "skip");
    if !only_conditions {
        return None;
    }
    let mut sub_selections = field.selection_set.clone();
    for directives in guards.into_iter().rev().filter(|d| !d.is_empty()) {
        let Some(inner) = sub_selections else { break };
        let guard = InlineFragment {
            schema: inner.schema.clone(),
            parent_type_position: inner.type_position.clone(),
            type_condition_position: None,
            directives,
            selection_id: SelectionId::new(),
        };
        let wrapped = InlineFragmentSelection::new(guard, inner);
        sub_selections = Some(SelectionSet::from_selection(
            wrapped.selection_set.type_position.clone(),
            Selection::InlineFragment(Arc::new(wrapped)),
        ));
    }
    let unguarded = field.field.with_updated_directives(DirectiveList::new());
    Some(Selection::from_field(unguarded, sub_selections))
}

/// The subgraph a root field must be fetched from, when exactly one
/// non-connector subgraph can resolve it.
fn root_field_owner(
    parameters: &QueryPlanningParameters,
    field: &Field,
) -> Result<Option<Arc<str>>, FederationError> {
    if parameters
        .connector_index
        .by_field(field.field_position.type_name(), field.name())
        .is_some()
    {
        return Ok(None);
    }
    let graph = &parameters.federated_query_graph;
    let mut owner = None;
    for edge in graph.subgraph_entering_transitions(parameters.head) {
        if graph
            .edge_for_field(edge.target(), field, &parameters.override_conditions)
            .is_some()
        {
            if owner.is_some() {
                return Ok(None);
            }
            owner = Some(graph.node_weight(edge.target())?.source.clone());
        }
    }
    Ok(owner.filter(|owner| !parameters.connector_index.is_connector_subgraph(owner)))
}

/// Unwrap an `Option<PlanState>`, returning an appropriate error when
/// no plan was found.
fn unwrap_plan(
    result: Option<PlanState>,
    stats: bulb_search::BulbStats,
    has_disabled_subgraphs: bool,
) -> Result<(PlanState, bulb_search::BulbStats), FederationError> {
    match result {
        Some(r) => Ok((r, stats)),
        None => {
            if has_disabled_subgraphs {
                Err(crate::error::SingleFederationError::NoPlanFoundWithDisabledSubgraphs.into())
            } else {
                Err(FederationError::internal(
                    "BULB planner could not find any complete plan",
                ))
            }
        }
    }
}

/// One pending entry per top-level selection, anchored at the operation
/// root and reversed so the first selection is popped first.
fn root_pending_selections(
    selection_set: &SelectionSet,
    root_qg_node: NodeIndex,
    fetch_node: NodeIndex,
) -> Vec<PendingSelection> {
    selection_set
        .selections
        .values()
        .rev()
        .map(|sel| PendingSelection::root(sel.clone(), root_qg_node, fetch_node))
        .collect()
}
