//! Greedy routing: one pass over the operation, no probing, no backtracking
//! search.
//!
//! At every decision the options are ordered without trying them:
//!   1. by how many steps it takes until the field can be fetched (see
//!      [`RouteCosts`]): staying in the current subgraph costs 0, and an
//!      entity hop costs one more than the slowest of the key and
//!      `@requires` fields it needs,
//!   2. then preferring a subgraph that already has an entity fetch at this
//!      place in the response, so hops that go to the same subgraph at the
//!      same path become one fetch,
//!   3. then by [`RoutingChoice::rank`].
//!
//! The first option that commits is kept. When none does, the greedy pass
//! gives up and the caller falls back to the BULB search.

use std::sync::Arc;

use apollo_compiler::Name;
use hashbrown::HashMap;
use petgraph::graph::NodeIndex;

use super::FieldRoutingSearchSpace;
use super::PendingSelection;
use super::PlanState;
use super::routing::RoutingChoice;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::operation::Selection;
use crate::operation::SelectionSet;
use crate::query_graph::QueryGraphEdgeTransition;
use crate::query_plan::incremental_planner::bulb_search::AdvanceResult;
use crate::query_plan::incremental_planner::bulb_search::BulbSearchSpace;

/// A field that cannot be reached at all.
const UNREACHABLE: usize = usize::MAX / 4;

/// For the objects at one query graph node: how many more fetch steps it
/// takes until each field can be had. 0 means a fetch at the node can
/// select the field itself. A field that needs an entity fetch costs one
/// step more than the slowest of the key and `@requires` fields that fetch
/// needs, taking the cheapest subgraph and key that can supply it.
///
/// This depends on the query graph and the operation's override conditions
/// (see `field_edges`), so it is computed once per node and operation and
/// cached in `PlannerCaches`. It ranks options, it never rules any out.
#[derive(Debug, Default)]
pub(crate) struct RouteCosts {
    cost: HashMap<Name, usize>,
}

impl RouteCosts {
    fn of(&self, field: &Name) -> usize {
        self.cost.get(field).copied().unwrap_or(UNREACHABLE)
    }

    /// Cost of the slowest top-level field of `conditions`.
    fn slowest(&self, conditions: Option<&SelectionSet>) -> usize {
        let mut names = Vec::new();
        if let Some(conditions) = conditions {
            top_level_field_names(conditions, &mut names);
        }
        names.iter().map(|n| self.of(n)).max().unwrap_or(0)
    }
}

/// Top-level field names of a field set, looking through inline fragments.
fn top_level_field_names(selection_set: &SelectionSet, out: &mut Vec<Name>) {
    for selection in selection_set.selections.values() {
        match selection {
            Selection::Field(field) => out.push(field.field.name().clone()),
            Selection::InlineFragment(fragment) => {
                top_level_field_names(&fragment.selection_set, out)
            }
        }
    }
}

/// One way to fetch a field as seen from a node: in place, or through an
/// entity hop with the given key and `@requires` conditions.
struct Route {
    field: Name,
    key: Option<Arc<SelectionSet>>,
    requires: Option<Arc<SelectionSet>>,
}

impl FieldRoutingSearchSpace {
    /// Field collection edges out of `node` that the planner may take, as
    /// (field name, `@requires` conditions).
    fn field_edges(&self, node: NodeIndex) -> Vec<(Name, Option<Arc<SelectionSet>>)> {
        let overrides = self.cached_query_graph.override_conditions();
        self.qg()
            .out_edges(node)
            .into_iter()
            .filter_map(|edge| {
                let weight = edge.weight();
                let QueryGraphEdgeTransition::FieldCollection {
                    field_definition_position,
                    ..
                } = &weight.transition
                else {
                    return None;
                };
                if !weight.satisfies_override_conditions(overrides) {
                    return None;
                }
                Some((
                    field_definition_position.field_name().clone(),
                    weight.conditions.clone(),
                ))
            })
            .collect()
    }

    /// The [`RouteCosts`] of `node`, computed on first use.
    pub(crate) fn route_costs(&self, node: NodeIndex) -> Result<Arc<RouteCosts>, FederationError> {
        if let Some(found) = self.caches.route_costs.borrow().get(&node) {
            return Ok(found.clone());
        }

        let mut routes: Vec<Route> = Vec::new();
        for (field, requires) in self.field_edges(node) {
            // A local field with `@requires` is fetched by entering the same
            // subgraph again once its requirements are in; the key is
            // already at hand.
            routes.push(Route {
                field,
                key: None,
                requires,
            });
        }
        let local: Vec<usize> = (0..routes.len()).collect();
        for exit in self.cached_query_graph.key_exits(node)?.iter() {
            for (field, requires) in self.field_edges(exit.target) {
                routes.push(Route {
                    field,
                    key: exit.conditions.clone(),
                    requires,
                });
            }
        }

        let mut costs = RouteCosts::default();
        for index in &local {
            let route = &routes[*index];
            if route.requires.is_none() {
                costs.cost.insert(route.field.clone(), 0);
            }
        }
        // Costs only ever go down, so this settles after as many rounds as
        // the longest chain of prerequisites.
        loop {
            let mut changed = false;
            for route in &routes {
                let current = costs.of(&route.field);
                if current == 0 {
                    continue;
                }
                let slowest = costs
                    .slowest(route.key.as_deref())
                    .max(costs.slowest(route.requires.as_deref()));
                if slowest < UNREACHABLE && slowest + 1 < current {
                    costs.cost.insert(route.field.clone(), slowest + 1);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        let costs = Arc::new(costs);
        self.caches
            .route_costs
            .borrow_mut()
            .insert(node, costs.clone());
        Ok(costs)
    }

    /// Steps until `choice` has the field ready, from where `pending` is.
    fn choice_cost(
        &self,
        costs: &RouteCosts,
        choice: &RoutingChoice,
    ) -> Result<usize, FederationError> {
        if choice.is_direct() {
            return Ok(0);
        }
        let Some(key) = choice.key().ok() else {
            // Root hops, connectors and selection restructuring: no key to
            // wait for.
            return Ok(if matches!(choice, RoutingChoice::RootHop(_)) {
                1
            } else {
                0
            });
        };
        let requires = match choice.edge_index() {
            Some(edge) => self.qg().edge_weight(edge)?.conditions.clone(),
            None => None,
        };
        let slowest = costs
            .slowest(Some(&key.key_conditions))
            .max(costs.slowest(requires.as_deref()));
        Ok(slowest.saturating_add(1 + choice.intermediate_hops().len()))
    }

    /// Whether `choice` leads to an entity fetch the plan already has at the
    /// place `pending` is in the response.
    fn joins_existing_fetch(
        &self,
        state: &PlanState,
        pending: &PendingSelection,
        choice: &RoutingChoice,
    ) -> bool {
        if !choice.is_key_hop() {
            return false;
        }
        let merge_at = self.pending_merge_at(state, pending);
        state.graph.has_entity_group(
            choice.target_subgraph(),
            &merge_at,
            pending.defer_ref.as_ref(),
        )
    }

    /// The routing options for `pending`, in the order the greedy pass tries
    /// them.
    pub(crate) fn greedy_options(
        &self,
        state: &PlanState,
        pending: &PendingSelection,
    ) -> Result<Vec<RoutingChoice>, FederationError> {
        let options = self.cached_routing_options(pending)?;
        if options.len() < 2 {
            return Ok(options.as_ref().clone());
        }
        let costs = self.route_costs(pending.query_graph_node)?;
        let mut keyed = Vec::with_capacity(options.len());
        for choice in options.iter() {
            let cost = self.choice_cost(&costs, choice)?;
            let fresh = !self.joins_existing_fetch(state, pending, choice);
            keyed.push(((cost, fresh, choice.rank()), choice.clone()));
        }
        // Stable: equal keys keep the enumeration order.
        keyed.sort_by_key(|(key, _)| *key);
        Ok(keyed.into_iter().map(|(_, choice)| choice).collect())
    }

    /// Plans every pending selection of `state` greedily. Returns `false`
    /// when some selection could not be planned that way, leaving `state`
    /// in an unspecified state: the caller must start over from a fresh
    /// one.
    pub(crate) fn plan_greedily(
        &self,
        state: &mut PlanState,
        check_for_cancellation: &dyn Fn() -> Result<(), SingleFederationError>,
    ) -> Result<bool, FederationError> {
        loop {
            check_for_cancellation()?;
            let decision = match self.advance_checked(state, check_for_cancellation)? {
                AdvanceResult::Complete => return Ok(self.is_complete(state)),
                AdvanceResult::Decision(decision) => decision,
            };
            if state.dropped_fields > 0 {
                return Ok(false);
            }
            let checkpoint = state.checkpoint();
            let mut committed = false;
            for choice in self.greedy_options(state, &decision)? {
                self.apply(state, &decision, &choice);
                if state.dropped_fields == 0 {
                    committed = true;
                    break;
                }
                state.rollback(checkpoint.clone());
            }
            if !committed {
                return Ok(false);
            }
        }
    }
}
