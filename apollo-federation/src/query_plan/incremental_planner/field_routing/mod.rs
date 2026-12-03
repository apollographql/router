//! Field-level routing as a BULB search space.
//!
//! The planner walks the operation selection-by-selection ("pendings"),
//! consulting the query graph for where each field can be resolved:
//! - [`state`]: mutable search state (pending stack, checkpoints).
//! - [`conditions`]: condition satisfiability for @requires / @key.
//! - [`requires`]: hop-edge inputs and condition paths.
//!
//! This file holds the search-space type. Routing enumeration, commit
//! logic, and the BulbSearchSpace implementation build on this skeleton
//! in later changes.

pub(super) mod cached_query_graph;
mod commit;
mod conditions;
mod connect;
pub(super) mod context;
mod fork;
mod greedy;
mod requires;
pub(super) mod response_keys;
mod routing;
pub(super) mod state;
#[cfg(test)]
mod test_support;
mod type_conditions;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::schema::ExtendedType;
use cached_query_graph::CachedQueryGraph;
use hashbrown::HashMap;
use hashbrown::HashSet;
use petgraph::graph::NodeIndex;
use routing::RoutingChoice;
pub(crate) use state::PendingSelection;
use state::PlanCheckpoint;
pub(crate) use state::PlanState;
use tracing::debug;
use tracing::trace;

use super::bulb_search::AdvanceResult;
use super::bulb_search::BulbSearchSpace;
use super::shared_path::SharedPath;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::operation::Field;
use crate::operation::InlineFragment;
use crate::operation::Selection;
use crate::operation::SelectionId;
use crate::operation::SelectionSet;
use crate::query_graph::graph_path::operation::OpPathElement;
use crate::query_plan::QueryPlanCost;
use crate::schema::ValidFederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;

pub(super) fn try_get_composite_type(
    schema: &ValidFederationSchema,
    type_name: &Name,
) -> Option<CompositeTypeDefinitionPosition> {
    use crate::schema::position::InterfaceTypeDefinitionPosition;
    use crate::schema::position::ObjectTypeDefinitionPosition;
    use crate::schema::position::UnionTypeDefinitionPosition;

    match schema.schema().types.get(type_name)? {
        ExtendedType::Object(_) => Some(
            ObjectTypeDefinitionPosition {
                type_name: type_name.clone(),
            }
            .into(),
        ),
        ExtendedType::Interface(_) => Some(
            InterfaceTypeDefinitionPosition {
                type_name: type_name.clone(),
            }
            .into(),
        ),
        ExtendedType::Union(_) => Some(
            UnionTypeDefinitionPosition {
                type_name: type_name.clone(),
            }
            .into(),
        ),
        ExtendedType::Scalar(_) | ExtendedType::Enum(_) | ExtendedType::InputObject(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Cache key types
// ---------------------------------------------------------------------------

/// Cache key comparing/hashing by `Arc` pointer identity while owning the
/// `Arc`: ownership keeps the allocation alive for the cache's lifetime, so
/// the address can't be reused after a drop.
pub(super) struct ArcKey<T>(pub(super) Arc<T>);

impl<T> ArcKey<T> {
    pub(super) fn new(value: &Arc<T>) -> Self {
        Self(value.clone())
    }
}

impl<T> Clone for ArcKey<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> PartialEq for ArcKey<T> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<T> Eq for ArcKey<T> {}

impl<T> std::hash::Hash for ArcKey<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

pub(super) type ConditionsKey = ArcKey<SelectionSet>;

/// Pointer-identity key for a `Selection`, owning the inner Arc.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum SelectionArcKey {
    Field(ArcKey<crate::operation::FieldSelection>),
    InlineFragment(ArcKey<crate::operation::InlineFragmentSelection>),
}

impl SelectionArcKey {
    pub(super) fn new(selection: &Selection) -> Self {
        match selection {
            Selection::Field(field) => Self::Field(ArcKey::new(field)),
            Selection::InlineFragment(frag) => Self::InlineFragment(ArcKey::new(frag)),
        }
    }
}

// ---------------------------------------------------------------------------
// Planner caches
// ---------------------------------------------------------------------------

type RoutingOptionsCache = RefCell<
    HashMap<
        (
            NodeIndex,
            SelectionArcKey,
            Option<ArcKey<std::collections::HashSet<Name>>>,
            // Context-anchor fingerprint: enumeration consults the anchor
            // via needs_context_isolation, so it is part of the identity.
            (Option<Name>, bool),
        ),
        Arc<Vec<RoutingChoice>>,
    >,
>;

type KeyHopCache = RefCell<HashMap<(NodeIndex, RoutingSiteKey), Arc<Vec<RoutingChoice>>>>;
type CanSatisfyCache = RefCell<HashMap<(ConditionsKey, Name, Arc<str>), bool>>;
type ConditionsRoutableCache =
    RefCell<HashMap<(NodeIndex, ArcKey<crate::operation::SelectionMap>), bool>>;
type StrandedCache =
    RefCell<HashMap<(NodeIndex, ArcKey<crate::operation::SelectionMap>), Arc<Vec<Selection>>>>;

/// Monotonically-growing caches for computations that depend on search-space
/// state or that reference routing types. These live on
/// FieldRoutingSearchSpace (not PlanState) so checkpoint/rollback never
/// touches them.
pub(super) struct PlannerCaches {
    pub(super) routing_options: RoutingOptionsCache,
    key_hops: KeyHopCache,
    pub(super) can_satisfy: CanSatisfyCache,
    pub(super) conditions_routable: ConditionsRoutableCache,
    /// Stranded parts of a selection set at a query graph node, for
    /// `fork_stranded_children`. The walk recurses through keyless
    /// subtrees, and every level of a deep subtree asks about the levels
    /// below it.
    pub(super) stranded: StrandedCache,
    pub(super) key_hops_in_flight: RefCell<HashSet<(NodeIndex, RoutingSiteKey)>>,
    pub(super) guard_hits: std::cell::Cell<u64>,
    /// Sorted possible runtime type names per composite type in the
    /// supergraph schema, for narrowing. Computed on demand, immutable per
    /// session; `child_possible_types` runs on every dispatch, so building
    /// the sorted Vec fresh each time dominated allocation on small graphs.
    pub(super) possible_type_names: RefCell<HashMap<Name, Arc<Vec<Name>>>>,
    /// Whether a field resolves in more than one subgraph, by (parent
    /// type, field). Asked on every dispatch along a shareable path.
    pub(super) fields_in_multiple_subgraphs: RefCell<HashMap<(Name, Name), bool>>,
    /// Greedy planner: steps until each field is ready, per query graph
    /// node (see `greedy::RouteCosts`).
    pub(super) route_costs: RefCell<HashMap<NodeIndex, Arc<greedy::RouteCosts>>>,
}

impl PlannerCaches {
    pub(crate) fn new() -> Self {
        Self {
            routing_options: RefCell::new(HashMap::new()),
            key_hops: RefCell::new(HashMap::new()),
            can_satisfy: RefCell::new(HashMap::new()),
            conditions_routable: RefCell::new(HashMap::new()),
            stranded: RefCell::new(HashMap::new()),
            key_hops_in_flight: RefCell::new(HashSet::new()),
            guard_hits: std::cell::Cell::new(0),
            possible_type_names: RefCell::new(HashMap::new()),
            fields_in_multiple_subgraphs: RefCell::new(HashMap::new()),
            route_costs: RefCell::new(HashMap::new()),
        }
    }
}

// ---------------------------------------------------------------------------
// Search space
// ---------------------------------------------------------------------------

/// Type position and schema at a query graph node.
pub(super) struct NodeSource {
    pub(super) subgraph: Arc<str>,
    pub(super) type_pos: CompositeTypeDefinitionPosition,
    pub(super) schema: ValidFederationSchema,
}

/// Search space presenting field-level routing decisions as a BULB problem.
pub(crate) struct FieldRoutingSearchSpace {
    pub(crate) cached_query_graph: CachedQueryGraph,
    pub(crate) supergraph_schema: ValidFederationSchema,
    /// Abstract types whose runtime members differ between subgraphs, from
    /// supergraph analysis. Drives the cross-subgraph intersection filter
    /// (see [`state::TypeNarrowing`]).
    pub(crate) inconsistent_abstract_types: Arc<apollo_compiler::collections::IndexSet<Name>>,
    pub(super) connector_index: Arc<crate::connectors::index::ConnectorIndex>,
    pub(super) caches: PlannerCaches,
    /// Subgraphs the caller disabled: enumeration never routes into them.
    pub(crate) disabled_subgraphs: apollo_compiler::collections::IndexSet<Arc<str>>,
    /// Response keys the client operation claims, for @requires aliasing.
    pub(crate) response_keys: response_keys::OperationResponseKeys,
}

/// Identity of the selection a key-hop enumeration serves; paired with the
/// origin node in the in-flight cycle guard.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum RoutingSiteKey {
    Field(Name),
    InlineFragment(Option<Name>),
}

impl RoutingSiteKey {
    pub(super) fn of(selection: &Selection) -> Self {
        match selection {
            Selection::Field(f) => Self::Field(f.field.name().clone()),
            Selection::InlineFragment(f) => Self::InlineFragment(
                f.inline_fragment
                    .type_condition_position
                    .as_ref()
                    .map(|pos| pos.type_name().clone()),
            ),
        }
    }
}

impl FieldRoutingSearchSpace {
    pub(super) fn qg(&self) -> &crate::query_graph::QueryGraph {
        &self.cached_query_graph.query_graph
    }

    pub(super) fn node_source(&self, node: NodeIndex) -> Result<NodeSource, FederationError> {
        let data = self.qg().node_weight(node)?;
        Ok(NodeSource {
            subgraph: data.source.clone(),
            type_pos: data.type_.clone().try_into()?,
            schema: self.qg().schema_by_source(&data.source)?.clone(),
        })
    }

    /// Whether a selection at `node` may be duplicated into a second root
    /// fetch. Only query roots are side-effect free; a second mutation or
    /// subscription root fetch would run the operation twice.
    pub(super) fn root_may_duplicate(&self, node: NodeIndex) -> Result<bool, FederationError> {
        Ok(match self.qg().node_weight(node)?.type_ {
            crate::query_graph::QueryGraphNodeType::FederatedRootType(kind) => {
                kind == crate::schema::position::SchemaRootDefinitionKind::Query
            }
            crate::query_graph::QueryGraphNodeType::SchemaType(_) => true,
        })
    }

    /// Select `__typename` in `fetch_node` at `base_path` so the executor
    /// can identify the concrete type for entity representations.
    pub(super) fn append_typename(
        &self,
        state: &mut PlanState,
        fetch_node: NodeIndex,
        base_path: &SharedPath<Arc<OpPathElement>>,
        source: &NodeSource,
    ) {
        let typename = Arc::new(OpPathElement::Field(Field::new_introspection_typename(
            &source.schema,
            &source.type_pos,
            None,
        )));
        state
            .graph
            .append_selection(fetch_node, &base_path.pushed(typename), None);
    }

    /// Op path at which selections enter an entity fetch group: entity
    /// fetches start from the `_Entity` union, so everything nests under a
    /// `... on <ConcreteType>` condition rebased onto the supergraph schema
    /// (which OpPaths reference).
    pub(super) fn entity_root_path(
        &self,
        type_name: &Name,
    ) -> Result<SharedPath<Arc<OpPathElement>>, FederationError> {
        let rebased: CompositeTypeDefinitionPosition =
            self.supergraph_schema.get_type(type_name)?.try_into()?;
        let condition = InlineFragment {
            schema: self.supergraph_schema.clone(),
            parent_type_position: rebased.clone(),
            type_condition_position: Some(rebased),
            directives: Default::default(),
            selection_id: SelectionId::new(),
        };
        Ok(SharedPath::new().pushed(Arc::new(OpPathElement::InlineFragment(condition))))
    }

    /// Can condition fields simply be selected in the fetch at `node`?
    /// True when the subgraph resolves every field itself and none carries
    /// @requires (which draws on an entity representation and needs its own
    /// fetch). The graph-based check complements the schema-based one:
    /// the schema check rejects @external fields, but they may still
    /// resolve at `node` when it is a provides-copy created by an
    /// ancestor's @provides, which only the query graph knows about.
    pub(super) fn can_resolve_in_place(
        &self,
        node: NodeIndex,
        conditions: &Arc<SelectionSet>,
        source: &NodeSource,
    ) -> Result<bool, FederationError> {
        let satisfiable = self.cached_can_satisfy(
            conditions,
            &source.type_pos,
            &source.subgraph,
            &source.schema,
        ) || self.conditions_resolvable_at_node(node, conditions)?;
        Ok(satisfiable && !self.conditions_have_requires(node, conditions)?)
    }

    /// For an inconsistent abstract type, the runtime-type names present in
    /// the given subgraph's schema. `None` for consistent types.
    pub(super) fn allowed_inconsistent_members(
        &self,
        type_name: &Name,
        subgraph: &Arc<str>,
    ) -> Option<Arc<std::collections::HashSet<Name>>> {
        if !self.inconsistent_abstract_types.contains(type_name) {
            return None;
        }
        let schema = self.qg().schema_by_source(subgraph).ok()?;
        let pos = try_get_composite_type(schema, type_name)?;
        let types = schema.possible_runtime_types(pos).ok()?;
        Some(Arc::new(types.into_iter().map(|t| t.type_name).collect()))
    }

    /// Advance past deterministic decisions in-place: commit single-option
    /// and zero-option selections, lift forced entries above open decisions
    /// so their fetch groups inform scoring. Stops at the first multi-option
    /// ordinary selection.
    ///
    /// Forced commits keep a trail of frames so a drop deeper in the chain
    /// can rewind to an ancestor with untried options: a circular-key hop
    /// failing its commit is often avoidable only by routing an ancestor
    /// condition differently, and no BULB decision frame exists between
    /// forced commits to recover through.
    ///
    /// `check_for_cancellation` runs before every step: a forced chain can
    /// be long, and no decision is made until it ends.
    fn fast_forward(
        &self,
        state: &mut PlanState,
        check_for_cancellation: &dyn Fn() -> Result<(), SingleFederationError>,
    ) -> Result<(), FederationError> {
        let mut trail = ForcedTrail::default();
        // Lift-scan cursor: stack entries above it were already inspected
        // this call and found unliftable, and an entry's routing options are
        // fixed — so after a lift the scan resumes where it stopped instead
        // of rescanning from the top, which is quadratic in stack depth on
        // operations with long forced chains. Reset whenever recovery may
        // rewind the stack.
        let mut lift_scan_floor = usize::MAX;
        while let Some(top) = state.pending.last() {
            check_for_cancellation()?;
            if !trail.doomed.is_empty() && trail.doomed.contains(&pending_site(top)) {
                self.recover_doomed(state, &mut trail);
                lift_scan_floor = usize::MAX;
                continue;
            }
            let options = self.cached_routing_options(top)?;
            match options.len() {
                0 => {
                    trail.doomed.insert(pending_site(top));
                    self.recover_doomed(state, &mut trail);
                    lift_scan_floor = usize::MAX;
                }
                count if count == 1 || top.condition.is_some() => {
                    if self.commit_forced(state, options, &mut trail) {
                        lift_scan_floor = usize::MAX;
                    }
                }
                _ => {
                    // A BULB decision point. Before stopping, commit any
                    // forced pendings deeper in the stack so their fetch
                    // groups inform this decision's scoring.
                    if self.lift_forced_below(state, &mut lift_scan_floor)? {
                        continue;
                    }
                    break;
                }
            }
        }
        Ok(())
    }

    /// Scan below the top-of-stack decision for a forced or condition
    /// pending and lift it for commit, resuming from `lift_scan_floor` (the
    /// cursor of `fast_forward`'s decision loop). Returns whether one was
    /// lifted.
    fn lift_forced_below(
        &self,
        state: &mut PlanState,
        lift_scan_floor: &mut usize,
    ) -> Result<bool, FederationError> {
        let start = (*lift_scan_floor).min(state.pending.len().saturating_sub(1));
        for index in (0..start).rev() {
            let entry = &state.pending[index];
            // Read the per-pending memo directly: the scan runs over
            // thousands of entries, so even an Arc clone per entry is hot.
            let liftable = entry.condition.is_some()
                || match entry.routing_options_memo.get() {
                    Some(options) => options.len() <= 1,
                    None => self.cached_routing_options(entry)?.len() <= 1,
                };
            if liftable {
                state.lift_pending(index);
                *lift_scan_floor = index;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Pop a pending whose site is proven hopeless and recover: rewind an
    /// ancestor forced commit if one has untried options (see
    /// [`Self::backtrack_forced`]), otherwise drop the selection. A
    /// best-effort pending is dropped outright, its loss is tolerated by
    /// design and must not burn backtracking budget.
    fn recover_doomed(&self, state: &mut PlanState, trail: &mut ForcedTrail) {
        let pending = state.pop_pending().unwrap();
        if pending.best_effort || !self.backtrack_forced(state, trail) {
            self.drop_unresolvable(state, &pending);
        }
    }

    /// Commit `choice` for `pending`, rolling the whole state back to
    /// `checkpoint` on failure. The full-state rollback matters:
    /// `commit_choice` pushes pendings mid-flight, and a graph-only rollback
    /// would leak entries whose `ordering_dependent` names a node index the
    /// rollback freed (StableDiGraph reuses indices). Returns whether the
    /// commit succeeded.
    fn try_commit(
        &self,
        state: &mut PlanState,
        pending: &PendingSelection,
        choice: &RoutingChoice,
        checkpoint: &PlanCheckpoint,
        failure: &'static str,
    ) -> bool {
        match self.commit_choice(state, pending, choice) {
            Ok(()) => true,
            Err(e) => {
                state.rollback(checkpoint.clone());
                debug!(
                    selection = %selection_label(&pending.selection),
                    subgraph = %choice.target_subgraph(),
                    direct = choice.is_direct(),
                    error = ?e,
                    failure,
                );
                false
            }
        }
    }

    /// Pop the top pending selection and commit its best-ranked option.
    ///
    /// A failure first tries the pending's own lower-ranked options and then
    /// ancestor frames via [`Self::backtrack_forced`]; only when nothing
    /// recovers is the drop counted and penalized by the cost function.
    fn commit_forced(
        &self,
        state: &mut PlanState,
        options: Arc<Vec<RoutingChoice>>,
        trail: &mut ForcedTrail,
    ) -> bool {
        let pending = state.pop_pending().unwrap();
        let checkpoint = state.checkpoint();
        let failed = !self.try_commit(
            state,
            &pending,
            &options[0],
            &checkpoint,
            "forced commit failed, backtracking",
        );
        let best_effort = pending.best_effort;
        if options.len() > 1 {
            trail.frames.push(ForcedFrame {
                pending: pending.clone(),
                options,
                next_option: 1,
                checkpoint,
            });
        } else if failed && !pending.best_effort {
            trail.doomed.insert(pending_site(&pending));
        }
        if failed && !best_effort && !self.backtrack_forced(state, trail) {
            state.dropped_fields += 1;
        }
        failed
    }

    /// Rewind the forced-commit trail after a drop and try alternatives,
    /// deepest frame first, each option in rank order. Returns `true` when
    /// the state was rewound (an alternative committed, or the greedy choice
    /// was re-driven after exhausting alternatives). Returns `false` only when
    /// nothing was attempted (empty trail or budget spent), leaving the
    /// state untouched so the caller can drop the doomed pending as before.
    ///
    /// Bounded by [`FORCED_BACKTRACK_CAP`] attempts per candidate (monotonic
    /// across rollbacks, like `effort`): the greedy pass has no effort
    /// budget, so a genuinely unplannable operation must not retry forever.
    fn backtrack_forced(&self, state: &mut PlanState, trail: &mut ForcedTrail) -> bool {
        let mut parked: Option<(Rc<PendingSelection>, RoutingChoice)> = None;
        loop {
            while trail
                .frames
                .last()
                .is_some_and(|f| f.next_option >= f.options.len())
            {
                let exhausted = trail.frames.pop().unwrap();
                trail.doomed.insert(pending_site(&exhausted.pending));
            }
            let Some(frame) = trail.frames.last_mut() else {
                break;
            };
            if state.forced_backtracks >= FORCED_BACKTRACK_CAP {
                break;
            }
            state.forced_backtracks += 1;
            let checkpoint = frame.checkpoint.clone();
            let pending = frame.pending.clone();
            let choice = frame.options[frame.next_option].clone();
            let option_index = frame.next_option;
            frame.next_option += 1;
            state.rollback(checkpoint.clone());
            parked = Some((pending.clone(), frame.options[0].clone()));
            trace!(
                selection = %selection_label(&pending.selection),
                subgraph = %choice.target_subgraph(),
                option_index,
                "backtracking forced commit to alternative option",
            );
            if self.try_commit(
                state,
                &pending,
                &choice,
                &checkpoint,
                "alternative forced option failed",
            ) {
                return true;
            }
        }
        // Re-drive the greedy choice so the caller resumes from a
        // committed state; descendants that drop again find the budget
        // spent and fall through to plain drops. Returns true so the
        // caller in commit_forced skips its own dropped_fields increment,
        // which is correct: if the re-drive fails, the increment happens
        // here; if it succeeds, no field was dropped.
        if let Some((pending, choice)) = parked {
            let checkpoint = state.checkpoint();
            if !self.try_commit(
                state,
                &pending,
                &choice,
                &checkpoint,
                "greedy re-drive failed",
            ) && !pending.best_effort
            {
                state.dropped_fields += 1;
            }
            return true;
        }
        false
    }
}

/// Short human-readable label for a selection, for logging.
pub(super) fn selection_label(selection: &Selection) -> String {
    match selection {
        Selection::Field(f) => f.field.field_position.to_string(),
        Selection::InlineFragment(f) => match &f.inline_fragment.type_condition_position {
            Some(type_cond) => format!("... on {}", type_cond.type_name()),
            None => "...".to_string(),
        },
    }
}

/// Upper bound on forced-commit backtracking attempts per candidate. Each
/// attempt is one rollback + commit; the cap keeps unplannable operations
/// from spending unbounded time in the budget-free greedy pass.
const FORCED_BACKTRACK_CAP: u64 = 256;

/// One multi-option forced commit on the fast-forward path, kept so a later
/// drop can rewind to it and try the next-ranked option.
struct ForcedFrame {
    pending: Rc<PendingSelection>,
    options: Arc<Vec<RoutingChoice>>,
    /// Next untried option index; `options[0]` was the greedy choice.
    next_option: usize,
    /// State just after popping `pending`, before any commit.
    checkpoint: PlanCheckpoint,
}

/// Backtracking state for a single `fast_forward` call.
#[derive(Default)]
struct ForcedTrail {
    frames: Vec<ForcedFrame>,
    /// Sites whose every routing option failed during this call. Consulted
    /// before committing so recurring instances fail fast.
    doomed: HashSet<PendingSite>,
}

/// Identity of a pending for fail-fast: query graph node, selection name,
/// fetch anchor, and ordering dependent. The anchor and dependent are
/// included because an ordering cycle fails one pending's commit without
/// saying anything about a sibling anchored or ordered elsewhere.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PendingSite {
    query_graph_node: NodeIndex,
    selection: RoutingSiteKey,
    fetch_node: NodeIndex,
    ordering_dependent: Option<NodeIndex>,
}

fn pending_site(pending: &PendingSelection) -> PendingSite {
    PendingSite {
        query_graph_node: pending.query_graph_node,
        selection: RoutingSiteKey::of(&pending.selection),
        fetch_node: pending.fetch_node,
        ordering_dependent: pending.ordering_dependent(),
    }
}

impl FieldRoutingSearchSpace {
    /// [`BulbSearchSpace::advance`], running `check_for_cancellation` before
    /// every forced commit. Fails only when planning is cancelled.
    pub(super) fn advance_checked(
        &self,
        candidate: &mut PlanState,
        check_for_cancellation: &dyn Fn() -> Result<(), SingleFederationError>,
    ) -> Result<AdvanceResult<Rc<PendingSelection>>, SingleFederationError> {
        match self.fast_forward(candidate, check_for_cancellation) {
            Ok(()) => {}
            Err(FederationError::SingleFederationError(
                SingleFederationError::PlanningCancelled,
            )) => return Err(SingleFederationError::PlanningCancelled),
            Err(e) => {
                debug!(error = %e, "fast_forward error, completing candidate early");
                // Count every unplanned selection as dropped so cost() keeps
                // this failed candidate below any genuinely complete plan.
                candidate.dropped_fields += candidate.pending.len().max(1);
                while candidate.pop_pending().is_some() {}
                return Ok(AdvanceResult::Complete);
            }
        }
        Ok(match candidate.pending.last().cloned() {
            Some(decision) => AdvanceResult::Decision(decision),
            None => AdvanceResult::Complete,
        })
    }
}

impl BulbSearchSpace for FieldRoutingSearchSpace {
    type Candidate = PlanState;
    /// `Rc` so advance() hands out the stack top in O(1).
    type Decision = Rc<PendingSelection>;
    type Choice = RoutingChoice;
    type Checkpoint = PlanCheckpoint;

    /// Advance past all single-option fields (fast-forward) in place.
    /// Returns the first multi-option decision point, or Complete.
    fn advance(&self, candidate: &mut PlanState) -> AdvanceResult<Rc<PendingSelection>> {
        // BULB checks for cancellation between expansions, not within one.
        self.advance_checked(candidate, &|| Ok(()))
            .unwrap_or(AdvanceResult::Complete)
    }

    /// Enumerate routing options for a decision.
    fn options(&self, decision: &Rc<PendingSelection>) -> Vec<RoutingChoice> {
        self.cached_routing_options(decision)
            .map(|options| options.as_ref().clone())
            .unwrap_or_default()
    }

    /// Apply a routing choice to the candidate in place: pops the decision
    /// and commits the choice.
    fn apply(
        &self,
        candidate: &mut PlanState,
        decision: &Rc<PendingSelection>,
        choice: &RoutingChoice,
    ) {
        // A choice is a unit of effort even when the commit pushes no
        // children (leaf fields); otherwise flat operations register no
        // effort and the search's fuel budget never binds.
        candidate.effort += 1;
        if matches!(
            choice,
            RoutingChoice::TypeExplosion | RoutingChoice::StripFragment
        ) {
            candidate.type_explosions += 1;
        }
        let Some(pending) = candidate.pop_pending() else {
            return;
        };
        debug_assert!(
            Rc::ptr_eq(&pending, decision),
            "apply must pop the decision that advance returned",
        );

        trace!(
            selection = %selection_label(&pending.selection),
            target_subgraph = %choice.target_subgraph(),
            choice = ?choice,
            "applying routing choice",
        );

        let cp = candidate.checkpoint();
        if !self.try_commit(
            candidate,
            &pending,
            choice,
            &cp,
            "commit_choice failed, dropping field",
        ) && !pending.best_effort
        {
            candidate.dropped_fields += 1;
        }

        trace!("partial plan after apply");
    }

    fn checkpoint(&self, candidate: &PlanState) -> PlanCheckpoint {
        candidate.checkpoint()
    }

    fn rollback(&self, candidate: &mut PlanState, cp: PlanCheckpoint) {
        candidate.rollback(cp);
    }

    /// Full deep clone, used only for saving the best complete candidate.
    fn snapshot(&self, candidate: &PlanState) -> PlanState {
        candidate.snapshot()
    }

    fn is_complete(&self, candidate: &PlanState) -> bool {
        candidate.dropped_fields == 0 && candidate.pending.is_empty()
    }

    /// A drop is undone only by rollback, and `is_complete` rejects any
    /// candidate with one, so nothing below a drop can be accepted.
    fn is_viable(&self, candidate: &PlanState) -> bool {
        candidate.dropped_fields == 0
    }

    fn effort(&self, candidate: &PlanState) -> u64 {
        candidate.effort
    }

    /// Heuristic cost, lower is better. Drop penalties are large but finite
    /// (f64::MAX would prune the state entirely and leave the greedy pass
    /// with no completion when all successors have drops).
    fn cost(&self, candidate: &PlanState) -> QueryPlanCost {
        let base = candidate.graph.cost();
        // Dropped fields are hard failures (requested data omitted),
        // penalized so heavily that any complete plan beats them.
        // Type explosions defer their real fetch cost to child fragments,
        // so the probe (apply → cost → rollback) sees them as free;
        // the penalty ranks them above any structural cost but below
        // drops so BULB treats them as a last resort.
        let cost =
            base + candidate.type_explosions as f64 * 5e17 + candidate.dropped_fields as f64 * 1e18;
        trace!(cost, "candidate cost");
        cost
    }
}

#[cfg(test)]
mod tests;
