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

use bulb_search::BulbConfig;
use bulb_search::BulbTermination;
use bulb_search::bulb_search;
use fetch_graph::FetchGraph;
use field_routing::FieldRoutingSearchSpace;
use field_routing::state::PendingSelection;
use field_routing::state::PlanState;
use petgraph::graph::NodeIndex;
use tracing::debug;

use crate::error::FederationError;
use crate::operation::SelectionSet;
use crate::query_graph::QueryGraphNodeType;
use crate::query_plan::PlanNode;
use crate::query_plan::QueryPlanCost;
use crate::query_plan::query_planner::IncrementalPlannerStrategy;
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
/// planning runs one BULB search per top-level field; sharing this across
/// those searches keeps generated operation names (`{name}__{subgraph}__{n}`)
/// and fetch ids (referenced by deferred blocks' `depends`) unique per plan
/// instead of restarting the counters per field.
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

/// Entry point for the field-routing BULB planner: drives query planning
/// field-by-field via BULB on the `FieldRoutingSearchSpace`.
#[tracing::instrument(level = "debug", skip_all, name = "build_bulb_plan")]
pub(crate) fn build_bulb_plan(
    parameters: &QueryPlanningParameters,
    selection_set: &SelectionSet,
    root_kind: SchemaRootDefinitionKind,
    naming: &mut OperationNaming,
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
        // planning runs one search per top-level field.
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
        search_space,
        parameters,
        selection_set,
        initial,
        root_kind,
        naming,
        has_defers,
    )
}

/// Run BULB search on the initial state and finalize into a `BulbPlan`.
#[tracing::instrument(level = "debug", skip_all, name = "run_bulb_and_finalize")]
fn run_bulb_and_finalize(
    search_space: FieldRoutingSearchSpace,
    parameters: &QueryPlanningParameters,
    selection_set: &SelectionSet,
    initial: PlanState,
    root_kind: SchemaRootDefinitionKind,
    naming: &mut OperationNaming,
    has_defers: bool,
) -> Result<BulbPlan, FederationError> {
    let config = BulbConfig {
        beam_width: parameters.config.incremental_planner.beam_width,
        fuel: parameters.config.incremental_planner.fuel,
        timeout: parameters.config.incremental_planner.timeout,
    };

    debug!(
        pending = initial.pending.len(),
        beam_width = config.beam_width,
        fuel = config.fuel,
        "starting BULB search",
    );

    let fuel = config.fuel;
    if parameters.config.incremental_planner.strategy == IncrementalPlannerStrategy::Greedy {
        let mut state = initial.snapshot();
        let check = || parameters.check_cancellation();
        if search_space.plan_greedily(&mut state, &check)? {
            debug!(
                fetch_nodes = state.graph.node_count(),
                fetch_edges = state.graph.edge_count(),
                "greedy pass complete",
            );
            let evaluated = &parameters.statistics.evaluated_plan_count;
            evaluated.set(evaluated.get() + 1);
            let PlanState { graph, .. } = state;
            drop(initial);
            drop(search_space);
            return finalize(
                graph,
                parameters,
                selection_set,
                root_kind,
                naming,
                has_defers,
            );
        }
        debug!("greedy pass could not plan the operation, falling back to BULB search");
    }
    let (result, stats) = bulb_search(
        &search_space,
        initial,
        config,
        parameters.check_for_cooperative_cancellation,
    );
    drop(search_space);

    // Accumulate: mutation planning runs one search per top-level field and
    // the statistics span the whole operation. `evaluated_plan_count` counts
    // terminal candidates; `evaluated_plan_paths` counts decision points
    // expanded and scored, the beam-search analog of the exhaustive
    // planner's evaluated-path count (both measure how much of the search
    // space was explored).
    let evaluated = &parameters.statistics.evaluated_plan_count;
    evaluated.set(evaluated.get() + stats.evaluated_plans);
    let evaluated_paths = &parameters.statistics.evaluated_plan_paths;
    evaluated_paths.set(evaluated_paths.get() + stats.expansions);
    // Every search shares one budget, so the search that consumed the most
    // is also the one closest to running out.
    if let Some(consumed) = stats.fuel_consumed() {
        let fuel_consumed = &parameters.statistics.fuel_consumed;
        let consumed = fuel_consumed.get().map_or(consumed, |c| c.max(consumed));
        fuel_consumed.set(Some(consumed));
        parameters
            .statistics
            .fuel_remaining
            .set(Some(fuel.saturating_sub(consumed)));
    }

    if matches!(stats.termination, BulbTermination::Cancelled) {
        return Err(crate::error::SingleFederationError::PlanningCancelled.into());
    }

    let (result, stats) = unwrap_plan(result, stats, !parameters.disabled_subgraphs.is_empty())?;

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

    let PlanState { graph, .. } = result;
    finalize(
        graph,
        parameters,
        selection_set,
        root_kind,
        naming,
        has_defers,
    )
}

/// Materialize a complete plan's fetch graph into a `BulbPlan`.
fn finalize(
    mut graph: FetchGraph,
    parameters: &QueryPlanningParameters,
    selection_set: &SelectionSet,
    root_kind: SchemaRootDefinitionKind,
    naming: &mut OperationNaming,
    has_defers: bool,
) -> Result<BulbPlan, FederationError> {
    graph.absorb_covered_connector_fetches(&parameters.connector_index);
    graph.merge_sibling_entities();

    // Build DeferInfo from the selection set actually being planned (already
    // typename-restored): for mutations that is a single top-level field
    // split from the operation, so each sequential step only sees its own
    // defer blocks.
    let defer_info = has_defers
        .then(|| defer::build_defer_info(selection_set, parameters.client_labels.clone()))
        .transpose()?;

    let mut build_ctx = fetch_graph::plan_builder::PlanBuildContext {
        supergraph_schema: &parameters.supergraph_schema,
        query_graph: &parameters.federated_query_graph,
        root_kind,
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
        steps: (parameters.config.incremental_planner.strategy
            == IncrementalPlannerStrategy::Greedy)
            .then_some(parameters.config.incremental_planner.merge),
    };
    let (mut plan, cost) = graph.to_query_plan_with_defer(&mut build_ctx, defer_info.as_ref())?;
    drop(graph);
    drop(defer_info);
    // The greedy strategy sends entity fetches to the same subgraph that run
    // in parallel as one request.
    if parameters.config.incremental_planner.strategy == IncrementalPlannerStrategy::Greedy
        && let Some(plan) = plan.as_mut()
    {
        crate::query_plan::entity_batch::batch_entity_fetches(
            plan,
            parameters.federated_query_graph.subgraph_schemas(),
            &parameters.fetch_id_generator,
        )?;
    }
    naming.counter = build_ctx.operation_counter;
    naming.fetch_id_counter = build_ctx.fetch_id_counter;

    Ok(BulbPlan { plan, cost })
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
