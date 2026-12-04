//! Building the selection set a plan fetches.
//!
//! Port of the structural helpers in `Apollo/Definitions/QueryPlanCompleteness.lean`. A query plan
//! says *where* each fetch runs — a flatten path of response keys — and *what* it selects there.
//! Turning that back into one operation means mounting each fetch's selections at its path, which
//! is what [`selections_at`] does.
//!
//! A fetch data path names **response keys, not fields**, so the field a path element stands for
//! can only be recovered by following the path through what has already been fetched. A key may
//! also be reached by more than one field, so following it reproduces *every* distinct copy.
//!
//! A path element's type condition names **object types, compared literally** with each object's
//! `__typename`, along the path and where it ends, as the router's `iterate_path` compares them: an
//! interface's or a union's name selects nothing, and a key that an index follows selects nothing
//! below it if it carries a condition, a list having no `__typename`. Grounding a name through its
//! possible types would credit fetches the router never runs.
//!
//! Two elements reach nothing and appear in no flatten path: `TypenameEquals` addresses data by
//! runtime type rather than by response key, and `Parent` moves up, so it cannot be followed
//! downwards. Both are used only by fetch data rewrites, whose paths `context` reads instead.
//!
//! # Fragment spreads
//!
//! `query_compare` resolves spreads where it reaches them, symmetrically with inline fragments,
//! and the client operation is compared that way. A fetch's selections cannot be: everything a
//! plan fetches accumulates into **one** buffer whose selections come from as many documents as
//! there are fetches, fragment names are per-document, and two subgraph operations may each define
//! `F` differently. There is no single fragment map under which the merged buffer resolves, so the
//! spreads have to go at the boundary, as the legacy checker effectively does when it converts
//! each fetch operation to a response shape.
//!
//! # Key renamers
//!
//! What a fetch contributes is what it selects, under the key renames its output rewrites apply.
//! A rename is what makes a `@requires` field reachable under the key the fetch's `requires` entry
//! names, when the planner had to alias it — two entity types requiring the same field at
//! different types cannot both select it unaliased.
//!
//! Input rewrites rename the other way: the representation a fetch sends. Soundness applies them
//! forwards here, to check an entry and a demand against them, and a `TypenameEquals` filter
//! renames at a position it meets ([`type_filter_meets`]). Taking a demand back through them is
//! done as each entry reads it (`representation::invert_through`).
//!
//! An output rename filtered by type is walked apart ([`apply_output_renamers`]): it divides the
//! position it reaches by runtime type. The router tests the filter with `is_object_of_type`, which
//! an object without `__typename` passes whatever the filter, so an object is renamed when its type
//! is in the filter or the fetch selected it no `__typename`, and keeps its key otherwise. Where
//! both happen, the renamed field is reproduced under a fragment on each renamed type and the field
//! as it was under one on each other type. Below the root, an object also gets what the other
//! selections at its response name select, which may give it `__typename`.

use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable::FragmentMap;
use apollo_compiler::executable::InlineFragment;
use apollo_compiler::executable::Selection;
use apollo_compiler::executable::SelectionSet;

use super::super::query_compare::conditions::BooleanLiteral;
use super::ComparisonError;
use super::representation::SchemaTypeLookup;
use crate::query_plan::FetchDataPathElement;
use crate::query_plan::FetchDataRewrite;
use crate::schema::ValidFederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::utils::field_selections;

//==================================================================================================
// Accumulating fetch selection set
//==================================================================================================

/// The possible object type names a path element is restricted to, read as a disjunction.
/// `None` — rather than an empty list — means unrestricted.
///
/// The query plan calls these `Conditions`, which invites confusion with the Boolean
/// `@skip`/`@include` conditions on a condition node. These are *type* conditions.
pub(super) type TypeCondition = [Name];

/// A fetch's selections with its own fragment spreads inlined, each becoming an inline fragment
/// carrying the definition's type condition, the spread's directives and the definition's
/// selections.
///
/// Terminates because a valid document has no fragment reference cycles.
pub(super) fn inline_fragment_spreads(
    selections: &[Selection],
    fragments: &FragmentMap,
) -> Result<Vec<Selection>, ComparisonError> {
    let mut out = Vec::with_capacity(selections.len());
    for selection in selections {
        match selection {
            Selection::Field(field) => {
                let mut copy = (**field).clone();
                if let Some(selection_set) = &mut copy.selection_set {
                    selection_set.selections =
                        inline_fragment_spreads(field_selections(field), fragments)?;
                }
                out.push(Selection::Field(Node::new(copy)));
            }
            Selection::InlineFragment(fragment) => {
                let mut copy = (**fragment).clone();
                copy.selection_set.selections =
                    inline_fragment_spreads(&fragment.selection_set.selections, fragments)?;
                out.push(Selection::InlineFragment(Node::new(copy)));
            }
            Selection::FragmentSpread(spread) => {
                let definition = fragments.get(&spread.fragment_name).ok_or_else(|| {
                    ComparisonError::new(format!(
                        "fetch operation spreads `{}`, which it does not define",
                        spread.fragment_name
                    ))
                })?;
                out.push(Selection::InlineFragment(Node::new(InlineFragment {
                    type_condition: Some(definition.type_condition().clone()),
                    directives: spread.directives.clone(),
                    selection_set: selection_set(
                        definition.selection_set.ty.clone(),
                        inline_fragment_spreads(&definition.selection_set.selections, fragments)?,
                    ),
                })))
            }
        }
    }
    Ok(out)
}

/// A fetch's selections with every fragment's type condition narrowed to the object types its
/// subgraph admits there, which is all the fetch can return under it.
///
/// A type condition is nominal, and the subgraph's schema, which the fetch is written in, can admit
/// fewer object types at it than the supergraph's, where the plan is compared: a member another
/// subgraph adds to a union, or an implementation it adds to an interface. Left as written, the
/// fragment would be credited in the supergraph with objects the subgraph never returns from it.
/// So a fragment on a type the supergraph admits more objects at becomes one fragment per object
/// type the subgraph admits there; one the two agree on is kept as written. A subgraph object type
/// that is a supergraph interface, an interface object, still reads as every implementation, which
/// it stands for.
///
/// `interpret_fetch_node` computes the response shape in the supergraph schema and does not do
/// this.
pub(super) fn narrow_type_conditions(
    schema: &ValidFederationSchema,
    subgraph_schema: &ValidFederationSchema,
    selections: &[Selection],
) -> Vec<Selection> {
    narrow_with(
        &SchemaTypeLookup::new(schema),
        &SchemaTypeLookup::new(subgraph_schema),
        selections,
    )
}

/// `narrow_type_conditions`, with each schema's possible types looked up once.
fn narrow_with(
    supergraph_types: &SchemaTypeLookup<'_>,
    subgraph_types: &SchemaTypeLookup<'_>,
    selections: &[Selection],
) -> Vec<Selection> {
    let mut out = Vec::with_capacity(selections.len());
    for selection in selections {
        match selection {
            Selection::Field(field) => {
                let mut copy = (**field).clone();
                if let Some(selection_set) = &mut copy.selection_set {
                    selection_set.selections =
                        narrow_with(supergraph_types, subgraph_types, field_selections(field));
                }
                out.push(Selection::Field(Node::new(copy)));
            }
            Selection::InlineFragment(fragment) => {
                let below = narrow_with(
                    supergraph_types,
                    subgraph_types,
                    &fragment.selection_set.selections,
                );
                let Some(type_condition) = &fragment.type_condition else {
                    let mut copy = (**fragment).clone();
                    copy.selection_set.selections = below;
                    out.push(Selection::InlineFragment(Node::new(copy)));
                    continue;
                };
                let applied = subgraph_types.possible_types(type_condition);
                if supergraph_types
                    .possible_types(type_condition)
                    .iter()
                    .all(|ty| applied.contains(ty))
                {
                    let mut copy = (**fragment).clone();
                    copy.selection_set.selections = below;
                    out.push(Selection::InlineFragment(Node::new(copy)));
                } else {
                    out.extend(applied.iter().cloned().map(|object_type| {
                        Selection::InlineFragment(Node::new(InlineFragment {
                            type_condition: Some(object_type.clone()),
                            directives: fragment.directives.clone(),
                            selection_set: selection_set(object_type, below.clone()),
                        }))
                    }));
                }
            }
            // Spreads are inlined before a fetch's selections are read.
            Selection::FragmentSpread(_) => out.push(selection.clone()),
        }
    }
    out
}

/// Guards selections by the runtime types a path element narrowed the position to, so that a
/// requirement is mounted only where the fetch runs.
/// - A selection written under a fragment already carries its own condition; this is for the
///   unguarded case, where the narrowing would otherwise be lost.
/// - Several types are a disjunction, so each takes its own copy. Only an object name takes one:
///   the router compares each name literally with an object's `__typename`, so an abstract name
///   selects nothing.
/// - An unnarrowed position is returned untouched, which is every position in a plan built
///   without `--type-conditioned-fetching`.
fn under_reached_types(
    schema: &ValidFederationSchema,
    reached: Option<&TypeCondition>,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    let Some(type_names) = reached else {
        return selections;
    };
    if selections.is_empty() {
        return selections;
    }
    type_names
        .iter()
        .filter(|type_name| is_object_type(schema, type_name))
        .map(|type_name| {
            Selection::InlineFragment(Node::new(InlineFragment {
                type_condition: Some(type_name.clone()),
                directives: Default::default(),
                selection_set: selection_set(type_name.clone(), selections.clone()),
            }))
        })
        .collect()
}

/// Wraps a selection set in one selection unless it is empty, so a path that matches nothing
/// contributes nothing.
pub(super) fn wrap_non_empty(
    wrap: impl FnOnce(Vec<Selection>) -> Selection,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    if selections.is_empty() {
        Vec::new()
    } else {
        vec![wrap(selections)]
    }
}

/// Guards a selection set by the condition branches it sits under, one nested inline fragment per
/// branch.
///
/// No condition means no guard, and an empty selection set stays empty rather than becoming an
/// empty guarded fragment.
pub(super) fn under_condition(
    condition: &[BooleanLiteral],
    parent_type: &Name,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    let directives = condition
        .iter()
        .map(|literal| literal.to_directive().into())
        .collect();
    under_directives(&ast::DirectiveList(directives), parent_type, selections)
}

/// Guards a selection set by a list of directives, one inline fragment with no type condition per
/// directive, nested, the first outermost.
///
/// `@skip` and `@include` are not repeatable, so one fragment holding two of either is invalid; the
/// planner nests one fragment per condition in force (`wrap_selection_with_type_and_conditions`),
/// which reads the same, every directive having to admit the selections. No directives means no
/// guard, and an empty selection set stays empty rather than becoming an empty guarded fragment.
pub(super) fn under_directives(
    directives: &ast::DirectiveList,
    parent_type: &Name,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    directives
        .iter()
        .rev()
        .fold(selections, |selections, directive| {
            wrap_non_empty(
                |selections| {
                    Selection::InlineFragment(Node::new(InlineFragment {
                        type_condition: None,
                        directives: ast::DirectiveList(vec![directive.clone()]),
                        selection_set: selection_set(parent_type.clone(), selections),
                    }))
                },
                selections,
            )
        })
}

/// An inline fragment on `type_condition` under `directives`, the first on it and the rest nested
/// inside ([`under_directives`]), as `wrap_selection_with_type_and_conditions` writes one.
pub(super) fn inline_fragment_under(
    type_condition: Option<&Name>,
    parent_type: &Name,
    directives: &ast::DirectiveList,
    selections: Vec<Selection>,
) -> Selection {
    let ty = type_condition.unwrap_or(parent_type).clone();
    let (first, rest) = match directives.split_first() {
        Some((first, rest)) => (
            ast::DirectiveList(vec![first.clone()]),
            ast::DirectiveList(rest.to_vec()),
        ),
        None => (ast::DirectiveList::default(), ast::DirectiveList::default()),
    };
    Selection::InlineFragment(Node::new(InlineFragment {
        type_condition: type_condition.cloned(),
        directives: first,
        selection_set: selection_set(ty.clone(), under_directives(&rest, &ty, selections)),
    }))
}

/// `selections` with fragments that say nothing removed: a fragment with no directives on the
/// type of the fragment directly enclosing it is spliced into it, and adjacent sibling fragments
/// on one type under the same directives are merged into the first. Neither changes what is
/// selected, under which types and conditions, or in which order, so inclusion reads the result as
/// it reads `selections`; it only has fewer fragments to read. Only adjacent fragments are merged,
/// since field collection takes the first field of a response key as the group's representative.
pub(super) fn collapse_fragments(selections: Vec<Selection>) -> Vec<Selection> {
    collapse_under(None, selections)
}

fn collapse_under(enclosing: Option<&Name>, selections: Vec<Selection>) -> Vec<Selection> {
    let mut out: Vec<Selection> = Vec::with_capacity(selections.len());
    for selection in selections {
        match selection {
            Selection::Field(field) => {
                let mut copy = (*field).clone();
                if let Some(selection_set) = &mut copy.selection_set {
                    selection_set.selections =
                        collapse_under(None, std::mem::take(&mut selection_set.selections));
                }
                out.push(Selection::Field(Node::new(copy)));
            }
            Selection::InlineFragment(fragment) => {
                let mut copy = (*fragment).clone();
                let inner = collapse_under(
                    copy.type_condition.as_ref(),
                    std::mem::take(&mut copy.selection_set.selections),
                );
                if copy.directives.is_empty()
                    && copy.type_condition.is_some()
                    && copy.type_condition.as_ref() == enclosing
                {
                    out.extend(inner);
                    continue;
                }
                if let Some(Selection::InlineFragment(previous)) = out.last_mut()
                    && previous.type_condition == copy.type_condition
                    && previous.directives == copy.directives
                {
                    previous.make_mut().selection_set.selections.extend(inner);
                    continue;
                }
                copy.selection_set.selections = inner;
                out.push(Selection::InlineFragment(Node::new(copy)));
            }
            Selection::FragmentSpread(_) => out.push(selection),
        }
    }
    out
}

/// A `requires` entry's `@skip`/`@include` conditions as the directives they stand for.
pub(super) fn condition_directives(
    conditions: &[crate::query_plan::requires_selection::Condition],
) -> ast::DirectiveList {
    use crate::query_plan::requires_selection::ConditionValue;
    ast::DirectiveList(
        conditions
            .iter()
            .map(|condition| {
                let value = match &condition.if_ {
                    ConditionValue::Boolean(value) => ast::Value::Boolean(*value),
                    ConditionValue::Variable(name) => ast::Value::Variable(name.clone()),
                };
                Node::new(ast::Directive {
                    name: condition.kind.directive_name(),
                    arguments: vec![Node::new(ast::Argument {
                        name: apollo_compiler::name!("if"),
                        value: Node::new(value),
                    })],
                })
            })
            .collect(),
    )
}

pub(super) fn selection_set(ty: Name, selections: Vec<Selection>) -> SelectionSet {
    let mut set = SelectionSet::new(ty);
    set.selections = selections;
    set
}

/// Does `pending` admit a fragment carrying `fragment_type`?
///
/// An unrestricted pending condition admits everything, and so does a fragment with no type
/// condition of its own.
fn type_condition_admits(
    schema: &ValidFederationSchema,
    pending: Option<&TypeCondition>,
    fragment_type: Option<&Name>,
) -> bool {
    let (Some(type_names), Some(fragment_type)) = (pending, fragment_type) else {
        return true;
    };
    // The path's condition names object types, compared literally with each object's `__typename`
    // as the router's `iterate_path` compares them; the fragment's own condition may be abstract.
    // So the question is whether one of the names is an object type the fragment reaches -- a name
    // that is no object type, an interface's or a union's, admits nothing.
    type_names
        .iter()
        .any(|type_name| type_includes_object(schema, fragment_type, type_name))
}

/// The object types a type name grounds to, sorted. Empty if the schema does not declare it, or it
/// is not composite.
pub(super) fn possible_types(schema: &ValidFederationSchema, type_name: &Name) -> Vec<Name> {
    #[cfg(test)]
    cost_tests::TYPE_LISTS_BUILT.with(|built| built.set(built.get() + 1));
    let Ok(position) = schema.get_type(type_name) else {
        return Vec::new();
    };
    let Ok(composite) = position.try_into() else {
        return Vec::new();
    };
    let Ok(types) = schema.possible_runtime_types(composite) else {
        return Vec::new();
    };
    let mut names: Vec<Name> = types.into_iter().map(|ty| ty.type_name).collect();
    names.sort();
    names
}

/// Spec `DoesFragmentTypeApply` at a runtime object type.
pub(super) fn does_fragment_type_apply(
    schema: &ValidFederationSchema,
    object_type: &Name,
    type_condition: Option<&Name>,
) -> bool {
    type_condition.is_none_or(|condition| possible_types(schema, condition).contains(object_type))
}

/// The named type a field returns, as the supergraph declares it.
pub(super) fn field_output_type(
    schema: &ValidFederationSchema,
    parent_type: &Name,
    field_name: &Name,
) -> Option<Name> {
    let field = match schema.schema().types.get(parent_type)? {
        apollo_compiler::schema::ExtendedType::Object(ty) => ty.fields.get(field_name),
        apollo_compiler::schema::ExtendedType::Interface(ty) => ty.fields.get(field_name),
        _ => None,
    }?;
    Some(field.ty.inner_named_type().clone())
}

/// The type condition a list of written conditions jointly imposes: the intersection of the object
/// types each admits. `None` — rather than an empty list — means unrestricted.
pub(super) fn admitted_types(schema: &ValidFederationSchema, guards: &[Name]) -> Option<Vec<Name>> {
    let mut admitted: Option<Vec<Name>> = None;
    for guard in guards {
        let types = possible_types(schema, guard);
        admitted = Some(match admitted {
            None => types,
            Some(current) => types
                .into_iter()
                .filter(|ty| current.contains(ty))
                .collect(),
        });
    }
    admitted
}

/// Is `object_name` one of the runtime types of `type_name`?
///
/// Asked of the sets the schema keeps, an interface's implementing objects and a union's members,
/// rather than of a copy of them ([`ValidFederationSchema::possible_runtime_types`]), which costs
/// a set built per question; the mounting walk asks it of every fragment it passes.
pub(super) fn type_includes_object(
    schema: &ValidFederationSchema,
    type_name: &Name,
    object_name: &Name,
) -> bool {
    let Ok(position) = schema.get_type(type_name) else {
        return false;
    };
    let Ok(composite) = CompositeTypeDefinitionPosition::try_from(position) else {
        return false;
    };
    match composite {
        CompositeTypeDefinitionPosition::Object(object) => object.type_name == *object_name,
        CompositeTypeDefinitionPosition::Interface(interface) => schema
            .referencers()
            .get_interface_type(&interface.type_name)
            .is_ok_and(|referencers| {
                referencers
                    .object_types
                    .contains(&ObjectTypeDefinitionPosition {
                        type_name: object_name.clone(),
                    })
            }),
        CompositeTypeDefinitionPosition::Union(union) => {
            union.get(schema.schema()).is_ok_and(|union| {
                union
                    .members
                    .iter()
                    .any(|member| member.as_str() == object_name.as_str())
            })
        }
    }
}

/// Does `holds` hold of every runtime type of `type_name`, as [`possible_types`] lists them? It
/// holds of none where that list is empty. Asked of the sets the schema keeps, as
/// [`type_includes_object`] asks.
fn holds_of_every_possible_type(
    schema: &ValidFederationSchema,
    type_name: &Name,
    holds: impl Fn(&Name) -> bool,
) -> bool {
    let Ok(position) = schema.get_type(type_name) else {
        return true;
    };
    let Ok(composite) = CompositeTypeDefinitionPosition::try_from(position) else {
        return true;
    };
    match composite {
        CompositeTypeDefinitionPosition::Object(object) => holds(&object.type_name),
        CompositeTypeDefinitionPosition::Interface(interface) => schema
            .referencers()
            .get_interface_type(&interface.type_name)
            .map_or(true, |referencers| {
                referencers
                    .object_types
                    .iter()
                    .all(|object| holds(&object.type_name))
            }),
        CompositeTypeDefinitionPosition::Union(union) => {
            union.get(schema.schema()).map_or(true, |union| {
                union.members.iter().all(|member| holds(member))
            })
        }
    }
}

/// Is `type_name` an object type of the schema?
fn is_object_type(schema: &ValidFederationSchema, type_name: &Name) -> bool {
    matches!(
        schema.schema().types.get(type_name),
        Some(apollo_compiler::schema::ExtendedType::Object(_))
    )
}

/// What a path element's narrowing comes to inside an inline fragment it admits: the names the
/// path narrowed to that the fragment reaches.
///
/// A fragment whose runtime types are all among those names states the narrowing itself, so
/// nothing is left for a field below it to be guarded by, and the field is reproduced under the
/// fragments alone. Guarding it again would add a copy per name: `n` names over `n` sibling
/// fragments would mount `n²` copies, each narrowed apart, multiplying every later mount through
/// them. A fragment with no type condition narrows nothing.
fn pending_inside(
    schema: &ValidFederationSchema,
    pending: Option<&TypeCondition>,
    fragment_type: Option<&Name>,
) -> Option<Vec<Name>> {
    let type_names = pending?;
    let Some(fragment_type) = fragment_type else {
        return Some(type_names.to_vec());
    };
    // What the fragment reaches is asked of the schema type by type rather than listed: the walk
    // asks this of every fragment it passes, and an abstract type can reach hundreds.
    if holds_of_every_possible_type(schema, fragment_type, |ty| type_names.contains(ty)) {
        None
    } else {
        Some(
            type_names
                .iter()
                .filter(|ty| type_includes_object(schema, fragment_type, ty))
                .cloned()
                .collect(),
        )
    }
}

/// Guards what is mounted where a path ends by the type condition of its last element, as
/// [`selections_under_key`] guards what it finds below one.
///
/// A fragment the condition admits is kept, with what is inside it guarded by what the two leave
/// between them ([`pending_inside`]); one it does not admit is dropped; an unguarded field takes
/// [`under_reached_types`]'s copies. The router's `iterate_path` selects the objects at the end of
/// a path by the same literal comparison as along it, so a fetch below a condition naming no object
/// of its position never runs. An unnarrowed end mounts what it is given, and so does one whose
/// fragments state the condition, which is how an entity fetch's selections arrive.
///
/// `interpret_plan_node_at_path` carries an element's condition to the next element and so leaves
/// the last one unread; this follows the executor instead.
fn under_type_condition(
    schema: &ValidFederationSchema,
    pending: Option<&TypeCondition>,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    let Some(type_names) = pending else {
        return selections;
    };
    let mut out = Vec::new();
    for selection in selections {
        match &selection {
            Selection::Field(_) => out.extend(under_reached_types(
                schema,
                Some(type_names),
                vec![selection],
            )),
            Selection::InlineFragment(fragment) => {
                if !type_condition_admits(
                    schema,
                    Some(type_names),
                    fragment.type_condition.as_ref(),
                ) {
                    continue;
                }
                let inside =
                    pending_inside(schema, Some(type_names), fragment.type_condition.as_ref());
                let inner = under_type_condition(
                    schema,
                    inside.as_deref(),
                    fragment.selection_set.selections.clone(),
                );
                out.extend(wrap_non_empty(
                    |selections| {
                        let mut copy = (**fragment).clone();
                        copy.selection_set =
                            selection_set(fragment.selection_set.ty.clone(), selections);
                        Selection::InlineFragment(Node::new(copy))
                    },
                    inner,
                ));
            }
            // Unreachable: spreads are inlined before a fetch's selections are mounted.
            Selection::FragmentSpread(_) => out.push(selection),
        }
    }
    out
}

/// Whether a fetch at `path` runs anywhere (`reachesObject`): the router's path reader finds an
/// object there in data shaped like `delivered`, read from `root_type`, the operation's root type.
/// A fetch whose path does not follow the lists along it runs nowhere ([`reaches_object_at`]).
pub(super) fn reaches_object(
    schema: &ValidFederationSchema,
    root_type: &Name,
    delivered: &[Selection],
    path: &[FetchDataPathElement],
) -> bool {
    reaches_object_at(schema, root_type, 0, path, delivered)
}

/// Whether the router's path reader finds an object where `path` ends, starting at a `parent_type`
/// object nested in `lists` lists, in data shaped like `selections` (`reachesObjectAt`). A key
/// reads through any lists above it, as `iterate_path` does; an index steps into one list, and one
/// with a type condition into one or two. A field is found by response name, as [`selections_at`]
/// finds it, and its type gives the lists below it.
///
/// Where `iterate_path` departs from what it means to do, at a key's type condition below a list
/// and at an index's two lists down, this follows the intent, as the model does.
fn reaches_object_at(
    schema: &ValidFederationSchema,
    parent_type: &Name,
    lists: usize,
    path: &[FetchDataPathElement],
    selections: &[Selection],
) -> bool {
    let Some((head, rest)) = path.split_first() else {
        return lists == 0;
    };
    match head {
        FetchDataPathElement::Key(name, type_condition) => reaches_object_under_key(
            schema,
            parent_type,
            name,
            type_condition.is_some(),
            rest,
            selections,
        ),
        FetchDataPathElement::AnyIndex(None) => {
            lists != 0 && reaches_object_at(schema, parent_type, lists - 1, rest, selections)
        }
        FetchDataPathElement::AnyIndex(Some(_)) => {
            (lists == 1 || lists == 2)
                && reaches_object_at(schema, parent_type, 0, rest, selections)
        }
        FetchDataPathElement::TypenameEquals(_) | FetchDataPathElement::Parent => false,
    }
}

/// Whether some field at response key `name` in `base` leads `path` to an object
/// (`reachesObjectUnderKey`). A key with a type condition compares the value it holds, so that
/// value is an object.
fn reaches_object_under_key(
    schema: &ValidFederationSchema,
    parent_type: &Name,
    name: &Name,
    conditioned: bool,
    path: &[FetchDataPathElement],
    base: &[Selection],
) -> bool {
    base.iter().any(|selection| match selection {
        Selection::Field(field) => {
            field.response_name() == name
                && schema
                    .schema()
                    .type_field(parent_type, &field.name)
                    .is_ok_and(|definition| {
                        let lists = list_depth(&definition.ty);
                        (!conditioned || lists == 0)
                            && reaches_object_at(
                                schema,
                                definition.ty.inner_named_type(),
                                lists,
                                path,
                                field_selections(field),
                            )
                    })
        }
        Selection::InlineFragment(fragment) => reaches_object_under_key(
            schema,
            fragment.type_condition.as_ref().unwrap_or(parent_type),
            name,
            conditioned,
            path,
            &fragment.selection_set.selections,
        ),
        // Unreachable: spreads are inlined before a fetch's selections are mounted.
        Selection::FragmentSpread(_) => false,
    })
}

/// The number of list wrappers on a type (`listDepth`).
fn list_depth(ty: &ast::Type) -> usize {
    match ty {
        ast::Type::Named(_) | ast::Type::NonNullNamed(_) => 0,
        ast::Type::List(inner) | ast::Type::NonNullList(inner) => list_depth(inner) + 1,
    }
}

/// The selections that `mounted` becomes when placed at `path` inside `base`.
///
/// `pending` is the type condition carried from the previous path element. It filters *where* the
/// next key may be found, or what is mounted where the path ends ([`under_type_condition`]).
pub(super) fn selections_at(
    schema: &ValidFederationSchema,
    base: &[Selection],
    pending: Option<&TypeCondition>,
    path: &[FetchDataPathElement],
    mounted: &[Selection],
) -> Vec<Selection> {
    let Some((head, rest)) = path.split_first() else {
        return under_type_condition(schema, pending, mounted.to_vec());
    };
    match head {
        FetchDataPathElement::Key(name, type_condition) => selections_under_key(
            schema,
            base,
            pending,
            name,
            type_condition.as_deref(),
            rest,
            mounted,
        ),
        // A key's condition is compared with the value it holds, and a list has no `__typename`,
        // so one carried into an index selects nothing.
        FetchDataPathElement::AnyIndex(_) if pending.is_some() => Vec::new(),
        FetchDataPathElement::AnyIndex(type_condition) => {
            selections_at(schema, base, type_condition.as_deref(), rest, mounted)
        }
        FetchDataPathElement::TypenameEquals(_) | FetchDataPathElement::Parent => Vec::new(),
    }
}

/// Every distinct copy of a response key reachable in `base`, carrying the rest of the path.
///
/// Inline fragments admitted by `pending` are descended into and reproduced, so a reached field
/// keeps the type condition that guarded it, and `pending` also guards a field written without
/// one. Inside a fragment what is carried is what the path and the fragment leave between them
/// ([`pending_inside`]), so a field found below fragments that state the narrowing is reproduced
/// under them alone.
///
/// A reproduced copy repeating one already reproduced at this level, source locations aside, is
/// kept once, where it first occurs. Every fetch mounted at a key leaves its own copy of the path
/// to it, and a later fetch mounted there reproduces each as the same selection; inclusion reads
/// equal selections as one, so kept, the copies would only double with every fetch along a chain
/// at one site. Copies differing in anything else, a guard included, are all kept, in order.
/// The set hashes a copy by its head ([`DistinctCopy`]) and compares copies whole, so it keeps
/// exactly the copies a set of whole selections keeps.
#[allow(clippy::too_many_arguments)]
fn selections_under_key(
    schema: &ValidFederationSchema,
    base: &[Selection],
    pending: Option<&TypeCondition>,
    name: &Name,
    type_condition: Option<&TypeCondition>,
    path: &[FetchDataPathElement],
    mounted: &[Selection],
) -> Vec<Selection> {
    let mut out: IndexSet<DistinctCopy> = IndexSet::default();
    for selection in base {
        match selection {
            Selection::Field(field) => {
                if field.response_name() != name {
                    continue;
                }
                let inner = selections_at(
                    schema,
                    field_selections(field),
                    type_condition,
                    path,
                    mounted,
                );
                let reproduced = wrap_non_empty(
                    |selections| {
                        let mut copy = (**field).clone();
                        copy.selection_set = Some(selection_set(
                            field.ty().inner_named_type().clone(),
                            selections,
                        ));
                        Selection::Field(Node::new(copy))
                    },
                    inner,
                );
                // An unguarded field is selected on every type the path narrowed away.
                out.extend(
                    under_reached_types(schema, pending, reproduced)
                        .into_iter()
                        .map(DistinctCopy),
                );
            }
            Selection::InlineFragment(fragment) => {
                if !type_condition_admits(schema, pending, fragment.type_condition.as_ref()) {
                    continue;
                }
                let inside = pending_inside(schema, pending, fragment.type_condition.as_ref());
                let inner = selections_under_key(
                    schema,
                    &fragment.selection_set.selections,
                    inside.as_deref(),
                    name,
                    type_condition,
                    path,
                    mounted,
                );
                out.extend(
                    wrap_non_empty(
                        |selections| {
                            let mut copy = (**fragment).clone();
                            copy.selection_set =
                                selection_set(fragment.selection_set.ty.clone(), selections);
                            Selection::InlineFragment(Node::new(copy))
                        },
                        inner,
                    )
                    .into_iter()
                    .map(DistinctCopy),
                );
            }
            // Unreachable: `base` holds only what fetches contributed, and
            // `inline_fragment_spreads` removed their spreads at the mount boundary.
            Selection::FragmentSpread(_) => {}
        }
    }
    out.into_iter().map(|copy| copy.0).collect()
}

/// A reproduced copy as [`selections_under_key`] keeps it once: hashed by its head and compared
/// whole. The head is what the copy is at its own level, its name, alias or type condition, its
/// arguments, as a field's own hash takes them regardless of order, and its directives, with the
/// name, alias or type condition of each selection it holds. Equal copies have equal heads, so they
/// hash alike and the set keeps exactly the copies it would keep hashing them whole; what changes
/// is that no hash descends below a copy's own selections or into its field definition, which a
/// whole hash reads at every level of every copy. Copies that differ at their own level, as
/// fetches of one field with different arguments or under different conditions leave them, hash
/// apart, so keeping them is not a comparison of each with every other.
struct DistinctCopy(Selection);

impl std::hash::Hash for DistinctCopy {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let held: &[Selection] = match &self.0 {
            Selection::Field(field) => {
                0u8.hash(state);
                field.name.hash(state);
                field.alias.hash(state);
                // Arguments compare as a set, so they hash as one: the field's own hash combines
                // them the same way.
                field.arguments.len().hash(state);
                field
                    .arguments
                    .iter()
                    .map(|argument| {
                        let mut hasher = std::hash::DefaultHasher::new();
                        argument.hash(&mut hasher);
                        std::hash::Hasher::finish(&hasher)
                    })
                    .fold(0u64, |combined, hashed| combined ^ hashed)
                    .hash(state);
                field.directives.hash(state);
                field_selections(field)
            }
            Selection::InlineFragment(fragment) => {
                1u8.hash(state);
                fragment.type_condition.hash(state);
                fragment.directives.hash(state);
                &fragment.selection_set.selections
            }
            Selection::FragmentSpread(spread) => {
                2u8.hash(state);
                spread.fragment_name.hash(state);
                spread.directives.hash(state);
                return;
            }
        };
        held.len().hash(state);
        for selection in held {
            match selection {
                Selection::Field(field) => {
                    field.name.hash(state);
                    field.alias.hash(state);
                }
                Selection::InlineFragment(fragment) => fragment.type_condition.hash(state),
                Selection::FragmentSpread(spread) => spread.fragment_name.hash(state),
            }
        }
    }
}

impl PartialEq for DistinctCopy {
    fn eq(&self, other: &Self) -> bool {
        #[cfg(test)]
        cost_tests::COPIES_COMPARED.with(|compared| compared.set(compared.get() + 1));
        self.0 == other.0
    }
}

impl Eq for DistinctCopy {}

//==================================================================================================
// Key renamers
//==================================================================================================

/// Which positions a `TypenameEquals` filter applies at: the filter's own object types and the
/// fragment guards in force where a key was reached.
type TypeFilterTest = fn(&ValidFederationSchema, &[Name], &[Name]) -> bool;

/// Applies the key renamers among a fetch's input rewrites, in order, as `apply_rewrites` does, to
/// the representations it sends. Output rewrites are [`apply_output_renamers`].
///
/// A value setter changes a value but no key, so it is passed over: it fakes the `__typename` an
/// interface object is sent with, which nothing here compares.
pub(super) fn apply_key_renamers(
    schema: &ValidFederationSchema,
    applies: TypeFilterTest,
    rewrites: &[Arc<FetchDataRewrite>],
    selections: Vec<Selection>,
) -> Vec<Selection> {
    let mut selections = selections;
    for rewrite in rewrites {
        let FetchDataRewrite::KeyRenamer(renamer) = rewrite.as_ref() else {
            continue;
        };
        selections = rename_key_at(
            schema,
            applies,
            &[],
            &[],
            &renamer.path,
            &renamer.rename_key_to,
            selections,
        );
    }
    selections
}

/// Applies one key renamer, following `rename_at_path`: the path is followed through the fetch's
/// selections and the key it ends at is renamed; a key the path does not reach is left alone.
#[allow(clippy::too_many_arguments)]
fn rename_key_at(
    schema: &ValidFederationSchema,
    applies: TypeFilterTest,
    type_filter: &[Name],
    guards: &[Name],
    path: &[FetchDataPathElement],
    new_key: &Name,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    let Some((head, rest)) = path.split_first() else {
        return selections;
    };
    match head {
        FetchDataPathElement::Key(name, _) if rest.is_empty() => rename_here(
            schema,
            applies,
            type_filter,
            guards,
            name,
            new_key,
            selections,
        ),
        FetchDataPathElement::Key(name, _) => rename_key_under(
            schema,
            applies,
            type_filter,
            guards,
            name,
            rest,
            new_key,
            selections,
        ),
        FetchDataPathElement::TypenameEquals(type_name) => {
            let mut type_filter = type_filter.to_vec();
            type_filter.push(type_name.clone());
            rename_key_at(
                schema,
                applies,
                &type_filter,
                guards,
                rest,
                new_key,
                selections,
            )
        }
        // An index is passed over: a selection set does not tell a list from its elements, and
        // `apply_rewrites` renames in every element of an array. `rename_at_path` rejects one.
        FetchDataPathElement::AnyIndex(_) => rename_key_at(
            schema,
            applies,
            type_filter,
            guards,
            rest,
            new_key,
            selections,
        ),
        // `Parent` moves up, so it cannot be followed downwards.
        FetchDataPathElement::Parent => selections,
    }
}

/// Descends past one response key, carrying the rest of the path, where `applies` admits the
/// filter against the guards in force, as `rename_at_path` filters before it descends. A new level
/// starts with no type filter and no guards, as `rename_at_path` starts with a fresh one.
#[allow(clippy::too_many_arguments)]
fn rename_key_under(
    schema: &ValidFederationSchema,
    applies: TypeFilterTest,
    type_filter: &[Name],
    guards: &[Name],
    name: &Name,
    path: &[FetchDataPathElement],
    new_key: &Name,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    selections
        .into_iter()
        .map(|selection| match selection {
            Selection::Field(field)
                if field.response_name() == name && applies(schema, type_filter, guards) =>
            {
                let mut copy = (*field).clone();
                if let Some(selection_set) = &mut copy.selection_set {
                    selection_set.selections = rename_key_at(
                        schema,
                        applies,
                        &[],
                        &[],
                        path,
                        new_key,
                        std::mem::take(&mut selection_set.selections),
                    );
                }
                Selection::Field(Node::new(copy))
            }
            Selection::InlineFragment(fragment) => {
                let mut copy = (*fragment).clone();
                let mut inner_guards = guards.to_vec();
                if let Some(type_condition) = &fragment.type_condition {
                    inner_guards.push(type_condition.clone());
                }
                copy.selection_set.selections = rename_key_under(
                    schema,
                    applies,
                    type_filter,
                    &inner_guards,
                    name,
                    path,
                    new_key,
                    std::mem::take(&mut copy.selection_set.selections),
                );
                Selection::InlineFragment(Node::new(copy))
            }
            selection => selection,
        })
        .collect()
}

/// Renames every selection at one response key, where the path ends. The rename applies only where
/// `applies` admits the `TypenameEquals` filter against the guards in force.
#[allow(clippy::too_many_arguments)]
fn rename_here(
    schema: &ValidFederationSchema,
    applies: TypeFilterTest,
    type_filter: &[Name],
    guards: &[Name],
    name: &Name,
    new_key: &Name,
    selections: Vec<Selection>,
) -> Vec<Selection> {
    selections
        .into_iter()
        .map(|selection| match selection {
            Selection::Field(field)
                if field.response_name() == name && applies(schema, type_filter, guards) =>
            {
                let mut copy = (*field).clone();
                copy.alias = Some(new_key.clone());
                Selection::Field(Node::new(copy))
            }
            Selection::InlineFragment(fragment) => {
                let mut guards = guards.to_vec();
                if let Some(type_condition) = &fragment.type_condition {
                    guards.push(type_condition.clone());
                }
                let mut copy = (*fragment).clone();
                copy.selection_set.selections = rename_here(
                    schema,
                    applies,
                    type_filter,
                    &guards,
                    name,
                    new_key,
                    std::mem::take(&mut copy.selection_set.selections),
                );
                Selection::InlineFragment(Node::new(copy))
            }
            selection => selection,
        })
        .collect()
}

/// Applies the key renamers among a fetch's output rewrites, in order, as `apply_rewrites` does,
/// from the root of what it received, of `root_type` when known (`applyOutputRenamers`). A value
/// setter is passed over, `apply_output_rewrite` rejecting one.
pub(super) fn apply_output_renamers(
    schema: &ValidFederationSchema,
    root_type: Option<&Name>,
    rewrites: &[Arc<FetchDataRewrite>],
    selections: Vec<Selection>,
) -> Vec<Selection> {
    let mut selections = selections;
    for rewrite in rewrites {
        let FetchDataRewrite::KeyRenamer(renamer) = rewrite.as_ref() else {
            continue;
        };
        let renamed = rename_output_at(
            schema,
            &[],
            root_type,
            &[],
            &[],
            &selections,
            &renamer.path,
            &renamer.rename_key_to,
            &selections,
        );
        selections = renamed;
    }
    selections
}

/// How an output key renamer divides the objects at one of the positions it reaches.
#[derive(Debug, PartialEq)]
enum OutputRename {
    /// Every object there is renamed.
    Everywhere,
    /// No object there is renamed.
    Nowhere,
    /// The objects of `renamed` are, those of `kept` are not, and of any other type the position
    /// holds it is not known, so neither key is credited for them.
    ByType { renamed: Vec<Name>, kept: Vec<Name> },
}

impl OutputRename {
    /// A selection as the rename divides its position: renamed, kept, or a copy under a fragment
    /// on each type it is renamed or kept at.
    fn apply(&self, renamed: Selection, kept: Selection) -> Vec<Selection> {
        let under = |type_name: &Name, selection: &Selection| {
            Selection::InlineFragment(Node::new(InlineFragment {
                type_condition: Some(type_name.clone()),
                directives: Default::default(),
                selection_set: selection_set(type_name.clone(), vec![selection.clone()]),
            }))
        };
        match self {
            OutputRename::Everywhere => vec![renamed],
            OutputRename::Nowhere => vec![kept],
            OutputRename::ByType {
                renamed: renamed_types,
                kept: kept_types,
            } => renamed_types
                .iter()
                .map(|type_name| under(type_name, &renamed))
                .chain(kept_types.iter().map(|type_name| under(type_name, &kept)))
                .collect(),
        }
    }
}

/// How an output key renamer with `type_filter` divides a position of `position_type` under
/// `guards`, its objects getting what `level` selects surely and what `merged` selects at most.
///
/// An object is renamed when its type is in the filter or nothing in `merged` gives it
/// `__typename`, and kept when its type is not and `level` surely does ([`reaches_typename`]). A
/// position whose types are unknown is renamed everywhere if nothing gives an object there
/// `__typename`, and is otherwise credited under neither key.
fn output_rename(
    schema: &ValidFederationSchema,
    type_filter: &[Name],
    position_type: Option<&Name>,
    guards: &[Name],
    level: &[Selection],
    merged: &[Selection],
) -> OutputRename {
    let Some(filter_types) = admitted_types(schema, type_filter) else {
        return OutputRename::Everywhere;
    };
    let Some(held) = position_object_types(schema, position_type, guards) else {
        return if reaches_typename(false, &|_| true, merged) {
            OutputRename::ByType {
                renamed: Vec::new(),
                kept: Vec::new(),
            }
        } else {
            OutputRename::Everywhere
        };
    };
    let reaches = |surely: bool, object_type: &Name, selections: &[Selection]| {
        reaches_typename(
            surely,
            &|fragment_type| does_fragment_type_apply(schema, object_type, fragment_type),
            selections,
        )
    };
    let renamed: Vec<Name> = held
        .iter()
        .filter(|object_type| {
            filter_types.contains(object_type) || !reaches(false, object_type, merged)
        })
        .cloned()
        .collect();
    let kept: Vec<Name> = held
        .iter()
        .filter(|object_type| {
            !filter_types.contains(object_type) && reaches(true, object_type, level)
        })
        .cloned()
        .collect();
    if renamed.len() == held.len() {
        OutputRename::Everywhere
    } else if kept.len() == held.len() {
        OutputRename::Nowhere
    } else {
        OutputRename::ByType { renamed, kept }
    }
}

/// The object types a position can hold, as its static type, when known, and the fragments in
/// force say; `None` when neither says anything.
fn position_object_types(
    schema: &ValidFederationSchema,
    position_type: Option<&Name>,
    guards: &[Name],
) -> Option<Vec<Name>> {
    let from_type = position_type.map(|type_name| possible_types(schema, type_name));
    match (from_type, admitted_types(schema, guards)) {
        (None, guarded) => guarded,
        (from_type, None) => from_type,
        (Some(from_type), Some(guarded)) => Some(
            from_type
                .into_iter()
                .filter(|type_name| guarded.contains(type_name))
                .collect(),
        ),
    }
}

/// Does a selection at response name `__typename` reach an object whose type passes `applies` for
/// each fragment? `surely` asks for an unaliased `__typename` reached through no directive;
/// otherwise any selection at that name counts, the router reading the value at that key whatever
/// field it came from.
fn reaches_typename(
    surely: bool,
    applies: &dyn Fn(Option<&Name>) -> bool,
    selections: &[Selection],
) -> bool {
    selections.iter().any(|selection| match selection {
        Selection::Field(field) => {
            field.response_name() == "__typename"
                && (!surely || (field.name == "__typename" && field.directives.is_empty()))
        }
        Selection::InlineFragment(fragment) => {
            applies(fragment.type_condition.as_ref())
                && (!surely || fragment.directives.is_empty())
                && reaches_typename(surely, applies, &fragment.selection_set.selections)
        }
        Selection::FragmentSpread(_) => false,
    })
}

/// The subselections of every field at response name `name` in `selections` itself, under no
/// fragment and with no directive: what surely merges into such a field's value
/// (`siblingSubselections`).
fn sibling_subselections(name: &Name, selections: &[Selection]) -> Vec<Selection> {
    selections
        .iter()
        .flat_map(|selection| match selection {
            Selection::Field(field)
                if field.response_name() == name && field.directives.is_empty() =>
            {
                field_selections(field).to_vec()
            }
            _ => Vec::new(),
        })
        .collect()
}

/// The subselections of every field at response name `name`, through fragments: what may merge
/// into such a field's value (Spec `CollectFields`).
fn same_name_subselections(name: &Name, selections: &[Selection]) -> Vec<Selection> {
    selections
        .iter()
        .flat_map(|selection| match selection {
            Selection::Field(field) if field.response_name() == name => {
                field_selections(field).to_vec()
            }
            Selection::Field(_) | Selection::FragmentSpread(_) => Vec::new(),
            Selection::InlineFragment(fragment) => {
                same_name_subselections(name, &fragment.selection_set.selections)
            }
        })
        .collect()
}

/// [`rename_key_at`] for an output renamer, carrying the static type of the position the path is
/// at, `position_type`, when known, and what its objects get beside `selections`: `certain` surely,
/// and `merged` at most (`renameOutputAt`).
#[allow(clippy::too_many_arguments)]
fn rename_output_at(
    schema: &ValidFederationSchema,
    type_filter: &[Name],
    position_type: Option<&Name>,
    guards: &[Name],
    certain: &[Selection],
    merged: &[Selection],
    path: &[FetchDataPathElement],
    new_key: &Name,
    selections: &[Selection],
) -> Vec<Selection> {
    let Some((head, rest)) = path.split_first() else {
        return selections.to_vec();
    };
    match head {
        FetchDataPathElement::Key(name, _) => rename_output_under(
            schema,
            type_filter,
            position_type,
            guards,
            &[selections, certain].concat(),
            merged,
            name,
            rest,
            new_key,
            selections,
        ),
        FetchDataPathElement::TypenameEquals(type_name) => {
            let mut type_filter = type_filter.to_vec();
            type_filter.push(type_name.clone());
            rename_output_at(
                schema,
                &type_filter,
                position_type,
                guards,
                certain,
                merged,
                rest,
                new_key,
                selections,
            )
        }
        // An index is passed over, as in `rename_key_at`.
        FetchDataPathElement::AnyIndex(_) => rename_output_at(
            schema,
            type_filter,
            position_type,
            guards,
            certain,
            merged,
            rest,
            new_key,
            selections,
        ),
        FetchDataPathElement::Parent => selections.to_vec(),
    }
}

/// [`rename_here`] and [`rename_key_under`] for an output renamer (`renameOutputUnder`): every
/// selection at `name` is divided by [`output_rename`], its renamed copy renamed to `new_key` where
/// the path ends and descended into otherwise, the selections at `name` in `level` merging in below
/// surely and those in `merged` at most.
#[allow(clippy::too_many_arguments)]
fn rename_output_under(
    schema: &ValidFederationSchema,
    type_filter: &[Name],
    position_type: Option<&Name>,
    guards: &[Name],
    level: &[Selection],
    merged: &[Selection],
    name: &Name,
    path: &[FetchDataPathElement],
    new_key: &Name,
    selections: &[Selection],
) -> Vec<Selection> {
    let mut renamed_selections = Vec::with_capacity(selections.len());
    for selection in selections {
        match selection {
            Selection::Field(field) if field.response_name() == name => {
                let mut copy = (**field).clone();
                if path.is_empty() {
                    copy.alias = Some(new_key.clone());
                } else {
                    let child_type = position_type
                        .and_then(|type_name| field_output_type(schema, type_name, &field.name));
                    if let Some(selection_set) = &mut copy.selection_set {
                        selection_set.selections = rename_output_at(
                            schema,
                            &[],
                            child_type.as_ref(),
                            &[],
                            &sibling_subselections(name, level),
                            &same_name_subselections(name, merged),
                            path,
                            new_key,
                            field_selections(field),
                        );
                    }
                }
                renamed_selections.extend(
                    output_rename(schema, type_filter, position_type, guards, level, merged)
                        .apply(Selection::Field(Node::new(copy)), selection.clone()),
                );
            }
            Selection::InlineFragment(fragment) => {
                let mut inner_guards = guards.to_vec();
                if let Some(type_condition) = &fragment.type_condition {
                    inner_guards.push(type_condition.clone());
                }
                let mut copy = (**fragment).clone();
                copy.selection_set.selections = rename_output_under(
                    schema,
                    type_filter,
                    fragment.type_condition.as_ref().or(position_type),
                    &inner_guards,
                    level,
                    merged,
                    name,
                    path,
                    new_key,
                    &fragment.selection_set.selections,
                );
                renamed_selections.push(Selection::InlineFragment(Node::new(copy)));
            }
            selection => renamed_selections.push(selection.clone()),
        }
    }
    renamed_selections
}

/// Does an input rewrite's filter admit *some* object type the position can hold, so that the
/// router may rename there? This is how a renamer is read forwards. A position nothing is known
/// about is met by any filter.
pub(super) fn type_filter_meets(
    schema: &ValidFederationSchema,
    type_filter: &[Name],
    guards: &[Name],
) -> bool {
    let Some(filter_types) = admitted_types(schema, type_filter) else {
        return true;
    };
    let Some(guard_types) = admitted_types(schema, guards) else {
        return true;
    };
    guard_types
        .iter()
        .any(|type_name| filter_types.contains(type_name))
}

#[cfg(test)]
mod tests {
    use apollo_compiler::name;
    use apollo_compiler::schema::Schema;

    use super::*;

    const SCHEMA: &str = r#"
        type Query { feed: [Item!]! }
        interface Item { id: ID! }
        interface Media implements Item { id: ID! }
        type Book implements Item { id: ID! }
        type Film implements Item & Media { id: ID!, minutes: Int! }
        union Printed = Book
    "#;

    fn schema() -> ValidFederationSchema {
        let schema = Schema::parse_and_validate(SCHEMA, "schema.graphql").unwrap();
        ValidFederationSchema::new(schema).unwrap()
    }

    /// A path element's type condition names the concrete types the data there is narrowed to;
    /// the fragment guarding a fetched selection may be written on anything above them. The two
    /// meet when the fragment reaches those types -- asking it the other way round admits only a
    /// fragment on the exact same object type, which is what once made the checker report
    /// type-conditioned plans as fetching nothing.
    #[test]
    fn a_path_condition_is_admitted_by_a_fragment_above_it() {
        let schema = schema();
        let at_film = vec![name!("Film")];
        for guard in [name!("Film"), name!("Media"), name!("Item")] {
            assert!(
                type_condition_admits(&schema, Some(&at_film), Some(&guard)),
                "`... on {guard}` should reach data narrowed to Film"
            );
        }
    }

    #[test]
    fn a_path_condition_is_not_admitted_by_a_fragment_beside_it() {
        let schema = schema();
        let at_film = vec![name!("Film")];
        for guard in [name!("Book"), name!("Printed")] {
            assert!(
                !type_condition_admits(&schema, Some(&at_film), Some(&guard)),
                "`... on {guard}` should not reach data narrowed to Film"
            );
        }
    }

    /// Several narrowed types meet a fragment that reaches any one of them.
    #[test]
    fn any_of_several_path_types_is_enough() {
        let schema = schema();
        let at_either = vec![name!("Book"), name!("Film")];
        assert!(type_condition_admits(
            &schema,
            Some(&at_either),
            Some(&name!("Media"))
        ));
        assert!(type_condition_admits(
            &schema,
            Some(&at_either),
            Some(&name!("Printed"))
        ));
    }

    /// An unconditioned path element, or an unguarded selection, constrains nothing. This is the
    /// case every plan takes without `--type-conditioned-fetching`, which is why the swapped
    /// comparison above stayed invisible for so long.
    #[test]
    fn an_absent_condition_admits_everything() {
        let schema = schema();
        assert!(type_condition_admits(&schema, None, Some(&name!("Book"))));
        assert!(type_condition_admits(&schema, Some(&[name!("Film")]), None));
        assert!(type_condition_admits(&schema, None, None));
    }
}

#[cfg(test)]
mod cost_tests {
    use apollo_compiler::ExecutableDocument;
    use apollo_compiler::name;
    use apollo_compiler::schema::Schema;

    use super::*;

    thread_local! {
        /// Lists of a type's possible types [`possible_types`] built on this thread.
        pub(super) static TYPE_LISTS_BUILT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        /// Reproduced copies [`DistinctCopy`] compared whole on this thread.
        pub(super) static COPIES_COMPARED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    const DEEP: &str = r#"
        type Query { a: A }
        type A { a: A, b(x: [Int]): Int }
    "#;

    fn deep_schema() -> ValidFederationSchema {
        ValidFederationSchema::new(Schema::parse_and_validate(DEEP, "schema.graphql").unwrap())
            .unwrap()
    }

    fn first(schema: &ValidFederationSchema, operation: &str) -> Selection {
        ExecutableDocument::parse_and_validate(schema.schema(), operation, "op.graphql")
            .unwrap()
            .operations
            .get(None)
            .unwrap()
            .selection_set
            .selections[0]
            .clone()
    }

    /// A hasher counting the bytes written to it.
    #[derive(Default)]
    struct Counting(usize);

    impl std::hash::Hasher for Counting {
        fn finish(&self) -> u64 {
            self.0 as u64
        }

        fn write(&mut self, bytes: &[u8]) {
            self.0 += bytes.len();
        }
    }

    fn written(hashed: &impl std::hash::Hash) -> usize {
        let mut hasher = Counting::default();
        hashed.hash(&mut hasher);
        hasher.0
    }

    /// What it protects: keeping each distinct copy once costs a hash per copy that reads the
    /// copy's head alone, so the work does not grow with what the copy holds. A control of changed
    /// behaviour: hashing the selection whole writes more the deeper it is.
    #[test]
    fn a_distinct_copy_is_hashed_by_its_head_whatever_it_holds() {
        let schema = deep_schema();
        let shallow = first(&schema, "{ a { b(x: [1]) } }");
        let deep = first(
            &schema,
            "{ a { a { a { a { a { a { b(x: [1, 2, 3, 4]) } } } } } } }",
        );
        assert_eq!(
            written(&DistinctCopy(shallow.clone())),
            written(&DistinctCopy(deep.clone()))
        );
        assert!(written(&deep) > written(&shallow));
    }

    /// What it protects: the set keeps exactly the copies a set of whole selections keeps, in the
    /// same order, among copies whose heads are alike and whose bodies differ.
    #[test]
    fn distinct_copies_are_kept_as_whole_selections_keep_them() {
        let schema = deep_schema();
        let copies: Vec<Selection> = [
            "{ a { b(x: [1]) } }",
            "{ a { b(x: [2]) } }",
            "{ a { b(x: [1]) } }",
            "{ a { a { b } } }",
            "{ a { b(x: [2]) } }",
        ]
        .iter()
        .map(|operation| first(&schema, operation))
        .collect();
        let whole: IndexSet<Selection> = copies.iter().cloned().collect();
        let by_head: IndexSet<DistinctCopy> = copies.iter().cloned().map(DistinctCopy).collect();
        assert_eq!(
            by_head.into_iter().map(|copy| copy.0).collect::<Vec<_>>(),
            whole.into_iter().collect::<Vec<_>>()
        );
    }

    const OWNERS: &str = r#"
        type Query { t: I! s: Item }
        interface I { u: U }
        interface Named { u: U }
        type A implements I & Named { u: U }
        type B implements I & Named { u: U }
        type C implements I { u: U }
        type U { id: ID }
        union Item = A | C
    "#;

    fn owners() -> ValidFederationSchema {
        ValidFederationSchema::new(Schema::parse_and_validate(OWNERS, "schema.graphql").unwrap())
            .unwrap()
    }

    // What it protects: mounting under a path condition through fragments on abstract types asks
    // the schema whether each fragment reaches each type the condition names, and builds no list
    // of the types a fragment reaches, however many fragments there are. A control of changed
    // behaviour: listing them for each fragment, as the walk did, builds one per fragment.
    #[test]
    fn mounting_through_fragments_on_an_interface_builds_no_type_list() {
        let schema = owners();
        let fragments = "... on I { u { id } } ".repeat(16);
        let available = ExecutableDocument::parse_and_validate(
            schema.schema(),
            format!("{{ t {{ {fragments} }} }}"),
            "op.graphql",
        )
        .unwrap()
        .operations
        .get(None)
        .unwrap()
        .selection_set
        .selections
        .clone();
        let path = [
            FetchDataPathElement::Key(name!("t"), Some(vec![name!("A"), name!("B")])),
            FetchDataPathElement::Key(name!("u"), None),
        ];
        let id = first(&schema, "{ t { u { id } } }");
        let Selection::Field(t) = &id else {
            unreachable!("`t` is a field")
        };
        let Selection::Field(u) = &field_selections(t)[0] else {
            unreachable!("`u` is a field")
        };
        let before = TYPE_LISTS_BUILT.with(|built| built.get());
        let mounted = selections_at(&schema, &available, None, &path, field_selections(u));
        assert_eq!(TYPE_LISTS_BUILT.with(|built| built.get()) - before, 0);
        assert!(!mounted.is_empty());
    }

    // What it protects: asked of the schema's own sets, whether a type reaches an object, and what a
    // path condition leaves inside a fragment, are what the list of the type's possible types says.
    // A control of preserved behaviour: the answers are compared with ones computed from the list,
    // over objects, interfaces, a union, a scalar and an undeclared name.
    #[test]
    fn type_membership_is_what_the_possible_types_list_says() {
        let schema = owners();
        let types = [
            name!("Query"),
            name!("I"),
            name!("Named"),
            name!("A"),
            name!("B"),
            name!("C"),
            name!("U"),
            name!("Item"),
            name!("ID"),
            name!("Missing"),
        ];
        for type_name in &types {
            let listed = possible_types(&schema, type_name);
            for object_name in &types {
                assert_eq!(
                    type_includes_object(&schema, type_name, object_name),
                    listed.contains(object_name),
                    "{type_name} reaching {object_name}"
                );
            }
        }
        let conditions = [
            vec![name!("A")],
            vec![name!("A"), name!("B")],
            vec![name!("B"), name!("C"), name!("Missing")],
            vec![],
        ];
        for pending in &conditions {
            for fragment_type in types.iter().map(Some).chain([None]) {
                let expected = match fragment_type {
                    None => Some(pending.clone()),
                    Some(fragment_type) => {
                        let reached = possible_types(&schema, fragment_type);
                        if reached.iter().all(|ty| pending.contains(ty)) {
                            None
                        } else {
                            Some(
                                pending
                                    .iter()
                                    .filter(|ty| reached.contains(ty))
                                    .cloned()
                                    .collect(),
                            )
                        }
                    }
                };
                assert_eq!(
                    pending_inside(&schema, Some(pending), fragment_type),
                    expected,
                    "{pending:?} inside {fragment_type:?}"
                );
            }
        }
    }

    const CALLS: &str = r#"
        type Query { t(i: Int): T }
        type T { id: ID name: String }
    "#;

    /// The copies of `t` that mounting `name` at `t` reproduces from a buffer of the fetches
    /// `operations`, each parsed apart, and the whole comparisons keeping each once cost.
    fn mounted_at_t(operations: &[String]) -> (usize, u64) {
        let schema = ValidFederationSchema::new(
            Schema::parse_and_validate(CALLS, "schema.graphql").unwrap(),
        )
        .unwrap();
        let available: Vec<Selection> = operations
            .iter()
            .flat_map(|operation| {
                ExecutableDocument::parse_and_validate(schema.schema(), operation, "op.graphql")
                    .unwrap()
                    .operations
                    .get(None)
                    .unwrap()
                    .selection_set
                    .selections
                    .clone()
            })
            .collect();
        let path = [FetchDataPathElement::Key(name!("t"), None)];
        let name = first(&schema, "{ t { name } }");
        let Selection::Field(t) = &name else {
            unreachable!("`t` is a field")
        };
        let before = COPIES_COMPARED.with(|compared| compared.get());
        let mounted = selections_at(&schema, &available, None, &path, field_selections(t));
        (
            mounted.len(),
            COPIES_COMPARED.with(|compared| compared.get()) - before,
        )
    }

    // What it protects: copies of one field that differ in their arguments or their directives,
    // as fetches of one field with different arguments, or under different conditions, leave
    // them, hash apart, so keeping each once compares few of them whole with another, and only
    // where the hash table's short tags collide. A control of changed behaviour: hashing a copy by
    // its name and the sizes of what it holds, as before, gives them one hash, and keeping
    // thirty-two compares each with all before it, 496 times.
    #[test]
    fn copies_differing_in_their_arguments_or_directives_are_not_compared() {
        let by_argument: Vec<String> = (0..32)
            .map(|index| format!("{{ t(i: {index}) {{ id }} }}"))
            .collect();
        let (kept, compared) = mounted_at_t(&by_argument);
        assert_eq!(kept, 32);
        assert!(compared < 32, "{compared} comparisons");
        let by_condition: Vec<String> = (0..32)
            .map(|index| {
                format!("query($v{index}: Boolean!) {{ t @include(if: $v{index}) {{ id }} }}")
            })
            .collect();
        let (kept, compared) = mounted_at_t(&by_condition);
        assert_eq!(kept, 32);
        assert!(compared < 32, "{compared} comparisons");
    }
}
