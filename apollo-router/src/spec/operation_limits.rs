use std::collections::HashMap;
use std::collections::HashSet;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::executable;
use serde::Deserialize;
use serde::Serialize;

use crate::plugins::limits;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct OperationLimits<T> {
    pub(crate) depth: T,
    pub(crate) height: T,
    pub(crate) root_fields: T,
    pub(crate) aliases: T,
}

/// If it swims like a burrito and quacks like a burrito…
impl<A> OperationLimits<A> {
    fn map<B>(self, mut f: impl FnMut(A) -> B) -> OperationLimits<B> {
        OperationLimits {
            depth: f(self.depth),
            height: f(self.height),
            root_fields: f(self.root_fields),
            aliases: f(self.aliases),
        }
    }

    fn combine<B, C>(
        self,
        other: OperationLimits<B>,
        mut f: impl FnMut(&'static str, A, B) -> C,
    ) -> OperationLimits<C> {
        OperationLimits {
            depth: f("depth", self.depth, other.depth),
            height: f("height", self.height, other.height),
            root_fields: f("root_fields", self.root_fields, other.root_fields),
            aliases: f("aliases", self.aliases, other.aliases),
        }
    }
}

impl OperationLimits<bool> {
    fn any(&self) -> bool {
        // make the compile warn if we forget one
        let Self {
            depth,
            height,
            root_fields,
            aliases,
        } = *self;
        depth || height || root_fields || aliases
    }
}

/// Returns which limits are exceeded by the given query, if any
pub(crate) fn check(
    query_metrics_in: &mut OperationLimits<u32>,
    config_limits: &limits::RouterLimitsConfig,
    query: &str,
    document: &ExecutableDocument,
    operation_name: Option<&str>,
) -> Result<(), OperationLimits<bool>> {
    let Ok(operation) = document.operations.get(operation_name) else {
        // Undefined or ambiguous operation name.
        // The request is invalid and will be rejected by some other part of the router,
        // if it wasn’t already before we got to this code path.
        return Ok(());
    };

    let measured = count(document, &operation.selection_set);

    // Keep a record of the measurements
    *query_metrics_in = measured;

    check_measured(&measured, config_limits, query, operation_name)
}

pub(crate) fn check_measured(
    query_metrics: &OperationLimits<u32>,
    config_limits: &limits::RouterLimitsConfig,
    query: &str,
    operation_name: Option<&str>,
) -> Result<(), OperationLimits<bool>> {
    let max = OperationLimits {
        depth: config_limits.max_depth,
        height: config_limits.max_height,
        root_fields: config_limits.max_root_fields,
        aliases: config_limits.max_aliases,
    };

    // If we don't have a configured limit, we can just return Ok
    if !max.map(|limit| limit.is_some()).any() {
        // No configured limit
        return Ok(());
    }

    let exceeded = max.combine(*query_metrics, |_, config, measured| {
        if let Some(limit) = config {
            measured > limit
        } else {
            false
        }
    });

    if exceeded.any() {
        let mut messages = Vec::new();
        max.combine(*query_metrics, |ident, max, measured| {
            if let Some(max) = max
                && measured > max
            {
                messages.push(format!("{ident}: {measured}, max_{ident}: {max}"))
            }
        });
        let message = messages.join(", ");
        tracing::warn!(
            "request exceeded complexity limits: {message}, \
            query: {query:?}, operation name: {operation_name:?}"
        );
        if !config_limits.warn_only {
            return Err(exceeded);
        }
    }
    Ok(())
}

enum Computation<T> {
    InProgress,
    Done(T),
}

/// Measure the given selection set against each limit
///
/// The number of root fields is the number of distinct response names across the selection set and
/// its fragments (both named and inline).
fn count(
    document: &executable::ExecutableDocument,
    selection_set: &executable::SelectionSet,
) -> OperationLimits<u32> {
    let mut fragment_cache = HashMap::default();
    let mut counts = count_inner(document, &mut fragment_cache, selection_set);

    counts.root_fields = selection_set
        .root_fields(document)
        .map(|f| f.response_key())
        .collect::<HashSet<_>>()
        .len() as u32;

    counts
}

/// Recursively calculates all operation limits besides `root_fields` (computed by `count`).
/// The given cache is only populated by this function. Thus, all operation limits in the cache will
/// have `root_fields` values of `0`.
fn count_inner<'a>(
    document: &'a executable::ExecutableDocument,
    fragment_cache: &mut HashMap<&'a Name, Computation<OperationLimits<u32>>>,
    selection_set: &'a executable::SelectionSet,
) -> OperationLimits<u32> {
    let mut counts = OperationLimits {
        depth: 0,
        height: 0,
        root_fields: 0,
        aliases: 0,
    };
    let mut fields_seen = HashSet::new();
    for selection in &selection_set.selections {
        match selection {
            executable::Selection::Field(field) => {
                let nested = count_inner(document, fragment_cache, &field.selection_set);
                counts.depth = counts.depth.max(nested.depth.saturating_add(1));
                counts.height = counts.height.saturating_add(nested.height);
                counts.aliases = counts.aliases.saturating_add(nested.aliases);
                // Multiple aliases for the same field could use different arguments
                // Until we do full merging for limit checking purpose,
                // approximate measured height with an upper bound rather than a lower bound.
                let used_name = if let Some(alias) = &field.alias {
                    counts.aliases = counts.aliases.saturating_add(1);
                    alias
                } else {
                    &field.name
                };
                let not_seen_before = fields_seen.insert(used_name);
                if not_seen_before {
                    counts.height = counts.height.saturating_add(1);
                }
            }
            executable::Selection::InlineFragment(fragment) => {
                let nested = count_inner(document, fragment_cache, &fragment.selection_set);
                counts.depth = counts.depth.max(nested.depth);
                counts.height = counts.height.saturating_add(nested.height);
                counts.aliases = counts.aliases.saturating_add(nested.aliases);
            }
            executable::Selection::FragmentSpread(fragment) => {
                let name = &fragment.fragment_name;
                let nested;
                match fragment_cache.get(name) {
                    None => {
                        if let Some(definition) = document.fragments.get(name) {
                            fragment_cache.insert(name, Computation::InProgress);
                            nested =
                                count_inner(document, fragment_cache, &definition.selection_set);
                            fragment_cache.insert(name, Computation::Done(nested));
                        } else {
                            // Undefined fragment. The operation invalid
                            // and will be rejected by some other part of the router,
                            // if it wasn’t already before we got to this code path.
                            continue;
                        }
                    }
                    Some(Computation::InProgress) => {
                        // This fragment references itself (maybe indirectly).
                        // https://spec.graphql.org/October2021/#sec-Fragment-spreads-must-not-form-cycles
                        // The operation invalid
                        // and will be rejected by some other part of the router,
                        // if it wasn’t already before we got to this code path.
                        continue;
                    }
                    Some(Computation::Done(cached)) => nested = *cached,
                }
                counts.depth = counts.depth.max(nested.depth);
                counts.height = counts.height.saturating_add(nested.height);
                counts.aliases = counts.aliases.saturating_add(nested.aliases);
            }
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use apollo_compiler::ExecutableDocument;
    use apollo_compiler::Schema;

    use super::OperationLimits;
    use super::check;

    const SCHEMA: &str = r#"
        type Query { a: Int b: Int c: Int obj: Obj, q: Query }
        type Obj { f: Int g: Int h: Int }
        type Mutation { m1: Int m2: Int }
    "#;

    fn root_fields(query: &str) -> u32 {
        let schema = Schema::parse_and_validate(SCHEMA, "schema.graphql").unwrap();
        let document =
            ExecutableDocument::parse_and_validate(&schema, query, "query.graphql").unwrap();
        let mut measured = OperationLimits::default();
        check(&mut measured, &Default::default(), query, &document, None).unwrap();
        measured.root_fields
    }

    // Baseline: repeated field without alias is deduplicated today.
    #[test]
    fn direct_duplicate_field_counts_once() {
        assert_eq!(root_fields("{ a a }"), 1);
    }

    #[test]
    fn inline_fragment_without_type_condition() {
        assert_eq!(root_fields("{ ... { a b } }"), 2);
    }

    #[test]
    fn inline_fragment_with_type_condition() {
        assert_eq!(root_fields("{ ... on Query { a b } }"), 2);
    }

    #[test]
    fn named_fragment() {
        assert_eq!(root_fields("{ ...F } fragment F on Query { a b }"), 2);
    }

    #[test]
    fn nested_inline_fragments() {
        assert_eq!(root_fields("{ ... { ... { a } b } }"), 2);
    }

    #[test]
    fn named_fragment_inside_inline_fragment() {
        assert_eq!(
            root_fields("{ ... { ...F c } } fragment F on Query { a b }"),
            3
        );
    }

    #[test]
    fn mutation_root_fields_in_fragment() {
        assert_eq!(
            root_fields("mutation { ...M } fragment M on Mutation { m1 m2 }"),
            2
        );
    }

    #[test]
    fn typename_in_fragment_counts_like_direct_typename() {
        assert_eq!(
            root_fields("{ ... { __typename a } }"),
            root_fields("{ __typename a }")
        );
    }

    // Each alias is a separate usage per the docs, inside or outside fragments.
    #[test]
    fn aliases_across_fragment_boundary_each_count() {
        assert_eq!(root_fields("{ x: a ... { y: a } }"), 2);
    }

    // Fragments below a root field must not add to the root count.
    #[test]
    fn fragment_in_nested_selection_does_not_add_root_fields() {
        assert_eq!(root_fields("{ obj { ... { f g h } } }"), 1);
    }

    // Counting is static, so skipped fragments still count (conservative).
    #[test]
    fn skipped_fragment_still_counts() {
        assert_eq!(root_fields("{ a ... @skip(if: true) { b c } }"), 3);
    }

    // The probes below expect GraphQL field merging: the same response name is one root field.
    #[test]
    fn same_field_direct_and_in_inline_fragment_counts_once() {
        assert_eq!(root_fields("{ a ... { a } }"), 1);
    }

    #[test]
    fn same_named_fragment_spread_twice_counts_once() {
        assert_eq!(root_fields("{ ...F ...F } fragment F on Query { a b }"), 2);
    }

    #[test]
    fn fragment_reached_directly_and_through_another_fragment_counts_once() {
        assert_eq!(
            root_fields("{ ...G ...F } fragment G on Query { ...F c } fragment F on Query { a b }"),
            3
        );
    }

    #[test]
    fn fragment_first_spread_below_root_still_counts_at_root() {
        assert_eq!(
            root_fields("{ q { ...F } ...F } fragment F on Query { a b c }"),
            4
        );
    }

    #[test]
    fn fragment_first_spread_below_root_matches_reversed_order() {
        assert_eq!(
            root_fields("{ q { ...F } ...F } fragment F on Query { a b c }"),
            root_fields("{ ...F q { ...F } } fragment F on Query { a b c }")
        );
    }
}
