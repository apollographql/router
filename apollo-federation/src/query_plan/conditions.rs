use std::fmt::Display;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast::Directive;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::executable::Value;
use indexmap::map::Entry;
use serde::Serialize;

use crate::bail;
use crate::error::FederationError;
use crate::operation::DirectiveList;
use crate::operation::Selection;
use crate::operation::SelectionMap;
use crate::operation::SelectionMapperReturn;
use crate::operation::SelectionSet;
use crate::query_graph::graph_path::operation::OpPathElement;
use crate::schema::position::CompositeTypeDefinitionPosition;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum ConditionKind {
    /// A `@skip(if:)` condition.
    Skip,
    /// An `@include(if:)` condition.
    Include,
}

impl ConditionKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Include => "include",
        }
    }
}

impl Display for ConditionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_str().fmt(f)
    }
}

/// Represents a combined set of conditions.
///
/// This struct is meant for tracking whether a selection set in a [FetchDependencyGraphNode] needs
/// to be queried, based on the `@skip`/`@include` applications on the selections within.
/// Accordingly, there is much logic around merging and short-circuiting; [OperationConditional] is
/// the more appropriate struct when trying to record the original structure/intent of those
/// `@skip`/`@include` applications.
///
/// [FetchDependencyGraphNode]: crate::query_plan::fetch_dependency_graph::FetchDependencyGraphNode
/// [OperationConditional]: crate::link::graphql_definition::OperationConditional
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) enum Conditions {
    Variables(VariableConditions),
    Boolean(bool),
}

impl Display for Conditions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // This uses GraphQL directive syntax.
        // Add brackets to distinguish it from a real directive list.
        write!(f, "[")?;

        match self {
            Conditions::Boolean(constant) => write!(f, "{constant:?}")?,
            Conditions::Variables(variables) => {
                for (index, (name, kind)) in variables.iter().enumerate() {
                    if index > 0 {
                        write!(f, " ")?;
                    }
                    write!(f, "@{kind}(if: ${name})")?;
                }
            }
        }

        write!(f, "]")
    }
}

/// A list of variable conditions, represented as a map from variable names to whether that variable
/// is negated in the condition. We maintain the invariant that there's at least one condition (i.e.
/// the map is non-empty), and that there's at most one condition per variable name.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct VariableConditions(
    // TODO(@goto-bus-stop): does it really make sense for this to be an indexmap? we normally only
    // have 1 or 2. Can we ever get so many conditions on the same node that it makes sense to use
    // a map over a vec?
    Arc<IndexMap<Name, ConditionKind>>,
);

impl VariableConditions {
    /// Construct VariableConditions from a non-empty map of variable names.
    ///
    /// In release builds, this does not check if the map is empty.
    fn new_unchecked(map: IndexMap<Name, ConditionKind>) -> Self {
        debug_assert!(!map.is_empty());
        Self(Arc::new(map))
    }

    /// Returns the condition kind of a variable, or None if there is no condition for the variable name.
    fn condition_kind(&self, name: &str) -> Option<ConditionKind> {
        self.0.get(name).copied()
    }

    /// Iterate all variable conditions and their kinds.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&Name, ConditionKind)> {
        self.0.iter().map(|(name, &kind)| (name, kind))
    }

    /// Merge with another set of variable conditions. If the conditions conflict, returns `None`.
    fn merge(mut self, other: Self) -> Option<Self> {
        let vars = Arc::make_mut(&mut self.0);
        for (name, other_kind) in other.0.iter() {
            match vars.entry(name.clone()) {
                // `@skip(if: $var)` and `@include(if: $var)` on the same selection always means
                // it's not included.
                Entry::Occupied(self_kind) if self_kind.get() != other_kind => {
                    return None;
                }
                Entry::Occupied(_entry) => {}
                Entry::Vacant(entry) => {
                    entry.insert(*other_kind);
                }
            }
        }
        Some(self)
    }
}

impl Conditions {
    /// Create conditions from a map of variable conditions.
    ///
    /// If empty, instead returns a condition that always evaluates to true.
    fn from_variables(map: IndexMap<Name, ConditionKind>) -> Self {
        if map.is_empty() {
            Self::always()
        } else {
            Self::Variables(VariableConditions::new_unchecked(map))
        }
    }

    /// Create conditions that always evaluate to true.
    pub(crate) const fn always() -> Self {
        Self::Boolean(true)
    }

    /// Create conditions that always evaluate to false.
    pub(crate) const fn never() -> Self {
        Self::Boolean(false)
    }

    /// Parse @skip and @include conditions from a directive list.
    ///
    /// # Errors
    /// Returns an error if a @skip/@include directive is invalid (per GraphQL validation rules).
    pub(crate) fn from_directives(directives: &DirectiveList) -> Result<Self, FederationError> {
        let mut variables = IndexMap::default();

        if let Some(skip) = directives.get("skip") {
            let Some(value) = skip.specified_argument_by_name("if") else {
                bail!("missing @skip(if:) argument");
            };

            match value.as_ref() {
                // Constant @skip(if: true) can never match
                Value::Boolean(true) => return Ok(Self::never()),
                // Constant @skip(if: false) always matches
                Value::Boolean(_) => {}
                Value::Variable(name) => {
                    variables.insert(name.clone(), ConditionKind::Skip);
                }
                _ => {
                    bail!("expected boolean or variable `if` argument, got {value}");
                }
            }
        }

        if let Some(include) = directives.get("include") {
            let Some(value) = include.specified_argument_by_name("if") else {
                bail!("missing @include(if:) argument");
            };

            match value.as_ref() {
                // Constant @include(if: false) can never match
                Value::Boolean(false) => return Ok(Self::never()),
                // Constant @include(if: true) always matches
                Value::Boolean(true) => {}
                // If both @skip(if: $var) and @include(if: $var) exist, the condition can also
                // never match
                Value::Variable(name) => {
                    if variables.insert(name.clone(), ConditionKind::Include)
                        == Some(ConditionKind::Skip)
                    {
                        return Ok(Self::never());
                    }
                }
                _ => {
                    bail!("expected boolean or variable `if` argument, got {value}");
                }
            }
        }

        Ok(Self::from_variables(variables))
    }

    /// Returns a new set of conditions that omits those conditions that are already handled by the
    /// argument.
    ///
    /// For example, if we have a selection set like so:
    /// ```graphql
    /// {
    ///   a @skip(if: $a) {
    ///     b @skip(if: $a) @include(if: $b) {
    ///       c
    ///     }
    ///   }
    /// }
    /// ```
    /// Then we may call `b.conditions().update_with( a.conditions() )`, and get:
    /// ```graphql
    /// {
    ///   a @skip(if: $a) {
    ///     b @include(if: $b) {
    ///       c
    ///     }
    ///   }
    /// }
    /// ```
    /// because the `@skip(if: $a)` condition in `b` must always match, as implied by
    /// being nested inside `a`.
    pub(crate) fn update_with(&self, handled_conditions: &Self) -> Self {
        match (self, handled_conditions) {
            (Conditions::Boolean(_), _) | (_, Conditions::Boolean(_)) => self.clone(),
            (Conditions::Variables(new_conditions), Conditions::Variables(handled_conditions)) => {
                let mut filtered = IndexMap::default();
                for (cond_name, &cond_kind) in new_conditions.0.iter() {
                    match handled_conditions.condition_kind(cond_name) {
                        Some(handled_cond_kind) if cond_kind != handled_cond_kind => {
                            // If we've already handled that exact condition, we can skip it.
                            // But if we've already handled the _negation_ of this condition, then this mean the overall conditions
                            // are unreachable and we can just return `false` directly.
                            return Conditions::never();
                        }
                        Some(_) => {}
                        None => {
                            filtered.insert(cond_name.clone(), cond_kind);
                        }
                    }
                }
                Self::from_variables(filtered)
            }
        }
    }

    /// Returns the conditions common to both inputs: those implied by `self` *and* by `other`.
    ///
    /// This is the condition under which "`self` or `other`" can hold, so it is what can be
    /// required of a set of alternatives as a whole. `false` (never included) is the identity,
    /// `true` (no condition) is absorbing, and variable conditions are intersected: a variable is
    /// kept only if both sides have it with the same kind.
    pub(crate) fn common_with(&self, other: &Self) -> Self {
        match (self, other) {
            (Conditions::Boolean(true), _) | (_, Conditions::Boolean(true)) => Self::always(),
            (Conditions::Boolean(false), x) | (x, Conditions::Boolean(false)) => x.clone(),
            (Conditions::Variables(a), Conditions::Variables(b)) => Self::from_variables(
                a.0.iter()
                    .filter(|&(name, &kind)| b.condition_kind(name) == Some(kind))
                    .map(|(name, &kind)| (name.clone(), kind))
                    .collect(),
            ),
        }
    }

    /// Merge two sets of conditions. The new conditions evaluate to true only if both input
    /// conditions evaluate to true.
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            // Absorbing element
            (Conditions::Boolean(false), _) | (_, Conditions::Boolean(false)) => {
                Conditions::never()
            }

            // Neutral element
            (Conditions::Boolean(true), x) | (x, Conditions::Boolean(true)) => x,

            (Conditions::Variables(self_vars), Conditions::Variables(other_vars)) => {
                match self_vars.merge(other_vars) {
                    Some(vars) => Conditions::Variables(vars),
                    None => Conditions::never(),
                }
            }
        }
    }

    /// Conservatively approximate OR by retaining shared conjunctive factors.
    /// For `(a && b) || (a && c)`, this returns `a`, since conditions cannot
    /// represent the remaining disjunction. An impossible alternative does
    /// not constrain the result.
    pub(crate) fn common_factors_with(self, other: Self) -> Self {
        match (self, other) {
            (Self::Boolean(false), other) | (other, Self::Boolean(false)) => other,
            (Self::Boolean(true), _) | (_, Self::Boolean(true)) => Self::always(),
            (Self::Variables(left), Self::Variables(right)) => Self::from_variables(
                left.iter()
                    .filter(|(name, kind)| right.condition_kind(name) == Some(*kind))
                    .map(|(name, kind)| (name.clone(), kind))
                    .collect(),
            ),
        }
    }
}

pub(crate) fn remove_conditions_from_selection_set(
    selection_set: &SelectionSet,
    conditions: &Conditions,
) -> Result<SelectionSet, FederationError> {
    // Top-level fragments are kept even when they become useless: fetch inputs, for instance,
    // must start with a type-conditioned fragment for each entity type.
    remove_conditions(selection_set, conditions, false)
}

fn remove_conditions(
    selection_set: &SelectionSet,
    conditions: &Conditions,
    inline_useless_fragments: bool,
) -> Result<SelectionSet, FederationError> {
    match conditions {
        Conditions::Boolean(_) => {
            // If the conditions are the constant false, this means we know the selection will not be included
            // in the plan in practice, and it doesn't matter too much what we return here. So we just
            // the input unchanged as a shortcut.
            // If the conditions are the constant true, then it means we have no conditions to remove and we can
            // keep the selection "as is".
            Ok(selection_set.clone())
        }
        Conditions::Variables(variable_conditions) => {
            let mut stripped_fragment_on_parent = false;
            let updated = selection_set.lazy_map(|selection| {
                let element = selection.element();
                // We remove any of the conditions on the element and recurse.
                let updated_element =
                    remove_conditions_of_element(element.clone(), variable_conditions);
                stripped_fragment_on_parent |= inline_useless_fragments
                    && updated_element != element
                    && is_unconditioned_fragment_on(&updated_element, &selection_set.type_position);
                if let Some(selection_set) = selection.selection_set() {
                    let updated_selection_set = remove_conditions(selection_set, conditions, true)?;
                    if updated_element == element {
                        if *selection_set == updated_selection_set {
                            Ok(SelectionMapperReturn::Selection(selection.clone()))
                        } else {
                            Ok(SelectionMapperReturn::Selection(
                                selection
                                    .with_updated_selection_set(Some(updated_selection_set))?,
                            ))
                        }
                    } else {
                        Ok(SelectionMapperReturn::Selection(Selection::from_element(
                            updated_element,
                            Some(updated_selection_set),
                        )?))
                    }
                } else if updated_element == element {
                    Ok(SelectionMapperReturn::Selection(selection.clone()))
                } else {
                    Ok(SelectionMapperReturn::Selection(Selection::from_element(
                        updated_element,
                        None,
                    )?))
                }
            })?;
            if !stripped_fragment_on_parent {
                return Ok(updated);
            }
            // Removing the conditions of a fragment on the parent type (e.g. a
            // `... on T @include(if: $v)` within `T`, as added for conditional `@requires` inputs)
            // leaves a fragment that no longer restricts anything, so we inline its selections,
            // merging them with their siblings.
            let mut flattened =
                SelectionSet::empty(updated.schema.clone(), updated.type_position.clone());
            for selection in updated.selections.values() {
                match selection {
                    Selection::InlineFragment(fragment)
                        if is_unconditioned_fragment_on(
                            &selection.element(),
                            &updated.type_position,
                        ) =>
                    {
                        flattened.add_local_selection_set(&fragment.selection_set)?
                    }
                    _ => flattened.add_local_selection(selection)?,
                }
            }
            Ok(flattened)
        }
    }
}

/// Whether the element is an inline fragment without directives whose type condition (if any) is
/// the given parent type, i.e. a fragment that has no effect.
fn is_unconditioned_fragment_on(
    element: &OpPathElement,
    parent_type: &CompositeTypeDefinitionPosition,
) -> bool {
    let OpPathElement::InlineFragment(fragment) = element else {
        return false;
    };
    fragment.directives.is_empty()
        && fragment
            .type_condition_position
            .as_ref()
            .is_none_or(|type_condition| type_condition == parent_type)
}

/// Given a `selection_set` and given a set of directive applications that can be eliminated (`unneeded_directives`; in
/// practice those are conditionals (@skip and @include) already accounted for), returns an equivalent selection set but with unnecessary
/// "starting" fragments having the unneeded condition/directives removed.
pub(crate) fn remove_unneeded_top_level_fragment_directives(
    selection_set: &SelectionSet,
    unneeded_directives: &DirectiveList,
) -> Result<SelectionSet, FederationError> {
    let mut selection_map = SelectionMap::new();

    for selection in selection_set.selections.values() {
        match selection {
            Selection::Field(_) => {
                selection_map.insert(selection.clone());
            }
            Selection::InlineFragment(inline_fragment) => {
                let fragment = &inline_fragment.inline_fragment;
                if fragment.type_condition_position.is_none() {
                    // if there is no type condition we should preserve the directive info
                    selection_map.insert(selection.clone());
                } else {
                    let needed_directives: Vec<Node<Directive>> = fragment
                        .directives
                        .iter()
                        .filter(|directive| !unneeded_directives.contains(directive))
                        .cloned()
                        .collect();

                    // We recurse, knowing that we'll stop as soon as we hit field selections, so this only cover the fragments
                    // at the "top-level" of the set.
                    let updated_selections = remove_unneeded_top_level_fragment_directives(
                        &inline_fragment.selection_set,
                        unneeded_directives,
                    )?;
                    if needed_directives.len() == fragment.directives.len() {
                        // We need all the directives that the fragment has. Return it unchanged.
                        let final_selection =
                            inline_fragment.with_updated_selection_set(updated_selections);
                        selection_map.insert(Selection::InlineFragment(Arc::new(final_selection)));
                    } else {
                        // We can skip some of the fragment directives directive.
                        let final_selection = inline_fragment
                            .with_updated_directives_and_selection_set(
                                DirectiveList::from_iter(needed_directives),
                                updated_selections,
                            );
                        selection_map.insert(Selection::InlineFragment(Arc::new(final_selection)));
                    }
                }
            }
        }
    }

    Ok(SelectionSet {
        schema: selection_set.schema.clone(),
        type_position: selection_set.type_position.clone(),
        selections: Arc::new(selection_map),
    })
}

fn remove_conditions_of_element(
    element: OpPathElement,
    conditions: &VariableConditions,
) -> OpPathElement {
    let updated_directives: DirectiveList = element
        .directives()
        .iter()
        .filter(|d| {
            !matches_condition_for_kind(d, conditions, ConditionKind::Include)
                && !matches_condition_for_kind(d, conditions, ConditionKind::Skip)
        })
        .cloned()
        .collect();

    if updated_directives.len() == element.directives().len() {
        element
    } else {
        element.with_updated_directives(updated_directives)
    }
}

fn matches_condition_for_kind(
    directive: &Directive,
    conditions: &VariableConditions,
    kind: ConditionKind,
) -> bool {
    if directive.name != kind.as_str() {
        return false;
    }

    match directive.specified_argument_by_name("if") {
        Some(v) => match v.as_variable() {
            Some(directive_var) => conditions.condition_kind(directive_var) == Some(kind),
            // Hoisted conditions only track variables, so a literal condition is never covered
            // by them. Removing `@include(if: false)` would make the subgraph resolve the field.
            None => false,
        },
        // Directive without argument: unreachable in a valid document.
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::ExecutableDocument;
    use apollo_compiler::Schema;

    use super::*;

    #[test]
    fn ancestor_conditions_must_be_applied_before_approximating_alternatives() {
        let parent = parse("@skip(if: $a)").merge(parse("@skip(if: $b)"));
        let left = parse("@include(if: $a)");
        let right = parse("@include(if: $b)");

        assert_eq!(
            parent
                .clone()
                .merge(left.clone().common_factors_with(right.clone())),
            parent,
        );
        assert_eq!(
            parent
                .clone()
                .merge(left)
                .common_factors_with(parent.merge(right)),
            Conditions::never(),
        );
    }

    #[test]
    fn common_conditions_of_alternative_branches() {
        let enabled = parse("@include(if: $enabled)");
        assert_eq!(
            enabled
                .clone()
                .merge(parse("@include(if: $left)"))
                .common_factors_with(enabled.clone().merge(parse("@include(if: $right)"))),
            enabled,
        );
        assert_eq!(
            parse("@include(if: $left)").common_factors_with(parse("@include(if: $right)")),
            Conditions::always(),
        );
        assert_eq!(
            parse("@include(if: $branch)")
                .merge(enabled.clone())
                .common_factors_with(parse("@skip(if: $branch)").merge(enabled.clone())),
            enabled,
        );
        assert_eq!(
            enabled.clone().common_factors_with(Conditions::never()),
            enabled
        );
        assert_eq!(
            Conditions::never().common_factors_with(enabled.clone()),
            enabled
        );
        assert_eq!(
            enabled.clone().common_factors_with(Conditions::always()),
            Conditions::always()
        );
        assert_eq!(
            enabled.common_factors_with(parse("@skip(if: $enabled)")),
            Conditions::always(),
        );
        assert_eq!(
            Conditions::never().common_factors_with(Conditions::never()),
            Conditions::never()
        );
    }

    fn parse(directives: &str) -> Conditions {
        let schema =
            Schema::parse_and_validate("type Query { a: String }", "schema.graphql").unwrap();
        let doc =
            ExecutableDocument::parse(&schema, format!("{{ a {directives} }}"), "query.graphql")
                .unwrap();
        let operation = doc.operations.get(None).unwrap();
        let directives = operation.selection_set.selections[0].directives();
        Conditions::from_directives(&DirectiveList::from(directives.clone())).unwrap()
    }

    #[test]
    fn merge_conditions() {
        assert_eq!(
            parse("@skip(if: $a)")
                .merge(parse("@include(if: $b)"))
                .to_string(),
            "[@skip(if: $a) @include(if: $b)]",
            "combine skip/include"
        );
        assert_eq!(
            parse("@skip(if: $a)")
                .merge(parse("@skip(if: $b)"))
                .to_string(),
            "[@skip(if: $a) @skip(if: $b)]",
            "combine multiple skips"
        );
        assert_eq!(
            parse("@include(if: $a)")
                .merge(parse("@include(if: $b)"))
                .to_string(),
            "[@include(if: $a) @include(if: $b)]",
            "combine multiple includes"
        );
        assert_eq!(
            parse("@skip(if: $a)").merge(parse("@include(if: $a)")),
            Conditions::never(),
            "skip/include with same variable conflicts"
        );
        assert_eq!(
            parse("@skip(if: $a)").merge(Conditions::always()),
            parse("@skip(if: $a)"),
            "merge with `true` returns original"
        );
        assert_eq!(
            Conditions::always().merge(Conditions::always()),
            Conditions::always(),
            "merge with `true` returns original"
        );
        assert_eq!(
            parse("@skip(if: $a)").merge(Conditions::never()),
            Conditions::never(),
            "merge with `false` returns `false`"
        );
        assert_eq!(
            parse("@include(if: $a)").merge(Conditions::never()),
            Conditions::never(),
            "merge with `false` returns `false`"
        );
        assert_eq!(
            Conditions::always().merge(Conditions::never()),
            Conditions::never(),
            "merge with `false` returns `false`"
        );
        assert_eq!(
            parse("@skip(if: true)").merge(parse("@include(if: $a)")),
            Conditions::never(),
            "@skip with hardcoded if: true can never evaluate to true"
        );
        assert_eq!(
            parse("@skip(if: false)").merge(parse("@include(if: $a)")),
            parse("@include(if: $a)"),
            "@skip with hardcoded if: false returns other side"
        );
        assert_eq!(
            parse("@include(if: true)").merge(parse("@include(if: $a)")),
            parse("@include(if: $a)"),
            "@include with hardcoded if: true returns other side"
        );
        assert_eq!(
            parse("@include(if: false)").merge(parse("@include(if: $a)")),
            Conditions::never(),
            "@include with hardcoded if: false can never evaluate to true"
        );
    }

    #[test]
    fn common_conditions() {
        let skip_a = || parse("@skip(if: $a)");
        let skip_a_include_b = || parse("@skip(if: $a) @include(if: $b)");
        let skip_a_include_c = || parse("@skip(if: $a) @include(if: $c)");

        assert_eq!(skip_a().common_with(&skip_a()), skip_a(), "identical");
        assert_eq!(
            skip_a_include_b().common_with(&skip_a_include_b()),
            skip_a_include_b(),
            "identical, multiple"
        );
        assert_eq!(
            skip_a_include_b().common_with(&skip_a_include_c()),
            skip_a(),
            "partial overlap"
        );
        assert_eq!(
            skip_a_include_b().common_with(&skip_a()),
            skip_a(),
            "subset"
        );
        assert_eq!(
            parse("@skip(if: $a)").common_with(&parse("@skip(if: $b)")),
            Conditions::always(),
            "no overlap"
        );
        assert_eq!(
            parse("@skip(if: $a)").common_with(&parse("@include(if: $a)")),
            Conditions::always(),
            "opposite kinds on the same variable"
        );
        assert_eq!(
            skip_a_include_b()
                .common_with(&parse("@include(if: $a)").merge(parse("@include(if: $b)"))),
            parse("@include(if: $b)"),
            "opposite kind dropped, same kind kept"
        );
        assert_eq!(
            skip_a().common_with(&Conditions::always()),
            Conditions::always(),
            "`true` is absorbing"
        );
        assert_eq!(
            Conditions::always().common_with(&skip_a()),
            Conditions::always(),
            "`true` is absorbing"
        );
        assert_eq!(
            skip_a().common_with(&Conditions::never()),
            skip_a(),
            "`false` is the identity"
        );
        assert_eq!(
            Conditions::never().common_with(&skip_a()),
            skip_a(),
            "`false` is the identity"
        );
        assert_eq!(
            Conditions::never().common_with(&Conditions::never()),
            Conditions::never(),
            "all `false`"
        );
        assert_eq!(
            Conditions::always().common_with(&Conditions::never()),
            Conditions::always(),
            "`true` and `false`"
        );
        // Literal conditions are not tracked as variable conditions: `@skip(if: false)` is `true`,
        // and `@include(if: false)` is `false`.
        assert_eq!(
            skip_a().common_with(&parse("@skip(if: false)")),
            Conditions::always(),
            "literal always-true condition"
        );
        assert_eq!(
            skip_a().common_with(&parse("@include(if: false)")),
            skip_a(),
            "literal never-true condition is ignored"
        );
    }

    #[test]
    fn update_conditions() {
        assert_eq!(
            parse("@skip(if: $a)")
                .merge(parse("@include(if: $b)"))
                .update_with(&parse("@include(if: $b)")),
            parse("@skip(if: $a)"),
            "trim @include(if:) condition"
        );
        assert_eq!(
            parse("@skip(if: $a)")
                .merge(parse("@include(if: $b)"))
                .update_with(&parse("@skip(if: $a)")),
            parse("@include(if: $b)"),
            "trim @skip(if:) condition"
        );

        let list = parse("@skip(if: $a)")
            .merge(parse("@skip(if: $b)"))
            .merge(parse("@skip(if: $c)"))
            .merge(parse("@skip(if: $d)"))
            .merge(parse("@skip(if: $e)"));
        let handled = parse("@skip(if: $b)").merge(parse("@skip(if: $e)"));
        assert_eq!(
            list.update_with(&handled),
            parse("@skip(if: $a)")
                .merge(parse("@skip(if: $c)"))
                .merge(parse("@skip(if: $d)")),
            "trim multiple conditions"
        );

        let list = parse("@include(if: $a)")
            .merge(parse("@include(if: $b)"))
            .merge(parse("@include(if: $c)"))
            .merge(parse("@include(if: $d)"))
            .merge(parse("@include(if: $e)"));
        let handled = parse("@include(if: $b)").merge(parse("@include(if: $e)"));
        assert_eq!(
            list.update_with(&handled),
            parse("@include(if: $a)")
                .merge(parse("@include(if: $c)"))
                .merge(parse("@include(if: $d)")),
            "trim multiple conditions"
        );

        let list = parse("@include(if: $a)")
            .merge(parse("@include(if: $b)"))
            .merge(parse("@include(if: $c)"))
            .merge(parse("@include(if: $d)"))
            .merge(parse("@include(if: $e)"));
        // It may technically be correct to return `never()` here?
        // But the result for query planning is the same either way, as these conditions will never
        // be reached.
        assert_eq!(
            list.update_with(&Conditions::never()),
            list,
            "update with constant does not affect conditions"
        );

        let list = parse("@include(if: $a)")
            .merge(parse("@include(if: $b)"))
            .merge(parse("@include(if: $c)"))
            .merge(parse("@include(if: $d)"))
            .merge(parse("@include(if: $e)"));
        assert_eq!(
            list.update_with(&Conditions::always()),
            list,
            "update with constant does not affect conditions"
        );
    }
}
