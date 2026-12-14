//! Analysis of a `FieldSelectionMap` against one concrete root type.
//!
//! Used by `LOOKUP_KEY_MISSING_FOR_TYPE` ([`is_mappable`]) to check that a lookup argument maps to
//! fields of every possible type, and by composition ([`selections_for_type`]) to turn a lookup's
//! arguments into the _stable key_ it recalls the entity by.

use std::cell::Cell;
use std::cell::RefCell;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::schema::ExtendedType;

use super::Path;
use super::SelectedListValue;
use super::SelectedObjectField;
use super::SelectedObjectValue;
use super::SelectedValue;
use super::SelectedValueEntry;
use super::validate::field_in_schema;
use super::validate::possible_types;

/// Why a selection map cannot be mapped for a concrete type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unmappable {
    /// No top-level alternative's type condition admits the concrete type.
    NotAdmitted,
    /// An alternative that applies selects `type_name.field`, which is not defined.
    MissingField { type_name: Name, field: Name },
}

/// `IsArgumentMappable` (spec §4 "Lookup Key Missing For Type"): some top-level alternative of
/// `value` admits `concrete`, and every field it references, at every level, is defined for
/// `concrete` in `schema`.
#[cfg(test)]
pub(crate) fn is_mappable(value: &SelectedValue, schema: &Schema, concrete: &Name) -> bool {
    check_mappable(value, schema, concrete).is_ok()
}

/// [`is_mappable`], with the reason when it is not: the first undefined field of an applicable
/// alternative, or [`Unmappable::NotAdmitted`] when no alternative applies.
pub(crate) fn check_mappable(
    value: &SelectedValue,
    schema: &Schema,
    concrete: &Name,
) -> Result<(), Unmappable> {
    if !matches!(schema.types.get(concrete), Some(ExtendedType::Object(_))) {
        return Err(Unmappable::NotAdmitted);
    }
    Mappability {
        schema,
        concrete,
        every_alternative: false,
        referenced: RefCell::default(),
    }
    .value(value, concrete, true)
}

/// What a referenced field looks like, which restricts it as part of a _stable key_.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReferencedField {
    /// Whether the field declares arguments and is referenced without supplying them somewhere.
    /// A reference that supplies arguments is reported as such by `IS_FIELDS_HAS_ARGUMENTS`.
    pub(crate) declares_arguments: bool,
    /// Whether the unwrapped type of the field is an interface or a union.
    pub(crate) abstract_type: bool,
}

/// The fields, as `(type, field)` pairs, that every applicable alternative of `value` references
/// for the concrete root type `concrete`. Every alternative of a `@oneOf` input is a _stable key_
/// of its own, so none is skipped.
pub(crate) fn referenced_fields(
    value: &SelectedValue,
    schema: &Schema,
    concrete: &Name,
) -> IndexMap<(Name, Name), ReferencedField> {
    let mappability = Mappability {
        schema,
        concrete,
        every_alternative: true,
        referenced: RefCell::default(),
    };
    // Fields that are not defined are reported by `LOOKUP_KEY_MISSING_FOR_TYPE`.
    let _ = mappability.value(value, concrete, true);
    mappability.referenced.into_inner()
}

struct Mappability<'a> {
    schema: &'a Schema,
    concrete: &'a Name,
    /// Whether to walk every applicable root alternative instead of stopping at the first one
    /// that is defined.
    every_alternative: bool,
    /// The fields referenced so far.
    referenced: RefCell<IndexMap<(Name, Name), ReferencedField>>,
}

impl Mappability<'_> {
    /// At the root, type conditions select among alternatives, so one applicable, defined
    /// alternative is enough. Below a path the runtime type is unknown statically, so every
    /// alternative must be defined.
    fn value(&self, value: &SelectedValue, ty: &Name, at_root: bool) -> Result<(), Unmappable> {
        if !at_root {
            return value
                .alternatives
                .iter()
                .try_for_each(|entry| self.entry(entry, ty, false));
        }
        // Prefer reporting a missing field of an applicable alternative over "nothing applies".
        let mut error = Unmappable::NotAdmitted;
        let mut mapped = false;
        for entry in &value.alternatives {
            match self.entry(entry, ty, true) {
                Ok(()) if self.every_alternative => mapped = true,
                Ok(()) => return Ok(()),
                Err(missing @ Unmappable::MissingField { .. }) => {
                    if error == Unmappable::NotAdmitted {
                        error = missing;
                    }
                }
                Err(Unmappable::NotAdmitted) => {}
            }
        }
        if mapped { Ok(()) } else { Err(error) }
    }

    fn entry(
        &self,
        entry: &SelectedValueEntry,
        ty: &Name,
        at_root: bool,
    ) -> Result<(), Unmappable> {
        match entry {
            SelectedValueEntry::Path(path) => self.path(path, ty, at_root).map(|_| ()),
            SelectedValueEntry::PathObject(path, object) => {
                let selected = self.path(path, ty, at_root)?;
                self.object(object, &selected, false)
            }
            SelectedValueEntry::PathList(path, list) => {
                let selected = self.path(path, ty, at_root)?;
                self.list(list, &selected)
            }
            SelectedValueEntry::Object(object) => self.object(object, ty, at_root),
        }
    }

    /// The named type a path selects from `ty`. Fails if a field along it is not defined or a
    /// root type condition excludes the concrete type. A nested type condition switches to its
    /// type.
    fn path(&self, path: &Path, ty: &Name, at_root: bool) -> Result<Name, Unmappable> {
        let mut current = ty.clone();
        if let Some(type_condition) = &path.type_condition {
            if at_root {
                if !possible_types(self.schema, type_condition).contains(self.concrete) {
                    return Err(Unmappable::NotAdmitted);
                }
            } else {
                current = type_condition.clone();
            }
        }
        for segment in &path.segments {
            let field = self.field(&current, &segment.field, &segment.arguments)?;
            current = segment
                .type_condition
                .clone()
                .unwrap_or_else(|| field.ty.inner_named_type().clone());
        }
        Ok(current)
    }

    fn field(
        &self,
        type_name: &Name,
        field: &Name,
        supplied: &[Node<ast::Argument>],
    ) -> Result<&Node<apollo_compiler::schema::FieldDefinition>, Unmappable> {
        let definition = field_in_schema(self.schema, type_name, field).ok_or_else(|| {
            Unmappable::MissingField {
                type_name: type_name.clone(),
                field: field.clone(),
            }
        })?;
        let mut referenced = self.referenced.borrow_mut();
        let entry = referenced
            .entry((type_name.clone(), field.clone()))
            .or_default();
        entry.declares_arguments |= supplied.is_empty() && !definition.arguments.is_empty();
        entry.abstract_type = matches!(
            self.schema.types.get(definition.ty.inner_named_type()),
            Some(ExtendedType::Interface(_) | ExtendedType::Union(_))
        );
        Ok(definition)
    }

    fn object(
        &self,
        object: &SelectedObjectValue,
        ty: &Name,
        at_root: bool,
    ) -> Result<(), Unmappable> {
        object.fields.iter().try_for_each(|field| match field {
            SelectedObjectField::Shorthand(name, arguments) => {
                self.field(ty, name, arguments).map(|_| ())
            }
            SelectedObjectField::Labeled(_, value) => self.value(value, ty, at_root),
        })
    }

    fn list(&self, list: &SelectedListValue, ty: &Name) -> Result<(), Unmappable> {
        match list {
            SelectedListValue::Value(value) => self.value(value, ty, false),
            SelectedListValue::List(inner) => self.list(inner, ty),
        }
    }
}

/// Collects the fields a selection map reads for one concrete root type, as field-set text.
///
/// Every method returns one field set per way of reading the value, empty when the value does not
/// apply to the concrete type.
struct Collector<'a> {
    schema: &'a Schema,
    concrete: &'a Name,
    /// The most field sets any combination may produce.
    limit: usize,
    /// Set when a combination would exceed `limit`, which stops it from growing.
    exceeded: Cell<bool>,
}

impl Collector<'_> {
    fn admits(&self, type_condition: &Name) -> bool {
        possible_types(self.schema, type_condition).contains(self.concrete)
    }

    /// Each alternative is a distinct way to recall the entity, wherever it is. At the root, type
    /// conditions leave out the alternatives that do not apply to the concrete type. Below a path
    /// the runtime type is unknown statically, so a type condition is kept as a fragment.
    fn value(&self, value: &SelectedValue, at_root: bool) -> Vec<String> {
        value
            .alternatives
            .iter()
            .flat_map(|entry| self.entry(entry, at_root))
            .collect()
    }

    fn entry(&self, entry: &SelectedValueEntry, at_root: bool) -> Vec<String> {
        match entry {
            SelectedValueEntry::Path(path) => self.path(path, at_root, None).into_iter().collect(),
            SelectedValueEntry::PathObject(path, object) => self
                .object(object, false)
                .into_iter()
                .filter_map(|object| self.path(path, at_root, Some(object)))
                .collect(),
            SelectedValueEntry::PathList(path, list) => self
                .list(list)
                .into_iter()
                .filter_map(|list| self.path(path, at_root, Some(list)))
                .collect(),
            SelectedValueEntry::Object(object) => self.object(object, at_root),
        }
    }

    /// The fields of `path`, with `selection` selected under its last segment. `None` when a root
    /// type condition excludes the concrete type.
    fn path(&self, path: &Path, at_root: bool, selection: Option<String>) -> Option<String> {
        let mut text = selection;
        for segment in path.segments.iter().rev() {
            if let Some(type_condition) = &segment.type_condition {
                text = Some(inline_fragment(type_condition, text.as_deref()));
            }
            let field = segment.field.to_string();
            text = Some(match text {
                Some(selection) => format!("{field} {{ {selection} }}"),
                None => field,
            });
        }
        match &path.type_condition {
            Some(type_condition) if at_root => self.admits(type_condition).then_some(text?),
            Some(type_condition) => Some(inline_fragment(type_condition, text.as_deref())),
            None => text,
        }
    }

    /// The combinations of the ways each field of `object` can be read.
    fn object(&self, object: &SelectedObjectValue, at_root: bool) -> Vec<String> {
        object
            .fields
            .iter()
            .fold(vec![String::new()], |combinations, selected| {
                let options = match selected {
                    SelectedObjectField::Labeled(_, value) => self.value(value, at_root),
                    SelectedObjectField::Shorthand(name, _) => vec![name.to_string()],
                };
                cross_product(&combinations, &options, self.limit).unwrap_or_else(|| {
                    self.exceeded.set(true);
                    combinations
                })
            })
    }

    fn list(&self, list: &SelectedListValue) -> Vec<String> {
        match list {
            SelectedListValue::Value(value) => self.value(value, false),
            SelectedListValue::List(inner) => self.list(inner),
        }
    }
}

/// Every pairing of a field set of `left` with one of `right`, joined as one field set. `None`
/// when that is more than `limit` field sets.
pub(crate) fn cross_product(
    left: &[String],
    right: &[String],
    limit: usize,
) -> Option<Vec<String>> {
    if left.len().saturating_mul(right.len()) > limit {
        return None;
    }
    Some(
        left.iter()
            .flat_map(|fields| {
                right
                    .iter()
                    .map(move |option| format!("{fields} {option}").trim().to_string())
            })
            .collect(),
    )
}

fn inline_fragment(type_condition: &Name, selection: Option<&str>) -> String {
    format!(
        "... on {type_condition} {{ {} }}",
        selection.unwrap_or_default()
    )
}

/// The output fields `value` reads when the root object has the concrete type `concrete`, as
/// field-set text, one per way of reading it. Empty when no alternative applies. `None` when
/// there are more than `limit` ways.
///
/// Every alternative of a `@oneOf` input, at the top level, nested in an object or below a path,
/// is a distinct way to recall the entity (a distinct _stable key_), hence one field set each.
/// Alternatives in different fields combine.
pub(crate) fn selections_for_type(
    value: &SelectedValue,
    schema: &Schema,
    concrete: &Name,
    limit: usize,
) -> Option<Vec<String>> {
    let collector = Collector {
        schema,
        concrete,
        limit,
        exceeded: Cell::new(false),
    };
    let selections = collector.value(value, true);
    (!collector.exceeded.get() && selections.len() <= limit).then_some(selections)
}
