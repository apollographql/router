//! Whether a fetch selects only what its subgraph resolves.
//!
//! Port of `fetchesSelectResolvableBool` in `Apollo/Implementations/QueryPlanChecker.lean`, deciding
//! `FetchesSelectResolvable`. A subgraph resolves every field it declares except one it marks
//! `@external`, which it resolves only where a `@provides` window open at that position grants it.
//! The model's `docs/federation.md` says what the two directives mean and how a window opens.
//!
//! The judgement is per runtime type. A field spelled on an interface is a field of every member
//! the position can hold, one member can mark it `@external` where another does not, and a window
//! conditioned on one member grants nothing to the others. So the walk carries runtime types, each
//! with the window open on it, and reads an inline fragment only at the types it applies to. Types
//! reached with the same window are pooled into one descent; a type reached with two windows is two
//! states, so no type is credited with another's window.
//!
//! The walk reads the fetch's operation from its root in the subgraph's own schema, `_entities`
//! included, so a window opened above an entity fetch's position is not open in it: the subgraph
//! reaches the entity through `_entities`, not through the field that declared the window.
//!
//! A field the subgraph has overridden under the plan's labels is read as `@external` with no
//! `@provides`, as `Supergraph.settleOverrides` leaves it ([`super::overrides`]).
//!
//! `ExternalMetadata::provided_fields` is no substitute for the windows, being one set for the whole
//! subgraph; a window is followed down the fetch's operation as the walk descends.

use std::cell::RefCell;

use apollo_compiler::Name;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable::FieldSet;
use apollo_compiler::executable::Selection;
use apollo_compiler::schema::ExtendedType;

use super::ComparisonError;
use super::representation::SchemaTypeLookup;
use super::subgraph::Subgraph;
use crate::schema::ValidFederationSchema;
use crate::utils::field_selections;

/// One selection of a `@provides` window: a field-set selection with its arguments left out, since
/// they do not bear on whether a field can be resolved. Without them windows can be compared, so
/// the walk can pool the runtime types it reaches with the same window.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ProvidesSelection {
    Field(Name, ProvidesWindow),
    InlineFragment(Option<Name>, ProvidesWindow),
}

/// What a `@provides` field set grants: field names under type conditions, with the window below
/// each. Two windows open at one position grant what either does, so they are appended.
type ProvidesWindow = Vec<ProvidesSelection>;

/// A runtime type with the window open on it.
type ResolutionState = (Name, ProvidesWindow);

/// The window a parsed `@provides` field set opens.
fn window_of(selections: &[Selection]) -> ProvidesWindow {
    selections
        .iter()
        .filter_map(|selection| match selection {
            Selection::Field(field) => Some(ProvidesSelection::Field(
                field.name.clone(),
                window_of(field_selections(field)),
            )),
            Selection::InlineFragment(fragment) => Some(ProvidesSelection::InlineFragment(
                fragment.type_condition.clone(),
                window_of(&fragment.selection_set.selections),
            )),
            // A field set has no fragment spreads.
            Selection::FragmentSpread(_) => None,
        })
        .collect()
}

/// Spec `DoesFragmentTypeApply` at a known runtime object type.
fn does_fragment_type_apply(
    type_lookup: &SchemaTypeLookup<'_>,
    object_type: &Name,
    type_condition: Option<&Name>,
) -> bool {
    type_condition
        .is_none_or(|condition| type_lookup.possible_types(condition).contains(object_type))
}

/// One level of a window at a runtime type: each field it names there, with the window below that
/// occurrence.
fn fields_at<'w>(
    type_lookup: &SchemaTypeLookup<'_>,
    object_type: &Name,
    window: &'w ProvidesWindow,
    out: &mut Vec<(&'w Name, &'w ProvidesWindow)>,
) {
    for selection in window {
        match selection {
            ProvidesSelection::Field(name, below) => out.push((name, below)),
            ProvidesSelection::InlineFragment(type_condition, selections) => {
                if does_fragment_type_apply(type_lookup, object_type, type_condition.as_ref()) {
                    fields_at(type_lookup, object_type, selections, out);
                }
            }
        }
    }
}

/// A window's grant of a field at a runtime type: `None` if the window does not name the field
/// there, and otherwise the windows below the field's occurrences there, together.
fn grant(
    type_lookup: &SchemaTypeLookup<'_>,
    object_type: &Name,
    field_name: &Name,
    window: &ProvidesWindow,
) -> Option<ProvidesWindow> {
    let mut fields = Vec::new();
    fields_at(type_lookup, object_type, window, &mut fields);
    let mut occurrences = fields
        .into_iter()
        .filter(|(name, _)| *name == field_name)
        .peekable();
    occurrences.peek()?;
    Some(
        occurrences
            .flat_map(|(_, below)| below.iter().cloned())
            .collect(),
    )
}

/// The named type a field of an object type returns, in the subgraph's schema.
fn field_type(
    schema: &ValidFederationSchema,
    object_type: &Name,
    field_name: &Name,
) -> Option<Name> {
    match schema.schema().types.get(object_type)? {
        ExtendedType::Object(ty) => Some(ty.fields.get(field_name)?.ty.inner_named_type().clone()),
        _ => None,
    }
}

struct Walk<'a> {
    subgraph: Subgraph<'a>,
    schema: &'a ValidFederationSchema,
    /// The subgraph's possible types, looked up once per fetch.
    type_lookup: SchemaTypeLookup<'a>,
    /// The window each field's own `@provides` opens below it, read once per fetch.
    provided: RefCell<IndexMap<(Name, Name), ProvidesWindow>>,
    /// The fields the subgraph has overridden under the plan's labels.
    overridden: Option<&'a IndexSet<(Name, Name)>>,
    /// Whether `__typename` at an `@interfaceObject` stand-in is unresolvable, as the planner spec
    /// has it ([`crate::correctness::CheckerOptions::check_interface_object_typename_fetch`]).
    interface_object_typename: bool,
}

impl Walk<'_> {
    /// Whether the subgraph has overridden a field of an object type under the plan's labels.
    fn is_overridden(&self, object_type: &Name, field_name: &Name) -> bool {
        self.overridden.is_some_and(|overridden| {
            overridden.contains(&(object_type.clone(), field_name.clone()))
        })
    }

    /// The window open below a field selected at a runtime type: what the window open at the field
    /// grants below it, and what the field's own `@provides` opens.
    fn window_below(
        &self,
        object_type: &Name,
        field_name: &Name,
        window: &ProvidesWindow,
    ) -> Result<ProvidesWindow, ComparisonError> {
        let mut below =
            grant(&self.type_lookup, object_type, field_name, window).unwrap_or_default();
        below.extend(self.provided_below(object_type, field_name)?);
        Ok(below)
    }

    /// The window a field's own `@provides` opens below it, empty without one.
    fn provided_below(
        &self,
        object_type: &Name,
        field_name: &Name,
    ) -> Result<ProvidesWindow, ComparisonError> {
        let key = (object_type.clone(), field_name.clone());
        if let Some(window) = self.provided.borrow().get(&key) {
            return Ok(window.clone());
        }
        let mut below = ProvidesWindow::new();
        if !self.is_overridden(object_type, field_name)
            && let Some(fields) = self.subgraph.provides(object_type, field_name)?
            && let Some(child_type) = field_type(self.schema, object_type, field_name)
        {
            let parsed = FieldSet::parse_and_validate(
                self.schema.schema(),
                child_type,
                &fields,
                "provides.graphql",
            )
            .map_err(|e| {
                ComparisonError::new(format!(
                    "@provides on {object_type}.{field_name} is not a valid field set:\n{e}"
                ))
            })?;
            below = window_of(&parsed.selection_set.selections);
        }
        self.provided.borrow_mut().insert(key, below.clone());
        Ok(below)
    }

    /// Whether a selection set, read at every state of a pool, selects only what the subgraph
    /// resolves: `None` if it does, or why the first field it does not is unresolvable. `Err` is a
    /// malformed `@provides`.
    fn selections_resolvable(
        &self,
        states: &[ResolutionState],
        selections: &[Selection],
    ) -> Result<Option<String>, ComparisonError> {
        for selection in selections {
            let unresolvable = match selection {
                Selection::Field(field) => {
                    if self.interface_object_typename
                        && field.name == "__typename"
                        && let Some((object_type, _)) = states.iter().find(|(object_type, _)| {
                            self.schema.subgraph_metadata().is_some_and(|metadata| {
                                metadata.is_interface_object_type(object_type)
                            })
                        })
                    {
                        return Ok(Some(format!(
                            "`__typename` at `{object_type}`, an `@interfaceObject` the subgraph \
                             answers with the interface's name"
                        )));
                    }
                    // Introspection is the router's and the subgraph's alike, never external.
                    if !field.name.starts_with("__") {
                        for (object_type, window) in states {
                            let overridden = self.is_overridden(object_type, &field.name);
                            if (overridden || self.subgraph.is_external(object_type, &field.name))
                                && grant(&self.type_lookup, object_type, &field.name, window)
                                    .is_none()
                            {
                                let reason = if overridden {
                                    "overridden there under the plan's labels"
                                } else {
                                    "`@external` there"
                                };
                                return Ok(Some(format!(
                                    "`{object_type}.{}` is {reason}, \
                                     and no `@provides` window open at it grants it",
                                    field.name
                                )));
                            }
                        }
                    }
                    let mut below: IndexSet<ResolutionState> = IndexSet::default();
                    for (object_type, window) in states {
                        let Some(child_type) = field_type(self.schema, object_type, &field.name)
                        else {
                            continue;
                        };
                        let child_window = self.window_below(object_type, &field.name, window)?;
                        for runtime_type in self.type_lookup.possible_types(&child_type).iter() {
                            below.insert((runtime_type.clone(), child_window.clone()));
                        }
                    }
                    let below: Vec<ResolutionState> = below.into_iter().collect();
                    self.selections_resolvable(&below, field_selections(field))?
                }
                Selection::InlineFragment(fragment) => {
                    let admitted = fragment
                        .type_condition
                        .as_ref()
                        .map(|condition| self.type_lookup.possible_types(condition));
                    let applying: Vec<ResolutionState> = states
                        .iter()
                        .filter(|(object_type, _)| {
                            admitted
                                .as_ref()
                                .is_none_or(|admitted| admitted.contains(object_type))
                        })
                        .cloned()
                        .collect();
                    self.selections_resolvable(&applying, &fragment.selection_set.selections)?
                }
                // Spreads are inlined before a fetch's operation is read.
                Selection::FragmentSpread(_) => None,
            };
            if unresolvable.is_some() {
                return Ok(unresolvable);
            }
        }
        Ok(None)
    }
}

/// Whether a fetch's operation, its spreads inlined, selects only what its subgraph resolves, read
/// from `root_type` in the subgraph's schema with no window open there. `overridden` is what the
/// subgraph has overridden under the plan's labels, and `interface_object_typename` whether
/// `__typename` at an `@interfaceObject` stand-in is unresolvable.
pub(super) fn check_fetch_selects_resolvable(
    subgraph_name: &str,
    subgraph_schema: &ValidFederationSchema,
    overridden: Option<&IndexSet<(Name, Name)>>,
    interface_object_typename: bool,
    root_type: &Name,
    selections: &[Selection],
) -> Result<(), ComparisonError> {
    let walk = Walk {
        subgraph: Subgraph::new(subgraph_schema)?,
        schema: subgraph_schema,
        type_lookup: SchemaTypeLookup::new(subgraph_schema),
        provided: RefCell::default(),
        overridden,
        interface_object_typename,
    };
    match walk.selections_resolvable(&[(root_type.clone(), ProvidesWindow::new())], selections)? {
        None => Ok(()),
        Some(reason) => Err(ComparisonError::new(format!(
            "fetch to {subgraph_name} selects what the subgraph does not resolve: {reason}"
        ))),
    }
}
