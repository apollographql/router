//! @requires commit logic for the BULB planner: alias generation, entity
//! input wiring, and input conflict detection. Which resolution strategy
//! applies (in-place vs. entity re-entry) is decided at routing-enumeration
//! time and named by the routing choice; this module only applies it.

use std::sync::Arc;

use apollo_compiler::Name;
use petgraph::graph::EdgeIndex;
use petgraph::graph::NodeIndex;

use super::super::fetch_graph::InputContribution;
use super::super::shared_path::SharedPath;
use super::FieldRoutingSearchSpace;
use super::commit::CommitCtx;
use super::commit::CommitTarget;
use super::response_keys::AliasIdentity;
use super::state::PendingSelection;
use super::state::PlanState;
use crate::error::FederationError;
use crate::operation::DirectiveList;
use crate::operation::Field;
use crate::operation::FieldSelection;
use crate::operation::InlineFragment;
use crate::operation::Selection;
use crate::operation::SelectionId;
use crate::operation::SelectionMap;
use crate::operation::SelectionSet;
use crate::query_graph::graph_path::operation::OpGraphPathContext;
use crate::query_graph::graph_path::operation::OpPathElement;
use crate::schema::position::CompositeTypeDefinitionPosition;

// ---------------------------------------------------------------------------
// Free functions
// ---------------------------------------------------------------------------

/// An aliased condition SelectionSet plus (alias, original_name) pairs for
/// generating input rewrites on the consuming entity fetch.
type AliasedConditions = (Arc<SelectionSet>, Vec<(Name, Name)>);

/// Alias the top-level condition fields `needs_alias` picks, so their data
/// lands under a key no other selection uses. The rest keep their own name
/// and merge with any selection of the same field.
///
/// Fields with the same [`AliasIdentity`] share an alias, so conditions on
/// the same field stage one fetch chain between them.
pub(super) fn alias_condition_fields(
    conditions: &Arc<SelectionSet>,
    alias_ids: &mut Vec<AliasIdentity>,
    needs_alias: impl Fn(&FieldSelection) -> bool,
) -> Result<AliasedConditions, FederationError> {
    let mut alias_rewrites = Vec::new();
    let mut new_map = SelectionMap::new();
    for sel in conditions.selections.values() {
        let Selection::Field(field_sel) = sel else {
            new_map.insert(sel.clone());
            continue;
        };
        if !needs_alias(field_sel) {
            new_map.insert(sel.clone());
            continue;
        }
        let identity = AliasIdentity::of(field_sel);
        let idx = match alias_ids.iter().position(|known| *known == identity) {
            Some(i) => i,
            None => {
                alias_ids.push(identity);
                alias_ids.len() - 1
            }
        };
        let original_name = field_sel.field.response_name().clone();
        let alias = Name::new(&format!("__require_{idx}_{original_name}"))
            .map_err(|_| FederationError::internal("invalid condition alias name"))?;
        let aliased_sel = Selection::Field(Arc::new(FieldSelection {
            field: Field {
                alias: Some(alias.clone()),
                ..field_sel.field.clone()
            },
            selection_set: field_sel.selection_set.clone(),
        }));
        alias_rewrites.push((alias, original_name));
        new_map.insert(aliased_sel);
    }
    let aliased_ss = SelectionSet {
        schema: conditions.schema.clone(),
        type_position: conditions.type_position.clone(),
        selections: Arc::new(new_map),
    };
    Ok((Arc::new(aliased_ss), alias_rewrites))
}

/// Widen each aliased condition field whose original name is also a field
/// of one of `keys` with that key field's sub-selection. The alias is
/// renamed back by removing and reinserting the key, so without it the rename
/// would drop the key's nested fields from the representation.
fn widen_aliases_with_keys<'a>(
    conditions: &Arc<SelectionSet>,
    alias_rewrites: &[(Name, Name)],
    keys: impl IntoIterator<Item = &'a SelectionSet>,
) -> Result<Arc<SelectionSet>, FederationError> {
    let mut widened: Option<SelectionSet> = None;
    for key in keys {
        for key_sel in key.selections.values() {
            let Selection::Field(key_field) = key_sel else {
                continue;
            };
            let Some(key_sub) = &key_field.selection_set else {
                continue;
            };
            let Some((alias, _)) = alias_rewrites
                .iter()
                .find(|(_, original)| original == key_field.field.response_name())
            else {
                continue;
            };
            let target = widened.get_or_insert_with(|| (**conditions).clone());
            let mut new_map = SelectionMap::new();
            for sel in target.selections.values() {
                if let Selection::Field(f) = sel
                    && f.field.response_name() == alias
                    && let Some(sub) = &f.selection_set
                {
                    let mut merged = sub.clone();
                    merged.add_selection_set(key_sub)?;
                    new_map.insert(Selection::Field(Arc::new(FieldSelection {
                        field: f.field.clone(),
                        selection_set: Some(merged),
                    })));
                } else {
                    new_map.insert(sel.clone());
                }
            }
            target.selections = Arc::new(new_map);
        }
    }
    Ok(widened.map(Arc::new).unwrap_or_else(|| conditions.clone()))
}

/// The keys a @requires hop enters its entity with: the hop's own key, whose
/// routed fields may not have reached the edge yet, and the key inputs already
/// on the edge from the same source type. A chained hop's own key is its exit
/// key, which its last edge may carry only part of.
fn entering_keys<'a>(
    graph: &'a super::super::fetch_graph::FetchGraph,
    choice: &'a super::routing::RoutingChoice,
    edge: Option<EdgeIndex>,
    source_type: &'a Name,
) -> Vec<&'a SelectionSet> {
    let Some(edge) = edge else {
        return Vec::new();
    };
    let own_key = choice.key().ok().map(|key| key.key_conditions.as_ref());
    let edge_keys = graph
        .edge_weight_raw(edge)
        .inputs
        .iter()
        .filter(|input| input.rewrite_info().is_some() && input.source_type_name() == source_type)
        .map(|input| input.conditions().as_ref());
    own_key.into_iter().chain(edge_keys).collect()
}

/// The @skip/@include directives of `directives`.
pub(super) fn condition_directives(directives: &DirectiveList) -> DirectiveList {
    directives
        .iter()
        .filter(|d| d.name == "skip" || d.name == "include")
        .cloned()
        .collect()
}

/// Replay every @skip/@include along the path at the entity fetch's root.
/// Ancestor conditions still gate descendants after a key hop, even when
/// their original field and type scopes are outside the new fetch.
pub(super) fn path_condition_fragments(
    op_path: &SharedPath<Arc<OpPathElement>>,
) -> Vec<Arc<OpPathElement>> {
    let Some(last) = op_path.last() else {
        return Vec::new();
    };
    let (schema, parent_type) = match last.as_ref() {
        OpPathElement::Field(field) => {
            let Ok(Ok(field_type)) = field
                .output_base_type()
                .map(CompositeTypeDefinitionPosition::try_from)
            else {
                return Vec::new();
            };
            (&field.schema, field_type)
        }
        OpPathElement::InlineFragment(fragment) => (&fragment.schema, fragment.casted_type()),
    };
    op_path
        .iter()
        .filter_map(|element| {
            let directives = match element.as_ref() {
                OpPathElement::Field(field) => condition_directives(&field.directives),
                OpPathElement::InlineFragment(fragment) => {
                    condition_directives(&fragment.directives)
                }
            };
            (!directives.is_empty()).then(|| {
                Arc::new(OpPathElement::InlineFragment(InlineFragment {
                    schema: schema.clone(),
                    parent_type_position: parent_type.clone(),
                    type_condition_position: None,
                    directives,
                    selection_id: SelectionId::new(),
                }))
            })
        })
        .collect()
}

/// Where the inputs a dependent fetch reads from `pending` are selected,
/// and the conditions they contribute to the representation under. Inputs
/// keep the path conditions and the field's own: selected unconditionally,
/// they would execute a parent mutation field the client skipped. The
/// context keeps a representation built from differently gated inputs
/// consistent when their fetches merge.
pub(super) fn input_gate(
    pending: &PendingSelection,
) -> Result<(SharedPath<Arc<OpPathElement>>, OpGraphPathContext), FederationError> {
    let path = with_own_conditions(&pending.op_path, &pending.selection);
    let needed_under = path_conditions_context(&path)?;
    Ok((path, needed_under))
}

/// `op_path` followed by the @skip/@include on the `selection` field itself
/// (`email @include(if: $x)`) as a condition-only fragment.
fn with_own_conditions(
    op_path: &SharedPath<Arc<OpPathElement>>,
    selection: &Selection,
) -> SharedPath<Arc<OpPathElement>> {
    let Selection::Field(field_sel) = selection else {
        return op_path.clone();
    };
    let field = &field_sel.field;
    let conditions = condition_directives(&field.directives);
    if conditions.is_empty() {
        return op_path.clone();
    }
    op_path.pushed(Arc::new(OpPathElement::InlineFragment(InlineFragment {
        schema: field.schema.clone(),
        parent_type_position: field.field_position.parent(),
        type_condition_position: None,
        directives: conditions,
        selection_id: SelectionId::new(),
    })))
}

/// The conditions governing the key inputs also govern their contribution
/// to the entity representation when differently gated fetches merge.
pub(super) fn path_conditions_context(
    op_path: &SharedPath<Arc<OpPathElement>>,
) -> Result<OpGraphPathContext, FederationError> {
    op_path
        .iter()
        .try_fold(OpGraphPathContext::default(), |context, element| {
            context.with_context_of(element)
        })
}

// ---------------------------------------------------------------------------
// Methods on FieldRoutingSearchSpace
// ---------------------------------------------------------------------------

impl FieldRoutingSearchSpace {
    /// Alias the condition fields whose response key, at the position the
    /// conditions are selected, could hold a different field.
    fn stage_condition_aliases(
        &self,
        state: &mut PlanState,
        pending: &PendingSelection,
        requires_conditions: &Arc<SelectionSet>,
    ) -> Result<AliasedConditions, FederationError> {
        let merge_at = self.pending_merge_at(state, pending);
        alias_condition_fields(
            requires_conditions,
            &mut state.condition_alias_ids,
            |field| self.response_keys.condition_needs_alias(&merge_at, field),
        )
    }

    /// Handle @requires on the routed edge, applying the resolution strategy
    /// the routing choice already names.
    pub(super) fn apply_requires(
        &self,
        state: &mut PlanState,
        ctx: &CommitCtx<'_>,
        requires_conditions: &Arc<SelectionSet>,
        target: CommitTarget,
    ) -> Result<CommitTarget, FederationError> {
        let CommitCtx {
            pending,
            choice,
            key_hop_edge,
        } = *ctx;

        if choice.is_key_hop() {
            let source = self.node_source(pending.query_graph_node)?;
            let (conditions, alias_rewrites) =
                self.stage_condition_aliases(state, pending, requires_conditions)?;
            let conditions = match key_hop_edge {
                Some(_) => widen_aliases_with_keys(
                    &conditions,
                    &alias_rewrites,
                    entering_keys(
                        &state.graph,
                        choice,
                        key_hop_edge,
                        source.type_pos.type_name(),
                    ),
                )?,
                None => conditions,
            };
            let input_conflict = key_hop_edge.is_some()
                && Self::has_conflicting_requires_inputs(
                    &state.graph,
                    target.fetch_node,
                    &conditions,
                    &alias_rewrites,
                );
            let (gate_path, needed_under) = input_gate(pending)?;
            let input = Arc::new(InputContribution::Requires {
                source_type_name: source.type_pos.type_name().clone(),
                conditions: conditions.clone(),
                condition_alias_rewrites: alias_rewrites,
                needed_under,
            });
            let dest = if input_conflict {
                // The original target.fetch_node is abandoned: it retains its
                // key-hop edge and inputs but receives no query selections, so
                // plan_builder's empty-selection pruning drops it.
                let merge_at = state.graph.merge_at(target.fetch_node).to_vec();
                let split_group = state.graph.add_entity_group_with_defer(
                    choice.target_subgraph(),
                    merge_at,
                    pending.defer_ref.clone(),
                );
                // The key enters from the hop's last edge, whose parent is
                // the last intermediate fetch of a chained hop.
                let key_hop_edge = key_hop_edge.unwrap();
                let key_parent = state
                    .graph
                    .edge_source(key_hop_edge)
                    .ok_or_else(|| FederationError::internal("key hop edge without a source"))?;
                let inputs = state.graph.clone_key_inputs(key_hop_edge);
                state.graph.add_dependency(key_parent, split_group, inputs);
                Self::route_key_to_split_group(state, target.fetch_node, split_group);
                split_group
            } else {
                target.fetch_node
            };

            // Split the staged conditions: aliasing keeps field names, so a
            // connector anchor maps the same fields with or without aliases.
            let (in_place, routed) = self.split_in_place(
                state,
                pending,
                &conditions,
                choice.requires_resolvable_in_place(),
            );
            if let Some(in_place) = &in_place {
                state
                    .graph
                    .append_selection(pending.fetch_node, &gate_path, Some(in_place));
                state.graph.add_input(
                    pending.fetch_node,
                    dest,
                    input.with_conditions(in_place.clone()),
                )?;
            }
            if let Some(routed) = &routed {
                self.push_condition_pendings_at(state, pending, routed, dest, &gate_path, input)?;
            }
            return Ok(CommitTarget {
                fetch_node: dest,
                ..target
            });
        }

        if !choice.requires_resolvable_in_place() {
            return Err(FederationError::internal(
                "non-hop routing choice with @requires conditions not resolvable in place",
            ));
        }

        // In place: the fields sit alongside the field. No entity
        // representation reads them, so aliases need no rename back.
        let (conditions, _) = self.stage_condition_aliases(state, pending, requires_conditions)?;
        let (gate_path, _) = input_gate(pending)?;
        state
            .graph
            .append_selection(target.fetch_node, &gate_path, Some(&conditions));
        Ok(target)
    }

    /// Route the key fields the hop's last fetch doesn't select to
    /// `split_group` as well. The hop pushed them as condition pendings for
    /// the group it entered, which the split group replaces for this field;
    /// without them the split group's representation has no key.
    fn route_key_to_split_group(
        state: &mut PlanState,
        entered_group: NodeIndex,
        split_group: NodeIndex,
    ) {
        let key_pendings: Vec<PendingSelection> = state
            .pending
            .iter()
            .filter(|pending| {
                pending.condition.as_ref().is_some_and(|condition| {
                    condition.consumer == entered_group && condition.input.rewrite_info().is_some()
                })
            })
            .map(|pending| {
                let mut copy = PendingSelection::clone(pending);
                if let Some(condition) = &mut copy.condition {
                    condition.consumer = split_group;
                }
                copy
            })
            .collect();
        for pending in key_pendings {
            state.push_pending(pending);
        }
    }

    /// Whether adding these inputs to `node` would put two different fields
    /// under one key of the entity representation. An alias is renamed back
    /// by removing and reinserting the key, so it replaces whatever another
    /// input put there.
    fn has_conflicting_requires_inputs(
        graph: &super::super::fetch_graph::FetchGraph,
        node: NodeIndex,
        new_conditions: &Arc<SelectionSet>,
        new_rewrites: &[(Name, Name)],
    ) -> bool {
        if graph.has_conflicting_condition_rewrites(node, new_rewrites) {
            return true;
        }
        graph
            .incoming_inputs(node)
            .filter(|input| input.is_representation())
            .any(|input| {
                let rewrites = input.condition_alias_rewrites();
                if !rewrites.is_empty() {
                    return Self::aliased_input_collides_with_plain(rewrites, new_conditions);
                }
                Self::plain_input_has_argument_conflict(input.conditions(), new_conditions)
                // Splitting cannot separate a condition from the key it
                // enters with, so key inputs are handled by widening the
                // alias instead (`widen_aliases_with_key_inputs`).
                || (input.rewrite_info().is_none()
                    && Self::aliased_input_collides_with_plain(new_rewrites, input.conditions()))
            })
    }

    /// Two plain inputs share a response name but differ in arguments.
    fn plain_input_has_argument_conflict(
        existing_conditions: &SelectionSet,
        new_conditions: &Arc<SelectionSet>,
    ) -> bool {
        for existing_sel in existing_conditions.selections.values() {
            let Selection::Field(existing_field) = existing_sel else {
                continue;
            };
            let existing_name = existing_field.field.response_name();
            for new_sel in new_conditions.selections.values() {
                let Selection::Field(new_field) = new_sel else {
                    continue;
                };
                if new_field.field.response_name() == existing_name
                    && new_field.field.arguments != existing_field.field.arguments
                {
                    return true;
                }
            }
        }
        false
    }

    /// A plain condition's response name matches a rewrite's original name,
    /// so the rename-back would overwrite the plain data at runtime.
    fn aliased_input_collides_with_plain(
        rewrites: &[(Name, Name)],
        plain_conditions: &SelectionSet,
    ) -> bool {
        rewrites.iter().any(|(_alias, original)| {
            plain_conditions.selections.values().any(
                |sel| matches!(sel, Selection::Field(field) if field.field.response_name() == original),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use apollo_compiler::name;

    use super::*;
    use crate::operation::Field;
    use crate::operation::InlineFragment;
    use crate::operation::SelectionId;
    use crate::schema::ValidFederationSchema;
    use crate::schema::position::CompositeTypeDefinitionPosition;
    use crate::schema::position::ObjectTypeDefinitionPosition;

    #[test]
    fn context_inputs_are_ignored_when_checking_requires_argument_conflicts() {
        use super::super::super::fetch_graph::ContextArgument;
        use super::super::super::fetch_graph::FetchGraph;

        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            "type Query { ancestor: Ancestor }
             type Ancestor { value(arg: Int): String }
             type Entity { value(arg: Int): String }",
            "schema.graphql",
        )
        .expect("valid schema");
        let schema = ValidFederationSchema::new(schema).expect("valid federation schema");
        let selection = |ty: Name, fields| {
            let parent = schema.get_type(&ty).expect("type exists");
            Arc::new(
                SelectionSet::parse(
                    schema.clone(),
                    parent.try_into().expect("composite type"),
                    fields,
                )
                .expect("valid selection"),
            )
        };
        let ancestor = selection(name!("Ancestor"), "value(arg: 1)");
        let required = selection(name!("Entity"), "value(arg: 2)");
        let other_required = selection(name!("Entity"), "value(arg: 3)");
        let requires = |conditions| InputContribution::Requires {
            source_type_name: name!("Entity"),
            conditions,
            condition_alias_rewrites: Vec::new(),
            needed_under: Default::default(),
        };
        let mut graph = FetchGraph::new();
        let parent = graph.add_entity_group(&Arc::from("producer"), vec![]);
        let child = graph.add_entity_group(&Arc::from("consumer"), vec![]);
        graph
            .add_input(parent, child, requires(other_required))
            .expect("acyclic dependency");
        assert!(FieldRoutingSearchSpace::has_conflicting_requires_inputs(
            &graph,
            child,
            &required,
            &[],
        ));

        let child = graph.add_entity_group(&Arc::from("consumer"), vec![]);
        graph
            .add_input(
                parent,
                child,
                InputContribution::Context {
                    conditions: ancestor.clone(),
                    argument: Arc::new(ContextArgument {
                        selection: ancestor,
                        parent_levels: 1,
                        variable: name!("contextualArgument"),
                        variable_type: apollo_compiler::Node::new(
                            apollo_compiler::ast::Type::Named(name!("String")),
                        ),
                    }),
                },
            )
            .expect("acyclic dependency");
        graph
            .add_input(parent, child, requires(required.clone()))
            .expect("existing edge");
        assert!(!FieldRoutingSearchSpace::has_conflicting_requires_inputs(
            &graph,
            child,
            &required,
            &[],
        ));
    }

    fn fragment_with_directive(directive: &str) -> Arc<OpPathElement> {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            "type Query { x: Int }",
            "schema.graphql",
        )
        .expect("valid schema");
        let schema = ValidFederationSchema::new(schema).expect("valid federation schema");
        let parent: CompositeTypeDefinitionPosition =
            CompositeTypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
                type_name: name!("Query"),
            });
        let directives: DirectiveList = std::iter::once(apollo_compiler::ast::Directive::new(
            Name::new(directive).expect("valid name"),
        ))
        .collect();
        Arc::new(OpPathElement::InlineFragment(InlineFragment {
            schema,
            parent_type_position: parent.clone(),
            type_condition_position: Some(parent),
            directives,
            selection_id: SelectionId::new(),
        }))
    }

    fn field_element() -> Arc<OpPathElement> {
        let schema = apollo_compiler::schema::Schema::parse_and_validate(
            "type Query { x: X } type X { value: Int }",
            "schema.graphql",
        )
        .expect("valid schema");
        let schema = ValidFederationSchema::new(schema).expect("valid federation schema");
        Arc::new(OpPathElement::Field(Field {
            schema,
            field_position: crate::schema::position::FieldDefinitionPosition::Object(
                ObjectTypeDefinitionPosition {
                    type_name: name!("Query"),
                }
                .field(name!("x")),
            ),
            alias: None,
            arguments: Default::default(),
            directives: Default::default(),
            sibling_typename: None,
        }))
    }

    /// Only @skip/@include are Boolean conditions a key hop must replay
    /// into the entity fetch. A fragment carrying an unrelated directive
    /// (e.g. @defer) is not a condition.
    #[test]
    fn path_condition_fragments_only_match_skip_include() {
        let skip = SharedPath::new().pushed(fragment_with_directive("skip"));
        assert_eq!(path_condition_fragments(&skip).len(), 1);

        let other = SharedPath::new().pushed(fragment_with_directive("defer"));
        assert_eq!(
            path_condition_fragments(&other).len(),
            0,
            "a non-condition directive must not be treated as @skip/@include",
        );
    }

    #[test]
    fn non_trailing_skip_is_preserved() {
        let path = SharedPath::new()
            .pushed(fragment_with_directive("skip"))
            .pushed(field_element());
        let fragments = path_condition_fragments(&path);
        assert_eq!(fragments.len(), 1);
        assert!(matches!(
            fragments[0].as_ref(),
            OpPathElement::InlineFragment(fragment)
                if fragment.parent_type_position.type_name() == &name!("X")
                    && fragment.type_condition_position.is_none()
        ));
    }

    /// Only top-level fields get aliases; a fragment keeps the names of the
    /// fields inside it. A field with the same identity reuses its alias.
    #[test]
    fn alias_condition_fields_aliases_fields_and_keeps_fragments() {
        let sdl =
            "type Query { i: I } interface I { a: Int } type A implements I { a: Int b: Int }";
        let schema = apollo_compiler::schema::Schema::parse_and_validate(sdl, "schema.graphql")
            .expect("valid schema");
        let schema = ValidFederationSchema::new(schema).expect("valid federation schema");
        let interface = schema.get_type(&name!("I")).expect("I exists");
        let conditions = SelectionSet::parse(
            schema,
            interface.try_into().expect("I is composite"),
            "a ... on A { b }",
        )
        .expect("conditions parse");
        let conditions = Arc::new(conditions);
        let mut alias_ids = Vec::new();
        for _ in 0..2 {
            let (aliased, rewrites) =
                alias_condition_fields(&conditions, &mut alias_ids, |_| true).expect("aliases");
            assert_eq!(aliased.to_string(), "{ __require_0_a: a ... on A { b } }");
            assert_eq!(rewrites, vec![(name!("__require_0_a"), name!("a"))]);
        }
    }
}
