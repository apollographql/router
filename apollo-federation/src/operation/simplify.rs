use std::sync::Arc;

use apollo_compiler::executable;
use apollo_compiler::name;

use super::DirectiveList;
use super::Field;
use super::FieldSelection;
use super::InlineFragmentSelection;
use super::Selection;
use super::SelectionMap;
use super::SelectionSet;
use super::runtime_types_intersect;
use crate::error::FederationError;
use crate::schema::ValidFederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;

#[derive(Debug, Clone, PartialEq, Eq, derive_more::From)]
pub(crate) enum SelectionOrSet {
    Selection(Selection),
    SelectionSet(SelectionSet),
}

impl Selection {
    fn ptr_eq(&self, other: &Selection) -> bool {
        match (self, other) {
            (Selection::Field(left), Selection::Field(right)) => Arc::ptr_eq(left, right),
            (Selection::InlineFragment(left), Selection::InlineFragment(right)) => {
                Arc::ptr_eq(left, right)
            }
            _ => false,
        }
    }

    fn flatten_unnecessary_fragments(
        &self,
        parent_type: &CompositeTypeDefinitionPosition,
        schema: &ValidFederationSchema,
    ) -> Result<Option<SelectionOrSet>, FederationError> {
        match self {
            Selection::Field(field) => field.flatten_unnecessary_fragments(parent_type, schema),
            Selection::InlineFragment(inline) => {
                inline.flatten_unnecessary_fragments(parent_type, schema)
            }
        }
    }
}

impl FieldSelection {
    fn flatten_unnecessary_fragments(
        self: &Arc<Self>,
        parent_type: &CompositeTypeDefinitionPosition,
        schema: &ValidFederationSchema,
    ) -> Result<Option<SelectionOrSet>, FederationError> {
        let field_position =
            if self.field.schema() == schema && self.field.parent_type_position() == *parent_type {
                self.field.field_position.clone()
            } else {
                parent_type.field(self.field.name().clone())?
            };

        let element_unchanged =
            self.field.schema() == schema && self.field.field_position == field_position;
        let field_element = if element_unchanged {
            self.field.clone()
        } else {
            self.field
                .with_updated_position(schema.clone(), field_position)
        };

        if let Some(selection_set) = &self.selection_set {
            let field_composite_type_position: CompositeTypeDefinitionPosition =
                field_element.output_base_type()?.try_into()?;
            let mut normalized_selection: SelectionSet = selection_set
                .flatten_unnecessary_fragments(&field_composite_type_position, schema)?;
            // An empty set comes back shared, but still needs the `__typename`
            // padding below, so it can't take this shortcut.
            if element_unchanged
                && !selection_set.is_empty()
                && normalized_selection.shares_selections_with(selection_set)
            {
                return Ok(Some(SelectionOrSet::Selection(Selection::Field(
                    Arc::clone(self),
                ))));
            }

            let mut selection = self.with_updated_element(field_element);
            if normalized_selection.is_empty() {
                // In rare cases, it's possible that everything in the sub-selection was trimmed away and so the
                // sub-selection is empty. Which suggest something may be wrong with this part of the query
                // intent, but the query was valid while keeping an empty sub-selection isn't. So in that
                // case, we just add some "non-included" __typename field just to keep the query valid.
                let directives = DirectiveList::one(executable::Directive {
                    name: name!("include"),
                    arguments: vec![(name!("if"), false).into()],
                });
                let non_included_typename = Selection::from_field(
                    Field {
                        schema: schema.clone(),
                        field_position: field_composite_type_position
                            .introspection_typename_field(),
                        alias: None,
                        arguments: Default::default(),
                        directives,
                        sibling_typename: None,
                    },
                    None,
                );
                let mut typename_selection = SelectionMap::new();
                typename_selection.insert(non_included_typename);

                normalized_selection.selections = Arc::new(typename_selection);
                selection.selection_set = Some(normalized_selection);
            } else {
                selection.selection_set = Some(normalized_selection);
            }
            Ok(Some(SelectionOrSet::Selection(Selection::from(selection))))
        } else if element_unchanged {
            Ok(Some(SelectionOrSet::Selection(Selection::Field(
                Arc::clone(self),
            ))))
        } else {
            Ok(Some(SelectionOrSet::Selection(Selection::from(
                self.with_updated_element(field_element),
            ))))
        }
    }
}

impl SelectionSet {
    fn shares_selections_with(&self, other: &SelectionSet) -> bool {
        Arc::ptr_eq(&self.selections, &other.selections)
            && self.type_position == other.type_position
            && self.schema == other.schema
    }
}

impl InlineFragmentSelection {
    fn flatten_unnecessary_fragments(
        self: &Arc<Self>,
        parent_type: &CompositeTypeDefinitionPosition,
        schema: &ValidFederationSchema,
    ) -> Result<Option<SelectionOrSet>, FederationError> {
        let this_condition = self.inline_fragment.type_condition_position.as_ref();
        // This method assumes by contract that `parent_type` runtimes intersects `self.inline_fragment.parent_type_position`'s,
        // but `parent_type` runtimes may be a subset. So first check if the selection should not be discarded on that account (that
        // is, we should not keep the selection if its condition runtimes don't intersect at all with those of
        // `parent_type` as that would ultimately make an invalid selection set).
        if let Some(type_condition) = this_condition
            && (self.inline_fragment.schema != *schema
                || self.inline_fragment.parent_type_position != *parent_type)
            && !runtime_types_intersect(type_condition, parent_type, schema)
        {
            return Ok(None);
        }

        // We know the condition is "valid", but it may not be useful. That said, if the condition has directives,
        // we preserve the fragment no matter what.
        if self.inline_fragment.directives.is_empty() {
            // There is a number of cases where a fragment is not useful:
            // 1. if there is no type condition (remember it also has no directives).
            // 2. if it's the same type as the current type: it's not restricting types further.
            // 3. if the current type is an object more generally: because in that case the condition
            //   cannot be restricting things further (it's typically a less precise interface/union).
            let useless_fragment = this_condition.is_none_or(|type_condition| {
                self.inline_fragment.schema == *schema && type_condition == parent_type
            });
            if useless_fragment || parent_type.is_object_type() {
                // Try to skip this fragment and flatten_unnecessary_fragments self.selection_set with `parent_type`,
                // instead of its original type.
                let selection_set = self
                    .selection_set
                    .flatten_unnecessary_fragments(parent_type, schema)?;
                return if selection_set.is_empty() {
                    Ok(None)
                } else {
                    // We need to rebase since the parent type for the selection set could be
                    // changed.
                    // Note: Rebasing after flattening, since rebasing before that can error out.
                    //       Or, `flatten_unnecessary_fragments` could `rebase` at the same time.
                    let selection_set = if useless_fragment {
                        selection_set
                    } else {
                        selection_set.rebase_on(parent_type, schema)?
                    };
                    Ok(Some(SelectionOrSet::SelectionSet(selection_set)))
                };
            }
        }

        // Note: This selection_set is not rebased here yet. It will be rebased later as necessary.
        let selection_set = self.selection_set.flatten_unnecessary_fragments(
            &self.selection_set.type_position,
            &self.selection_set.schema,
        )?;
        // It could be that nothing was satisfiable.
        if selection_set.is_empty() {
            // An empty deferred fragment has nothing to deliver, so a deferred payload for it
            // would never arrive. Keep the fragment's other directives and drop `@defer`.
            let directives: DirectiveList = self
                .inline_fragment
                .directives
                .iter()
                .filter(|directive| directive.name != "defer")
                .cloned()
                .collect();
            if directives.is_empty() {
                return Ok(None);
            } else {
                let rebased_fragment = self
                    .inline_fragment
                    .with_updated_directives(directives)
                    .rebase_on(parent_type, schema)?;
                // We should be able to rebase, or there is a bug, so error if that is the case.
                // If we rebased successfully then we add "non-included" __typename field selection
                // just to keep the query valid.
                let directives = DirectiveList::one(executable::Directive {
                    name: name!("include"),
                    arguments: vec![(name!("if"), false).into()],
                });
                let parent_typename_field = if let Some(condition) = this_condition {
                    condition.introspection_typename_field()
                } else {
                    parent_type.introspection_typename_field()
                };
                let typename_field_selection = Selection::from_field(
                    Field {
                        schema: schema.clone(),
                        field_position: parent_typename_field,
                        alias: None,
                        arguments: Default::default(),
                        directives,
                        sibling_typename: None,
                    },
                    None,
                );

                // Return `... [on <rebased condition>] { __typename @include(if: false) }`
                let rebased_casted_type = rebased_fragment.casted_type();
                return Ok(Some(SelectionOrSet::Selection(
                    InlineFragmentSelection::new(
                        rebased_fragment,
                        SelectionSet::from_selection(rebased_casted_type, typename_field_selection),
                    )
                    .into(),
                )));
            }
        }

        // Second, we check if some of the sub-selection fragments can be "lifted" outside of this fragment. This can happen if:
        // 1. the current fragment is an abstract type,
        // 2. the sub-fragment is an object type,
        // 3. the sub-fragment type is a valid runtime of the current type.
        if self.inline_fragment.directives.is_empty()
            && this_condition.is_some_and(|c| c.is_abstract_type())
        {
            let mut liftable_selections = SelectionMap::new();
            for selection in selection_set.selections.values() {
                match selection {
                    Selection::InlineFragment(inline_fragment_selection) => {
                        if let Some(type_condition) = &inline_fragment_selection
                            .inline_fragment
                            .type_condition_position
                            && type_condition.is_object_type()
                            && runtime_types_intersect(parent_type, type_condition, schema)
                        {
                            liftable_selections.insert(selection.clone());
                        };
                    }
                    _ => continue,
                }
            }

            // If we can lift all selections, then that just mean we can get rid of the current fragment altogether
            if liftable_selections.len() == selection_set.selections.len() {
                // Rebasing is necessary since this normalized sub-selection set changed its parent.
                let rebased_selection_set = selection_set.rebase_on(parent_type, schema)?;
                return Ok(Some(SelectionOrSet::SelectionSet(rebased_selection_set)));
            }

            // Otherwise, if there are "liftable" selections, we must return a set comprised of those lifted selection,
            // and the current fragment _without_ those lifted selections.
            if !liftable_selections.is_empty() {
                // Converting `... [on T] { <liftable_selections> <non-liftable_selections> }` into
                // `{ ... [on T] { <non-liftable_selections> } <liftable_selections> }`.
                // PORT_NOTE: It appears that this lifting could be repeatable (meaning lifted
                // selection could be broken down further and lifted again), but
                // flatten_unnecessary_fragments is not
                // applied recursively. This could be worth investigating.
                let rebased_inline_fragment =
                    self.inline_fragment.rebase_on(parent_type, schema)?;

                let mut nonliftable_selections = selection_set.selections;
                Arc::make_mut(&mut nonliftable_selections)
                    .retain(|k, _| !liftable_selections.contains_key(k));

                let rebased_casted_type = rebased_inline_fragment.casted_type();
                let final_inline_fragment: Selection = InlineFragmentSelection::new(
                    rebased_inline_fragment,
                    SelectionSet {
                        schema: schema.clone(),
                        type_position: rebased_casted_type,
                        selections: nonliftable_selections,
                    },
                )
                .into();

                // Since liftable_selections are changing their parent, we need to rebase them.
                liftable_selections = liftable_selections
                    .into_values()
                    .map(|sel| sel.rebase_on(parent_type, schema))
                    .collect::<Result<_, _>>()?;

                let mut final_selection_map = SelectionMap::new();
                final_selection_map.extend(liftable_selections);
                final_selection_map.insert(final_inline_fragment);
                let final_selections = SelectionSet {
                    schema: schema.clone(),
                    type_position: parent_type.clone(),
                    selections: final_selection_map.into(),
                };
                return Ok(Some(SelectionOrSet::SelectionSet(final_selections)));
            }
        }

        if self.inline_fragment.schema == *schema
            && self.inline_fragment.parent_type_position == *parent_type
            && self.selection_set == selection_set
        {
            // flattening did not change the fragment
            Ok(Some(Selection::InlineFragment(Arc::clone(self)).into()))
        } else {
            let rebased_inline_fragment = self.inline_fragment.rebase_on(parent_type, schema)?;
            let rebased_casted_type = rebased_inline_fragment.casted_type();
            // Re-flatten with the rebased casted type, which could further flatten away.
            let selection_set =
                selection_set.flatten_unnecessary_fragments(&rebased_casted_type, schema)?;
            if selection_set.is_empty() {
                Ok(None)
            } else {
                // We need to rebase since the parent type for the selection set could be
                // changed.
                // Note: Rebasing after flattening, since rebasing before that can error out.
                //       Or, `flatten_unnecessary_fragments` could `rebase` at the same time.
                let rebased_selection_set =
                    selection_set.rebase_on(&rebased_casted_type, schema)?;
                Ok(Some(
                    Selection::InlineFragment(Arc::new(InlineFragmentSelection::new(
                        rebased_inline_fragment,
                        rebased_selection_set,
                    )))
                    .into(),
                ))
            }
        }
    }
}

impl SelectionSet {
    /// Simplify this selection set in the context of the provided `parent_type`.
    ///
    /// This removes unnecessary/redundant inline fragments, so that for instance, with a schema:
    /// ```graphql
    /// type Query {
    ///   t1: T1
    ///   i: I
    /// }
    ///
    /// interface I {
    ///   id: ID!
    /// }
    ///
    /// type T1 implements I {
    ///   id: ID!
    ///   v1: Int
    /// }
    ///
    /// type T2 implements I {
    ///   id: ID!
    ///   v2: Int
    /// }
    /// ```
    /// We can perform following simplification:
    /// ```graphql
    /// flatten_unnecessary_fragments({
    ///   t1 {
    ///     ... on I {
    ///       id
    ///     }
    ///   }
    ///   i {
    ///     ... on T1 {
    ///       ... on I {
    ///         ... on T1 {
    ///           v1
    ///         }
    ///         ... on T2 {
    ///           v2
    ///         }
    ///       }
    ///     }
    ///     ... on T2 {
    ///       ... on I {
    ///         id
    ///       }
    ///     }
    ///   }
    /// }) === {
    ///   t1 {
    ///     id
    ///   }
    ///   i {
    ///     ... on T1 {
    ///       v1
    ///     }
    ///     ... on T2 {
    ///       id
    ///     }
    ///   }
    /// }
    /// ```
    ///
    /// For this operation to be valid (to not throw), `parent_type` must be such that every field selection in
    /// this selection set is such that its type position intersects with passed `parent_type` (there is no limitation
    /// on the fragment selections, though any fragment selections whose condition do not intersects `parent_type`
    /// will be discarded). Note that `self.flatten_unnecessary_fragments(self.type_condition)` is always valid and useful, but it is
    /// also possible to pass a `parent_type` that is more "restrictive" than the selection current type position
    /// (as long as the top-level fields of this selection set can be rebased on that type).
    ///
    // PORT_NOTE: this is now module-private, because it looks like it *can* be. If some place
    // outside this module *does* need it, feel free to mark it pub(crate).
    // PORT_NOTE: in JS, this was called "normalize".
    // PORT_NOTE: in JS, this had a `recursive: false` flag, which would only apply the
    // simplification at the top level. This appears to be unused.
    pub(crate) fn flatten_unnecessary_fragments(
        &self,
        parent_type: &CompositeTypeDefinitionPosition,
        schema: &ValidFederationSchema,
    ) -> Result<SelectionSet, FederationError> {
        let flattened = self
            .selections
            .values()
            .map(|selection| selection.flatten_unnecessary_fragments(parent_type, schema))
            .collect::<Result<Vec<_>, _>>()?;
        // When every selection came back as itself, the rebuilt map would be
        // identical, so share it instead.
        let unchanged =
            flattened
                .iter()
                .zip(self.selections.values())
                .all(|(flattened, original)| {
                    matches!(flattened, Some(SelectionOrSet::Selection(selection))
                    if selection.ptr_eq(original))
                });
        if unchanged {
            return Ok(Self {
                schema: schema.clone(),
                type_position: parent_type.clone(),
                selections: Arc::clone(&self.selections),
            });
        }

        let mut normalized_selections = Self {
            schema: schema.clone(),
            type_position: parent_type.clone(),
            selections: Default::default(), // start empty
        };
        for selection_or_set in flattened.into_iter().flatten() {
            match selection_or_set {
                SelectionOrSet::Selection(normalized_selection) => {
                    normalized_selections.add_local_selection(&normalized_selection)?;
                }
                SelectionOrSet::SelectionSet(normalized_set) => {
                    // Since the `selection` has been expanded/lifted, we use
                    // `add_selection_set` to make sure it's rebased.
                    normalized_selections.add_selection_set(&normalized_set)?;
                }
            }
        }
        Ok(normalized_selections)
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::Schema;

    use super::*;
    use crate::operation::Operation;

    #[test]
    fn does_not_duplicate_fragments_regression_router782() {
        let schema = Schema::parse_and_validate(
            r#"
interface Node {
  id: ID!
}
interface HasNodes {
  nodes: [Node!]!
}
type MySpecialNode implements Node & HasNodes {
  id: ID!
  value: String
  nodes: [Node!]!
}
type Query {
  nodes: [Node]
}
        "#,
            "apischema.graphql",
        )
        .unwrap();
        let schema = ValidFederationSchema::new(schema).unwrap();

        // Below, the second `... on MySpecialNode` is redundant,
        // the same selection is already guaranteed by the first.
        let operation = Operation::parse(
            schema.clone(),
            r#"
{
  nodes {
    __typename
    ... on MySpecialNode {
      value
    }
    ... on HasNodes {
      ... on Node {
        __typename
        ... on MySpecialNode {
          value
        }
      }
    }
  }
}
        "#,
            "query.graphql",
        )
        .unwrap();

        let expanded_and_flattened = operation
            .selection_set
            .flatten_unnecessary_fragments(&operation.selection_set.type_position, &schema)
            .unwrap();

        // Use apollo-compiler's selection set printer directly instead of the minimized
        // apollo-federation printer
        let compiler_set = executable::SelectionSet::try_from(&expanded_and_flattened).unwrap();

        insta::assert_snapshot!(compiler_set, @r#"
            {
              nodes {
                __typename
                ... on MySpecialNode {
                  value
                }
                ... on HasNodes {
                  ... on Node {
                    __typename
                  }
                }
              }
            }
        "#);
    }

    /// Flattening a selection set with nothing to flatten shares its
    /// selections instead of rebuilding them.
    #[test]
    fn flattening_a_flat_selection_set_shares_it() {
        let schema = Schema::parse_and_validate(
            r#"
            type Query { t: T i: I }
            type T { id: ID u: U }
            type U { v: Int }
            interface I { id: ID }
            type A implements I { id: ID a: Int }
            "#,
            "schema.graphql",
        )
        .unwrap();
        let schema = ValidFederationSchema::new(schema).unwrap();
        let operation = Operation::parse(
            schema.clone(),
            "{ t { id u { v } } i { id ... on A { a } } }",
            "query.graphql",
        )
        .unwrap();
        let selection_set = &operation.selection_set;

        let flattened = selection_set
            .flatten_unnecessary_fragments(&selection_set.type_position, &schema)
            .unwrap();

        assert_eq!(&flattened, selection_set);
        assert!(Arc::ptr_eq(
            &flattened.selections,
            &selection_set.selections
        ));
    }
}
