//! No two fields written under one response key of one object.
//!
//! Rust only. Completeness is inclusion: every path the client selects is fetched. Nothing in it
//! asks that no other field lands under the same key at the same object, and the router overwrites
//! a scalar on merge, so a plan whose fetches write `x: artwork` and `x: title` at one section hands
//! the client whichever ran last. In the model only a premise rules this out: the plan read as an
//! operation is valid (`QueryPlanWellFormed`). The checker cannot decide that premise in full, since
//! output rewrites bring keys the planner aliased apart back under one name (the module docs).
//!
//! This decides the name-and-arguments half of `FieldsInSetCanMerge` on the buffer of what the plan
//! fetched, which the walk builds after each fetch's output rewrites and with its contextual
//! arguments stripped: two selections of one response key that can land on one object select the
//! same field with the same arguments. Two can land on one object where their object types meet and
//! their `@skip`/`@include` conditions hold together, so writes in the two branches of one condition
//! never clash. `SameResponseShape` is left out: its known false positive involves disjoint entity
//! types, which never meet on one object. The returned types do not narrow the object types here.

use apollo_compiler::Name;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable::Field;
use apollo_compiler::executable::Selection;

use super::ComparisonError;
use super::representation::SchemaTypeLookup;
use crate::correctness::query_compare::conditions::BooleanCondition;
use crate::correctness::query_compare::conditions::canonical_boolean_condition;
use crate::correctness::query_compare::conditions::literals_for_directives;
use crate::utils::field_selections;

/// Selections read at one position, with the object types and the condition they are read under.
struct Group<'s> {
    selections: &'s [Selection],
    types: Vec<Name>,
    condition: BooleanCondition,
}

/// One selection of a response key, with the object types and the condition it applies under.
struct Occurrence<'s> {
    field: &'s Field,
    types: Vec<Name>,
    condition: BooleanCondition,
}

/// Whether two fields are one call: the same field with the same arguments.
fn same_call(left: &Field, right: &Field) -> bool {
    left.name == right.name
        && left.arguments.len() == right.arguments.len()
        && left
            .arguments
            .iter()
            .all(|argument| right.arguments.contains(argument))
}

fn display_call(field: &Field) -> String {
    if field.arguments.is_empty() {
        return field.name.to_string();
    }
    let arguments: Vec<String> = field
        .arguments
        .iter()
        .map(|argument| format!("{}: {}", argument.name, argument.value))
        .collect();
    format!("{}({})", field.name, arguments.join(", "))
}

/// Every field selected at a position by response key, through its inline fragments, each with
/// the object types and the condition it applies under. A selection no object type or no
/// configuration reaches is left out.
fn collect<'s>(
    lookup: &SchemaTypeLookup<'_>,
    selections: &'s [Selection],
    types: &[Name],
    condition: &BooleanCondition,
    out: &mut IndexMap<Name, Vec<Occurrence<'s>>>,
) {
    for selection in selections {
        match selection {
            Selection::Field(field) => {
                let Some(condition) = guarded(condition, &field.directives) else {
                    continue;
                };
                // An equal write under the same condition is one write at more object types: the
                // same field under `... on A` and `... on B` would otherwise be descended into
                // once per type, which doubles with every level that repeats it.
                let occurrences = out.entry(field.response_name().clone()).or_default();
                if let Some(equal) = occurrences.iter_mut().find(|occurrence| {
                    occurrence.condition == condition
                        && (std::ptr::eq(occurrence.field, &**field)
                            || occurrence.field == &**field)
                }) {
                    for ty in types {
                        if !equal.types.contains(ty) {
                            equal.types.push(ty.clone());
                        }
                    }
                    continue;
                }
                occurrences.push(Occurrence {
                    field,
                    types: types.to_vec(),
                    condition,
                });
            }
            Selection::InlineFragment(fragment) => {
                let Some(condition) = guarded(condition, &fragment.directives) else {
                    continue;
                };
                let types: Vec<Name> = match &fragment.type_condition {
                    None => types.to_vec(),
                    Some(type_condition) => {
                        let admitted = lookup.possible_types(type_condition);
                        types
                            .iter()
                            .filter(|ty| admitted.contains(ty))
                            .cloned()
                            .collect()
                    }
                };
                if !types.is_empty() {
                    collect(
                        lookup,
                        &fragment.selection_set.selections,
                        &types,
                        &condition,
                        out,
                    );
                }
            }
            // Spreads are inlined before a fetch's selections join the buffer.
            Selection::FragmentSpread(_) => {}
        }
    }
}

/// `condition` and the `@skip`/`@include` in `directives`, together; `None` where they never hold.
fn guarded(
    condition: &BooleanCondition,
    directives: &apollo_compiler::ast::DirectiveList,
) -> Option<BooleanCondition> {
    let mut literals = condition.clone();
    literals.extend(literals_for_directives(directives)?);
    canonical_boolean_condition(&literals)
}

/// Whether two occurrences can land on one object in one configuration: the object type they
/// share, if they can.
fn meet<'o>(left: &'o Occurrence<'_>, right: &Occurrence<'_>) -> Option<&'o Name> {
    let mut together = left.condition.clone();
    together.extend(right.condition.iter().cloned());
    canonical_boolean_condition(&together)?;
    left.types.iter().find(|ty| right.types.contains(ty))
}

fn display_path(path: &[Name]) -> String {
    if path.is_empty() {
        "the query root".to_string()
    } else {
        format!(
            "`{}`",
            path.iter()
                .map(|key| key.as_str())
                .collect::<Vec<_>>()
                .join(".")
        )
    }
}

/// No two selections of one response key that can land on one object at this level, or below it,
/// select different fields or arguments. `path` is the response keys down to the level.
fn check_level(
    lookup: &SchemaTypeLookup<'_>,
    groups: &[Group<'_>],
    path: &mut Vec<Name>,
) -> Result<(), String> {
    let mut by_key: IndexMap<Name, Vec<Occurrence<'_>>> = IndexMap::default();
    for group in groups {
        collect(
            lookup,
            group.selections,
            &group.types,
            &group.condition,
            &mut by_key,
        );
    }
    for (key, occurrences) in &by_key {
        // Pairs are compared only where some two calls differ, which is rare.
        let first = occurrences[0].field;
        if occurrences
            .iter()
            .any(|occurrence| !same_call(first, occurrence.field))
        {
            for (index, left) in occurrences.iter().enumerate() {
                for right in &occurrences[index + 1..] {
                    if same_call(left.field, right.field) {
                        continue;
                    }
                    if let Some(object_type) = meet(left, right) {
                        return Err(format!(
                            "query plan writes `{}` and `{}` under one response key `{key}` at {} on \
                             `{object_type}`",
                            display_call(left.field),
                            display_call(right.field),
                            display_path(path),
                        ));
                    }
                }
            }
        }

        // Below the key, an object holds what every selection reaching its parent selects there.
        // Parent types reached by the same selections are read together.
        let parent_types: IndexSet<&Name> = occurrences
            .iter()
            .flat_map(|occurrence| occurrence.types.iter())
            .collect();
        let mut by_selections: IndexMap<Vec<usize>, Vec<Name>> = IndexMap::default();
        for parent_type in parent_types {
            let reaching: Vec<usize> = occurrences
                .iter()
                .enumerate()
                .filter(|(_, occurrence)| occurrence.types.contains(parent_type))
                .map(|(index, _)| index)
                .collect();
            by_selections
                .entry(reaching)
                .or_default()
                .push(parent_type.clone());
        }
        for (reaching, parent_types) in &by_selections {
            let children: Vec<Group<'_>> = reaching
                .iter()
                .map(|&index| &occurrences[index])
                .filter(|occurrence| !field_selections(occurrence.field).is_empty())
                .map(|occurrence| {
                    let mut types: Vec<Name> = Vec::new();
                    for parent_type in parent_types {
                        for ty in lookup
                            .field_result_types(parent_type, &occurrence.field.name)
                            .iter()
                        {
                            if !types.contains(ty) {
                                types.push(ty.clone());
                            }
                        }
                    }
                    Group {
                        selections: field_selections(occurrence.field),
                        types,
                        condition: occurrence.condition.clone(),
                    }
                })
                .collect();
            if children.is_empty() {
                continue;
            }
            path.push(key.clone());
            let checked = check_level(lookup, &children, path);
            path.pop();
            checked?;
        }
    }
    Ok(())
}

/// No two selections of what the plan fetched, `fetched`, mounted at `root_type`, write different
/// fields or arguments under one response key of one object.
pub(super) fn check_no_clobber(
    lookup: &SchemaTypeLookup<'_>,
    root_type: &Name,
    fetched: &[Selection],
) -> Result<(), ComparisonError> {
    let root = Group {
        selections: fetched,
        types: vec![root_type.clone()],
        condition: BooleanCondition::default(),
    };
    check_level(lookup, &[root], &mut Vec::new()).map_err(ComparisonError::new)
}
