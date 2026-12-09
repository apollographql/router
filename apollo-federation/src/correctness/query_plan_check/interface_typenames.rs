//! An interface object's `__typename`, read as no runtime type.
//!
//! Port of `Apollo/Definitions/InterfaceObjectTypenames.lean` and of
//! `interfaceObjectTypenamesMetBool`. A subgraph that knows an interface only as an interface
//! object answers `__typename` with the interface's name. The router's filters on an implementation
//! skip that value: a client fragment when formatting, a path condition, a `requires` entry
//! choosing which objects send a representation. A filter on the interface admits it, and the merge
//! keeps any concrete value over it.
//!
//! The model walks the plan a second time with such a `__typename` read under a reserved response
//! name (`interfaceTypenameKey`), which only an entry typed at the interface reads back. The port
//! makes both readings in one walk: each fetch's contribution is mounted with that `__typename`
//! already under its reserved name, which is its provenance, so the buffer is the second walk's.
//! The contextual checks read every `__typename` as the object's type, as the first walk does
//! ([`read_interface_typenames`] with no interface). The checker's module docs say which check
//! reads which.

use apollo_compiler::ExecutableDocument;
use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::executable::Selection;

use super::ComparisonError;
use super::requires;
use crate::query_plan::FetchDataPathElement;
use crate::query_plan::FetchDataRewrite;
use crate::query_plan::QueryPlan;
use crate::query_plan::requires_selection;
use crate::schema::ValidFederationSchema;
use crate::schema::position::INTROSPECTION_TYPENAME_FIELD_NAME;
use crate::utils::field_selections;

/// What every reserved response name starts with (`interfaceTypenamePrefix`).
const INTERFACE_TYPENAME_PREFIX: &str = "__interfaceTypename_";

/// The response name an interface object's `__typename` is read under, for the interface
/// `interface_name` (`interfaceTypenameKey`).
fn interface_typename_key(interface_name: &Name) -> Name {
    Name::new(&format!("{INTERFACE_TYPENAME_PREFIX}{interface_name}"))
        .expect("a prefixed name is a name")
}

/// Whether a response name is one [`interface_typename_key`] reserves
/// (`isInterfaceTypenameKeyBool`).
fn is_interface_typename_key(name: &str) -> bool {
    name.starts_with(INTERFACE_TYPENAME_PREFIX)
}

/// A fetch's selections, read at `parent_type` in its subgraph, with each `__typename` selected at
/// an interface object of the subgraph, a type it marks `@interfaceObject` that the supergraph
/// makes an interface, read under [`interface_typename_key`] (`markInterfaceTypenames`). `None` if
/// there is none.
pub(super) fn mark_interface_typenames(
    supergraph_schema: &ValidFederationSchema,
    subgraph_schema: &ValidFederationSchema,
    parent_type: &Name,
    selections: &[Selection],
) -> Option<Vec<Selection>> {
    let metadata = subgraph_schema.subgraph_metadata()?;
    let is_marked_at = |type_name: &Name| {
        metadata.is_interface_object_type(type_name)
            && supergraph_schema
                .schema()
                .get_interface(type_name)
                .is_some()
    };
    map_selections(selections, parent_type, &mut |field, parent_type| {
        (field.name == INTROSPECTION_TYPENAME_FIELD_NAME && is_marked_at(parent_type))
            .then(|| Some(interface_typename_key(parent_type)))
    })
}

/// Selections with each `__typename` read under the reserved name of `interface_name` read as
/// `__typename`, as an entry typed at that interface reads it (`readInterfaceTypenames`): the
/// router sends such an entry for an object whose `__typename` is the interface's name. With no
/// interface, every one is read back, which is every `__typename` read as the object's type. `None`
/// if there is none.
pub(super) fn read_interface_typenames(
    interface_name: Option<&Name>,
    selections: &[Selection],
) -> Option<Vec<Selection>> {
    let key = interface_name.map(interface_typename_key);
    map_selections(
        selections,
        &INTROSPECTION_TYPENAME_FIELD_NAME,
        &mut |field, _| {
            let alias = field.alias.as_ref()?;
            let read_back = match &key {
                Some(key) => alias == key,
                None => is_interface_typename_key(alias),
            };
            (field.name == INTROSPECTION_TYPENAME_FIELD_NAME && read_back).then_some(None)
        },
    )
}

/// `selections` with the alias of each field `realias` answers for (`Some(alias)`) replaced, read
/// at `parent_type`, which a field's and a fragment's own types replace below them. `None` if
/// nothing changed, so a buffer with no such field is shared, not copied.
fn map_selections(
    selections: &[Selection],
    parent_type: &Name,
    realias: &mut impl FnMut(&apollo_compiler::executable::Field, &Name) -> Option<Option<Name>>,
) -> Option<Vec<Selection>> {
    let mut changed: Option<Vec<Selection>> = None;
    for (index, selection) in selections.iter().enumerate() {
        let replaced = match selection {
            Selection::Field(field) => {
                if let Some(alias) = realias(field, parent_type) {
                    let mut copy = (**field).clone();
                    copy.alias = alias;
                    Some(Selection::Field(Node::new(copy)))
                } else {
                    map_selections(
                        field_selections(field),
                        field.ty().inner_named_type(),
                        realias,
                    )
                    .map(|below| {
                        let mut copy = (**field).clone();
                        if let Some(selection_set) = &mut copy.selection_set {
                            selection_set.selections = below;
                        }
                        Selection::Field(Node::new(copy))
                    })
                }
            }
            Selection::InlineFragment(fragment) => {
                let parent_type = fragment.type_condition.as_ref().unwrap_or(parent_type);
                map_selections(&fragment.selection_set.selections, parent_type, realias).map(
                    |below| {
                        let mut copy = (**fragment).clone();
                        copy.selection_set.selections = below;
                        Selection::InlineFragment(Node::new(copy))
                    },
                )
            }
            // Spreads are inlined before a fetch's selections join the buffer.
            Selection::FragmentSpread(_) => None,
        };
        match (replaced, &mut changed) {
            (Some(replaced), Some(changed)) => changed.push(replaced),
            (Some(replaced), None) => {
                let mut copy = selections[..index].to_vec();
                copy.push(replaced);
                changed = Some(copy);
            }
            (None, Some(changed)) => changed.push(selection.clone()),
            (None, None) => {}
        }
    }
    changed
}

/// The interface a `requires` entry is typed at, if any: one whose entry sends an object whose
/// `__typename` is that interface's name, as an interface object answers it
/// (`RequiresSelection.interfaceType?`).
pub(super) fn entry_interface<'n>(
    schema: &ValidFederationSchema,
    require_type: &'n Name,
) -> Option<&'n Name> {
    schema
        .schema()
        .get_interface(require_type)
        .is_some()
        .then_some(require_type)
}

/// Neither the client operation nor the plan names a reserved response name where reading the plan
/// sees it: no response name of the operation or of a fetch's operation, no key a fetch requires,
/// and none an output rewrite names (`InterfaceTypenameKeysUnused`). So reading an interface
/// object's `__typename` under its key changes nothing else: no rewrite renames it back, and
/// nothing else reads it.
pub(super) fn check_interface_typename_keys_unused(
    operation_doc: &ExecutableDocument,
    plan: &QueryPlan,
) -> Result<(), ComparisonError> {
    let reserved = |name: &str, place: &dyn Fn() -> String| {
        if is_interface_typename_key(name) {
            Err(ComparisonError::new(format!(
                "{} names `{name}`, a response name reserved for an interface object's \
                 `__typename`",
                place()
            )))
        } else {
            Ok(())
        }
    };
    response_names(operation_doc, &mut |name| {
        reserved(name, &|| "the operation".to_string())
    })?;
    for (_, fetch) in super::returned::fetches_at(plan) {
        let place = || format!("fetch to {}", fetch.subgraph_name);
        if let Ok(document) = fetch.operation_document.as_parsed() {
            response_names(document, &mut |name| reserved(name, &place))?;
        }
        requires_keys(requires(fetch), &mut |name| reserved(name, &place))?;
        for rewrite in &fetch.output_rewrites {
            let (path, renamed_to) = match rewrite.as_ref() {
                FetchDataRewrite::ValueSetter(setter) => (&setter.path, None),
                FetchDataRewrite::KeyRenamer(renamer) => {
                    (&renamer.path, Some(&renamer.rename_key_to))
                }
            };
            for element in path {
                if let FetchDataPathElement::Key(name, _) = element {
                    reserved(name, &place)?;
                }
            }
            if let Some(name) = renamed_to {
                reserved(name, &place)?;
            }
        }
    }
    Ok(())
}

/// Every response name of a document's operations and fragments, at any depth (`responseNames`).
fn response_names(
    document: &ExecutableDocument,
    visit: &mut impl FnMut(&str) -> Result<(), ComparisonError>,
) -> Result<(), ComparisonError> {
    fn walk(
        selections: &[Selection],
        visit: &mut impl FnMut(&str) -> Result<(), ComparisonError>,
    ) -> Result<(), ComparisonError> {
        for selection in selections {
            match selection {
                Selection::Field(field) => {
                    visit(field.response_name())?;
                    walk(field_selections(field), visit)?;
                }
                Selection::InlineFragment(fragment) => {
                    walk(&fragment.selection_set.selections, visit)?
                }
                Selection::FragmentSpread(_) => {}
            }
        }
        Ok(())
    }
    for operation in document.operations.iter() {
        walk(&operation.selection_set.selections, visit)?;
    }
    for fragment in document.fragments.values() {
        walk(&fragment.selection_set.selections, visit)?;
    }
    Ok(())
}

/// Every key a `requires` set reads, at any depth: a field's alias, or its name where it has none
/// (`requiresKeys`).
fn requires_keys(
    requires: &[requires_selection::Selection],
    visit: &mut impl FnMut(&str) -> Result<(), ComparisonError>,
) -> Result<(), ComparisonError> {
    for selection in requires {
        match selection {
            requires_selection::Selection::Field(field) => {
                visit(field.alias.as_ref().unwrap_or(&field.name))?;
                requires_keys(&field.selections, visit)?;
            }
            requires_selection::Selection::InlineFragment(fragment) => {
                requires_keys(&fragment.selections, visit)?
            }
        }
    }
    Ok(())
}
