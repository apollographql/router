use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast::Type;
use apollo_compiler::collections::IndexMap;
use petgraph::graph::EdgeIndex;

use crate::error::FederationError;
use crate::operation::SelectionSet;
use crate::query_graph::QueryGraph;
use crate::query_graph::graph_path::ExcludedConditions;
use crate::query_graph::graph_path::ExcludedDestinations;
use crate::query_graph::graph_path::operation::OpGraphPathContext;
use crate::query_graph::path_tree::OpPathTree;
use crate::query_plan::QueryPlanCost;

#[derive(Debug, Clone)]
pub(crate) struct ContextMapEntry {
    pub(crate) levels_in_data_path: usize,
    pub(crate) levels_in_query_path: usize,
    pub(crate) path_tree: Option<Arc<OpPathTree>>,
    pub(crate) selection_set: SelectionSet,
    // PORT_NOTE: This field was renamed from the JS name (`paramName`) to better align with naming
    // in ContextCondition.
    pub(crate) argument_name: Name,
    // PORT_NOTE: This field was renamed from the JS name (`argType`) to better align with naming in
    // ContextCondition.
    pub(crate) argument_type: Node<Type>,
    pub(crate) context_id: Name,
}

/// Note that `ConditionResolver`s are guaranteed to be only called for edge with conditions.
pub(crate) trait ConditionResolver {
    fn resolve(
        &mut self,
        edge: EdgeIndex,
        context: &OpGraphPathContext,
        excluded_destinations: &ExcludedDestinations,
        excluded_conditions: &ExcludedConditions,
        extra_conditions: Option<&SelectionSet>,
    ) -> Result<ConditionResolution, FederationError>;
}

#[derive(Debug, Clone)]
pub(crate) enum ConditionResolution {
    Satisfied {
        cost: QueryPlanCost,
        path_tree: Option<Arc<OpPathTree>>,
        context_map: Option<IndexMap<Name, ContextMapEntry>>,
    },
    Unsatisfied {
        reason: Option<UnsatisfiedConditionReason>,
    },
}

impl std::fmt::Display for ConditionResolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConditionResolution::Satisfied {
                cost,
                path_tree,
                context_map,
            } => {
                writeln!(f, "Satisfied: cost={cost}")?;
                if let Some(path_tree) = path_tree {
                    writeln!(f, "path_tree:\n{path_tree}")?;
                }
                if let Some(context_map) = context_map {
                    writeln!(f, ", context_map:\n{context_map:?}")?;
                }
                Ok(())
            }
            ConditionResolution::Unsatisfied { reason } => {
                writeln!(f, "Unsatisfied: reason={reason:?}")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) enum UnsatisfiedConditionReason {
    NoPostRequireKey,
    NoSetContext,
}

impl ConditionResolution {
    pub(crate) fn no_conditions() -> Self {
        Self::Satisfied {
            cost: 0.0,
            path_tree: None,
            context_map: None,
        }
    }

    pub(crate) fn unsatisfied_conditions() -> Self {
        Self::Unsatisfied { reason: None }
    }
}

#[derive(Debug, derive_more::IsVariant)]
pub(crate) enum ConditionResolutionCacheResult {
    /// Cache hit.
    Hit(ConditionResolution),
    /// Cache miss; can be inserted into cache.
    Miss,
    /// The value can't be cached; Or, an incompatible value is already in cache.
    NotApplicable,
}

struct CachedConditionEntry {
    resolution: ConditionResolution,
    context: OpGraphPathContext,
    excluded_destinations: ExcludedDestinations,
    excluded_conditions: ExcludedConditions,
}

/// A condition resolution that has started and not finished yet.
struct InProgressResolution {
    edge: EdgeIndex,
    context: OpGraphPathContext,
    excluded_destinations: ExcludedDestinations,
    excluded_conditions: ExcludedConditions,
    extra_conditions: Option<SelectionSet>,
    /// The outermost in-progress resolution that this one, or a resolution nested in it, found
    /// re-entered. The outcome assumed that resolution to be unsatisfied.
    re_entered: Option<usize>,
}

pub(crate) struct ConditionResolverCache {
    edge_states: IndexMap<EdgeIndex, Vec<CachedConditionEntry>>,
    in_progress: Vec<InProgressResolution>,
}

impl ConditionResolverCache {
    pub(crate) fn new() -> Self {
        Self {
            edge_states: Default::default(),
            in_progress: Default::default(),
        }
    }

    /// Records that resolving these conditions has started. Returns `false` if the same
    /// resolution is already in progress.
    ///
    /// Resolving `@requires` conditions starts over with no exclusions, so `f @requires(fields:
    /// "g")` and `g @requires(fields: "f")` would ask for the same resolution again and again
    /// until the stack overflows. A `@fromContext` selection that selects its own field loops the
    /// same way. A resolution that needs itself is unsatisfied: any way of satisfying the inner
    /// one would satisfy the outer one directly.
    fn start_resolution(
        &mut self,
        edge: EdgeIndex,
        context: &OpGraphPathContext,
        excluded_destinations: &ExcludedDestinations,
        excluded_conditions: &ExcludedConditions,
        extra_conditions: Option<&SelectionSet>,
    ) -> bool {
        let re_entered = self.in_progress.iter().position(|resolution| {
            resolution.edge == edge
                && &resolution.context == context
                && &resolution.excluded_destinations == excluded_destinations
                && &resolution.excluded_conditions == excluded_conditions
                && resolution.extra_conditions.as_ref() == extra_conditions
        });
        if let Some(index) = re_entered {
            if let Some(current) = self.in_progress.last_mut() {
                current.re_entered = Some(current.re_entered.map_or(index, |i| i.min(index)));
            }
            return false;
        }
        self.in_progress.push(InProgressResolution {
            edge,
            context: context.clone(),
            excluded_destinations: excluded_destinations.clone(),
            excluded_conditions: excluded_conditions.clone(),
            extra_conditions: extra_conditions.cloned(),
            re_entered: None,
        });
        true
    }

    /// Records that the innermost in-progress resolution has finished. Returns whether its
    /// outcome can be cached.
    ///
    /// An outcome that assumed an enclosing resolution to be unsatisfied is only valid while that
    /// resolution is in progress, so it is not cached and the assumption is passed to the
    /// enclosing resolution.
    fn finish_resolution(&mut self) -> bool {
        let Some(finished) = self.in_progress.pop() else {
            return false;
        };
        let depth = self.in_progress.len();
        match finished.re_entered {
            Some(index) if index < depth => {
                if let Some(parent) = self.in_progress.last_mut() {
                    parent.re_entered = Some(parent.re_entered.map_or(index, |i| i.min(index)));
                }
                false
            }
            _ => true,
        }
    }

    pub(crate) fn contains(
        &mut self,
        edge: EdgeIndex,
        context: &OpGraphPathContext,
        excluded_destinations: &ExcludedDestinations,
        excluded_conditions: &ExcludedConditions,
        extra_conditions: Option<&SelectionSet>,
    ) -> ConditionResolutionCacheResult {
        if extra_conditions.is_some() {
            return ConditionResolutionCacheResult::NotApplicable;
        }

        if let Some(entries) = self.edge_states.get(&edge) {
            for cached in entries {
                if &cached.context == context
                    && &cached.excluded_destinations == excluded_destinations
                    && &cached.excluded_conditions == excluded_conditions
                {
                    return ConditionResolutionCacheResult::Hit(cached.resolution.clone());
                }
            }
            ConditionResolutionCacheResult::Miss
        } else {
            ConditionResolutionCacheResult::Miss
        }
    }

    pub(crate) fn insert(
        &mut self,
        edge: EdgeIndex,
        resolution: ConditionResolution,
        context: OpGraphPathContext,
        excluded_destinations: ExcludedDestinations,
        excluded_conditions: ExcludedConditions,
    ) {
        let entries = self.edge_states.entry(edge).or_default();
        let resolution = Self::dedupe_resolution(entries, resolution);
        entries.push(CachedConditionEntry {
            resolution,
            context,
            excluded_destinations,
            excluded_conditions,
        });
    }

    /// Many cache entries for the same edge (differing only by context/exclusions) resolve to
    /// structurally identical path trees, each independently allocated. Share the first equal
    /// tree's `Arc` instead of storing another copy.
    fn dedupe_resolution(
        entries: &[CachedConditionEntry],
        resolution: ConditionResolution,
    ) -> ConditionResolution {
        let ConditionResolution::Satisfied {
            cost,
            path_tree: Some(tree),
            context_map: None,
        } = &resolution
        else {
            return resolution;
        };
        for entry in entries {
            if let ConditionResolution::Satisfied {
                cost: cached_cost,
                path_tree: Some(cached_tree),
                context_map: None,
            } = &entry.resolution
                && cached_cost == cost
                && (Arc::ptr_eq(tree, cached_tree) || tree == cached_tree)
            {
                return entry.resolution.clone();
            }
        }
        resolution
    }
}

/// A query plan resolver for edge conditions that caches the outcome per edge.
// PORT_NOTE: This ports the `cachingConditionResolver` function from JS. In JS version, the
//            function creates a closure capturing the QueryPlanningTraversal/ValidationTraversal
//            instance itself The same would be infeasible to implement in Rust due to the cyclic
//            references. Instead, in Rust, it is implemented as `CachingConditionResolver` and
//            `ConditionResolver` traits that will be implemented by `QueryPlanningTraversal` and
//            `ValidationTraversal` structs.
pub(crate) trait CachingConditionResolver {
    fn query_graph(&self) -> &QueryGraph;

    fn resolve_without_cache(
        &mut self,
        edge: EdgeIndex,
        context: &OpGraphPathContext,
        excluded_destinations: &ExcludedDestinations,
        excluded_conditions: &ExcludedConditions,
        extra_conditions: Option<&SelectionSet>,
    ) -> Result<ConditionResolution, FederationError>;

    fn resolver_cache(&mut self) -> &mut ConditionResolverCache;

    fn resolve_with_cache(
        &mut self,
        edge: EdgeIndex,
        context: &OpGraphPathContext,
        excluded_destinations: &ExcludedDestinations,
        excluded_conditions: &ExcludedConditions,
        extra_conditions: Option<&SelectionSet>,
    ) -> Result<ConditionResolution, FederationError> {
        let cache_result = self.resolver_cache().contains(
            edge,
            context,
            excluded_destinations,
            excluded_conditions,
            extra_conditions,
        );

        if let ConditionResolutionCacheResult::Hit(cached_resolution) = cache_result {
            return Ok(cached_resolution);
        }

        // Context conditions arrive as extra conditions and are tracked too, since a `@fromContext`
        // selection can lead back to the resolution that needs it without any `@requires` edge.
        if !self.resolver_cache().start_resolution(
            edge,
            context,
            excluded_destinations,
            excluded_conditions,
            extra_conditions,
        ) {
            return Ok(ConditionResolution::unsatisfied_conditions());
        }
        let resolution = self.resolve_without_cache(
            edge,
            context,
            excluded_destinations,
            excluded_conditions,
            extra_conditions,
        );
        let cacheable = self.resolver_cache().finish_resolution();
        let resolution = resolution?;
        if cache_result.is_miss() && cacheable {
            self.resolver_cache().insert(
                edge,
                resolution.clone(),
                context.clone(),
                excluded_destinations.clone(),
                excluded_conditions.clone(),
            );
        }
        Ok(resolution)
    }
}

/// Blanket implementation of `ConditionResolver` for any type that implements
/// `CachingConditionResolver`.
impl<T: CachingConditionResolver> ConditionResolver for T {
    fn resolve(
        &mut self,
        edge: EdgeIndex,
        context: &OpGraphPathContext,
        excluded_destinations: &ExcludedDestinations,
        excluded_conditions: &ExcludedConditions,
        extra_conditions: Option<&SelectionSet>,
    ) -> Result<ConditionResolution, FederationError> {
        // Invariant check: The edge must have conditions.
        let graph = &self.query_graph();
        let edge_data = graph.edge_weight(edge)?;
        assert!(
            edge_data.conditions.is_some() || extra_conditions.is_some(),
            "Should not have been called for edge without conditions"
        );

        self.resolve_with_cache(
            edge,
            context,
            excluded_destinations,
            excluded_conditions,
            extra_conditions,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query_graph::graph_path::operation::OpGraphPathContext;
    //use crate::link::graphql_definition::{OperationConditional, OperationConditionalKind, BooleanOrVariable};

    #[test]
    fn test_condition_resolver_cache() {
        let mut cache = ConditionResolverCache::new();

        let edge1 = EdgeIndex::new(1);
        let empty_context = OpGraphPathContext::default();
        let empty_destinations = ExcludedDestinations::default();
        let empty_conditions = ExcludedConditions::default();

        assert!(
            cache
                .contains(
                    edge1,
                    &empty_context,
                    &empty_destinations,
                    &empty_conditions,
                    None
                )
                .is_miss()
        );

        cache.insert(
            edge1,
            ConditionResolution::unsatisfied_conditions(),
            empty_context.clone(),
            empty_destinations.clone(),
            empty_conditions.clone(),
        );

        assert!(
            cache
                .contains(
                    edge1,
                    &empty_context,
                    &empty_destinations,
                    &empty_conditions,
                    None
                )
                .is_hit(),
        );

        let edge2 = EdgeIndex::new(2);

        assert!(
            cache
                .contains(
                    edge2,
                    &empty_context,
                    &empty_destinations,
                    &empty_conditions,
                    None
                )
                .is_miss()
        );
    }
}
