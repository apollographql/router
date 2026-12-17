//! Semantic validation of a parsed `FieldSelectionMap` (Appendix A, "Validation").
//!
//! A selection map relates two sides that may live in different schemas: the *output* side (the
//! type fields are selected from — for `@is` the lookup's return type, for `@require` the type
//! declaring the field) and the *input* side (the argument's type, from the source schema that
//! declares the argument). The output side may span several source schemas (`IS_INVALID_FIELDS`
//! and `REQUIRE_INVALID_FIELDS` validate against a union of subgraphs) while the input side always
//! comes from the declaring source schema, so both are parameters.

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast;
use apollo_compiler::collections::HashSet;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::FieldDefinition;

use super::Path;
use super::SelectedListValue;
use super::SelectedObjectField;
use super::SelectedObjectValue;
use super::SelectedValue;
use super::SelectedValueEntry;

/// The output side of a selection map: where selected fields are looked up. It may span several
/// schemas (e.g. every source schema other than the one declaring a `@require`).
pub(crate) trait OutputSchema {
    /// Every definition of `type_name.field_name` that is selectable, each with the schema
    /// defining it (used to coerce literal arguments) and that schema's name for `@require`, if
    /// any. Several schemas can define the same field, and all of them merge into one, so arguments
    /// are checked against each definition.
    fn fields(
        &self,
        type_name: &Name,
        field_name: &Name,
    ) -> Vec<(&Node<FieldDefinition>, &Schema, Option<&Name>)>;
    /// Whether `type_name` is an object, interface or union type.
    fn is_composite(&self, type_name: &Name) -> bool;
    /// Whether `type_name` is a scalar or enum type.
    fn is_leaf(&self, type_name: &Name) -> bool;
    /// The possible object types of a composite type.
    fn possible_types(&self, type_name: &Name) -> IndexSet<Name>;
}

/// A single schema as the output side.
#[cfg(test)]
pub(crate) struct SingleSchemaOutput<'a>(pub(crate) &'a Schema);

#[cfg(test)]
impl OutputSchema for SingleSchemaOutput<'_> {
    fn fields(
        &self,
        type_name: &Name,
        field_name: &Name,
    ) -> Vec<(&Node<FieldDefinition>, &Schema, Option<&Name>)> {
        field_in_schema(self.0, type_name, field_name)
            .map(|f| (f, self.0, None))
            .into_iter()
            .collect()
    }

    fn is_composite(&self, type_name: &Name) -> bool {
        is_composite_in_schema(self.0, type_name)
    }

    fn is_leaf(&self, type_name: &Name) -> bool {
        is_leaf_in_schema(self.0, type_name)
    }

    fn possible_types(&self, type_name: &Name) -> IndexSet<Name> {
        possible_types(self.0, type_name)
    }
}

pub(crate) fn field_in_schema<'s>(
    schema: &'s Schema,
    type_name: &Name,
    field_name: &Name,
) -> Option<&'s Node<FieldDefinition>> {
    match schema.types.get(type_name)? {
        ExtendedType::Object(object) => object.fields.get(field_name),
        ExtendedType::Interface(interface) => interface.fields.get(field_name),
        _ => None,
    }
}

pub(crate) fn is_composite_in_schema(schema: &Schema, type_name: &Name) -> bool {
    matches!(
        schema.types.get(type_name),
        Some(ExtendedType::Object(_) | ExtendedType::Interface(_) | ExtendedType::Union(_))
    )
}

pub(crate) fn is_leaf_in_schema(schema: &Schema, type_name: &Name) -> bool {
    matches!(
        schema.types.get(type_name),
        Some(ExtendedType::Scalar(_) | ExtendedType::Enum(_))
    )
}

/// A validation failure, with a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldSelectionMapValidationError {
    pub(crate) message: String,
}

/// The possible object types of a composite type: itself for an object, its implementations for
/// an interface, its members for a union.
pub(crate) fn possible_types(schema: &Schema, type_name: &Name) -> IndexSet<Name> {
    match schema.types.get(type_name) {
        Some(ExtendedType::Object(_)) => IndexSet::from_iter([type_name.clone()]),
        Some(ExtendedType::Interface(_)) => schema
            .types
            .iter()
            .filter_map(|(name, ty)| match ty {
                ExtendedType::Object(object)
                    if object.implements_interfaces.contains(type_name) =>
                {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect(),
        Some(ExtendedType::Union(union_)) => {
            union_.members.iter().map(|m| Name::clone(m)).collect()
        }
        _ => IndexSet::default(),
    }
}

/// How the nullability of a selected field must relate to the input type it fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Nullability {
    /// A requirement may be nullable or not, whatever the field's nullability.
    Relaxed,
    /// A lookup argument stands for a key field. Several keys often make each key field nullable
    /// while a lookup requires its argument, so a nullable field may fill a non-null argument. A
    /// nullable argument for a non-null key field would hide that the key always has a value.
    Key,
}

struct Validator<'a> {
    output: &'a dyn OutputSchema,
    input: &'a Schema,
    nullability: Nullability,
    errors: Vec<FieldSelectionMapValidationError>,
}

/// Validate `value` against an output root type and the expected input (argument) type.
pub(crate) fn validate(
    value: &SelectedValue,
    output: &dyn OutputSchema,
    output_root: &Name,
    input: &Schema,
    expected: &ast::Type,
    nullability: Nullability,
) -> Vec<FieldSelectionMapValidationError> {
    let mut validator = Validator {
        output,
        input,
        nullability,
        errors: Vec::new(),
    };
    validator.value(value, output_root, expected);
    validator.errors
}

/// Whether the map supplies any field argument, anywhere (`IS_FIELDS_HAS_ARGUMENTS`).
pub(crate) fn has_arguments(value: &SelectedValue) -> bool {
    fn path_has_arguments(path: &Path) -> bool {
        path.segments.iter().any(|s| !s.arguments.is_empty())
    }
    fn object_has_arguments(object: &SelectedObjectValue) -> bool {
        object.fields.iter().any(|field| match field {
            SelectedObjectField::Labeled(_, value) => has_arguments(value),
            SelectedObjectField::Shorthand(_, arguments) => !arguments.is_empty(),
        })
    }
    fn list_has_arguments(list: &SelectedListValue) -> bool {
        match list {
            SelectedListValue::Value(value) => has_arguments(value),
            SelectedListValue::List(list) => list_has_arguments(list),
        }
    }
    value.alternatives.iter().any(|entry| match entry {
        SelectedValueEntry::Path(path) => path_has_arguments(path),
        SelectedValueEntry::PathObject(path, object) => {
            path_has_arguments(path) || object_has_arguments(object)
        }
        SelectedValueEntry::PathList(path, list) => {
            path_has_arguments(path) || list_has_arguments(list)
        }
        SelectedValueEntry::Object(object) => object_has_arguments(object),
    })
}

impl Validator<'_> {
    /// Identical definitions of a field in several subgraphs produce identical messages, which
    /// are reported once.
    fn error(&mut self, message: impl Into<String>) {
        let message = message.into();
        if self.errors.iter().any(|error| error.message == message) {
            return;
        }
        self.errors
            .push(FieldSelectionMapValidationError { message });
    }

    fn value(&mut self, value: &SelectedValue, output_type: &Name, expected: &ast::Type) {
        for entry in &value.alternatives {
            self.entry(entry, output_type, expected);
        }
    }

    fn entry(&mut self, entry: &SelectedValueEntry, output_type: &Name, expected: &ast::Type) {
        match entry {
            SelectedValueEntry::Path(path) => {
                let Some(selected) = self.path(path, output_type) else {
                    return;
                };
                if !self.output.is_leaf(selected.inner_named_type()) {
                    self.error(format!(
                        "path \"{path}\" must end at a scalar or enum field, but selects a value \
                         of type \"{selected}\""
                    ));
                    return;
                }
                if !self.matches(&selected, expected) {
                    let rule = match self.nullability {
                        Nullability::Relaxed => "",
                        Nullability::Key => {
                            " (a lookup argument must have the type of its key field, and may \
                             only be non-null where the field is nullable)"
                        }
                    };
                    self.error(format!(
                        "path \"{path}\" selects a value of type \"{selected}\", which does not \
                         match the expected type \"{expected}\"{rule}"
                    ));
                }
            }
            SelectedValueEntry::PathObject(path, object) => {
                let Some(selected) = self.path(path, output_type) else {
                    return;
                };
                if selected.is_list() {
                    self.error(format!(
                        "path \"{path}\" selects a list; use \"{path}[...]\" to select from its \
                         elements"
                    ));
                    return;
                }
                let named = selected.inner_named_type().clone();
                if !self.output.is_composite(&named) {
                    self.error(format!(
                        "path \"{path}\" selects the leaf type \"{named}\", which has no fields \
                         to select"
                    ));
                    return;
                }
                self.object(object, &named, expected);
            }
            SelectedValueEntry::PathList(path, list) => {
                let Some(selected) = self.path(path, output_type) else {
                    return;
                };
                if !selected.is_list() {
                    self.error(format!(
                        "path \"{path}\" is followed by a list selection but selects the \
                         non-list type \"{selected}\""
                    ));
                    return;
                }
                self.list(list, &selected, expected);
            }
            SelectedValueEntry::Object(object) => self.object(object, output_type, expected),
        }
    }

    /// Resolve a path from `output_type`, returning the (wrapped) type of its last segment. Type
    /// conditions narrow the type they apply to.
    fn path(&mut self, path: &Path, output_type: &Name) -> Option<ast::Type> {
        let mut current = output_type.clone();
        if let Some(type_condition) = &path.type_condition {
            current = self.narrow(&current, type_condition)?;
        }
        let last = path.segments.len().saturating_sub(1);
        let mut selected = None;
        for (i, segment) in path.segments.iter().enumerate() {
            let definitions = self.output.fields(&current, &segment.field);
            let Some((field, _, _)) = definitions.first().copied() else {
                self.error(format!(
                    "field \"{}\" is not defined on type \"{current}\"",
                    segment.field
                ));
                return None;
            };
            for &(definition, field_schema, require) in &definitions {
                self.arguments(
                    field_schema,
                    require,
                    &current,
                    definition,
                    &segment.arguments,
                );
            }
            // The schema declaring the argument resolves what it defines itself, so its own
            // definition gives the type.
            let local = definitions
                .iter()
                .find(|(_, field_schema, _)| std::ptr::eq(*field_schema, self.input));
            let ty = match local {
                Some((definition, _, _)) => definition.ty.clone(),
                None => definitions
                    .iter()
                    .skip(1)
                    .fold(field.ty.clone(), |merged, (definition, _, _)| {
                        least_restrictive(&merged, &definition.ty)
                    }),
            };
            let mut named = ty.inner_named_type().clone();
            if let Some(type_condition) = &segment.type_condition {
                named = self.narrow(&named, type_condition)?;
            }
            if i < last {
                if ty.is_list() {
                    self.error(format!(
                        "field \"{current}.{}\" is a list; a path cannot traverse a list without \
                         a list selection (\"{}[...]\")",
                        segment.field, segment.field
                    ));
                    return None;
                }
                if !self.output.is_composite(&named) {
                    self.error(format!(
                        "field \"{current}.{}\" has the leaf type \"{named}\" and cannot be \
                         followed by further path segments",
                        segment.field
                    ));
                    return None;
                }
                current = named;
            } else {
                selected = Some(ty);
            }
        }
        selected
    }

    fn narrow(&mut self, parent: &Name, type_condition: &Name) -> Option<Name> {
        if !self.output.is_composite(type_condition) {
            self.error(format!(
                "type condition \"{type_condition}\" does not name a composite type"
            ));
            return None;
        }
        let parent_types = self.output.possible_types(parent);
        let condition_types = self.output.possible_types(type_condition);
        if parent_types.intersection(&condition_types).next().is_none() {
            self.error(format!(
                "type condition \"{type_condition}\" can never apply to type \"{parent}\""
            ));
            return None;
        }
        Some(type_condition.clone())
    }

    fn arguments(
        &mut self,
        field_schema: &Schema,
        require: Option<&Name>,
        parent: &Name,
        field: &FieldDefinition,
        arguments: &[Node<ast::Argument>],
    ) {
        let mut seen = HashSet::default();
        for argument in arguments {
            if !seen.insert(argument.name.clone()) {
                self.error(format!(
                    "argument \"{}\" is supplied more than once to \"{parent}.{}\"",
                    argument.name, field.name
                ));
                continue;
            }
            let Some(definition) = field.arguments.iter().find(|a| a.name == argument.name) else {
                self.error(format!(
                    "argument \"{}\" is not defined on \"{parent}.{}\"",
                    argument.name, field.name
                ));
                continue;
            };
            if !const_value_coercible(field_schema, &argument.value, &definition.ty) {
                self.error(format!(
                    "value {} is not coercible to the type \"{}\" of argument \"{parent}.{}({}:)\"",
                    argument.value, definition.ty, field.name, argument.name
                ));
            }
        }
        for definition in &field.arguments {
            if definition.ty.is_non_null()
                && definition.default_value.is_none()
                && !require.is_some_and(|require| definition.directives.has(require))
                && !seen.contains(&definition.name)
            {
                self.error(format!(
                    "required argument \"{parent}.{}({}:)\" is not supplied",
                    field.name, definition.name
                ));
            }
        }
    }

    fn object(&mut self, object: &SelectedObjectValue, output_type: &Name, expected: &ast::Type) {
        if expected.is_list() {
            self.error(format!(
                "a selected object value cannot produce the list type \"{expected}\""
            ));
            return;
        }
        let input_type_name = expected.inner_named_type();
        let Some(ExtendedType::InputObject(input_object)) = self.input.types.get(input_type_name)
        else {
            self.error(format!(
                "a selected object value requires an input object type, but the expected type is \
                 \"{expected}\""
            ));
            return;
        };
        let is_one_of = input_object.directives.has("oneOf");
        let mut seen = HashSet::default();
        for field in &object.fields {
            let name = field.name();
            if !seen.insert(name.clone()) {
                self.error(format!(
                    "field \"{name}\" is selected more than once in a selected object value"
                ));
                continue;
            }
            let Some(input_field) = input_object.fields.get(name) else {
                self.error(format!(
                    "field \"{name}\" is not defined on input type \"{input_type_name}\""
                ));
                continue;
            };
            // GraphQL makes every field of a `@oneOf` input nullable, but the field an alternative
            // selects is always given a value.
            let input_field_type = if is_one_of {
                input_field.ty.as_ref().clone().non_null()
            } else {
                input_field.ty.as_ref().clone()
            };
            match field {
                SelectedObjectField::Labeled(_, value) => {
                    self.value(value, output_type, &input_field_type)
                }
                SelectedObjectField::Shorthand(name, arguments) => {
                    let path = Path {
                        type_condition: None,
                        segments: vec![super::PathSegment {
                            field: name.clone(),
                            arguments: arguments.clone(),
                            type_condition: None,
                        }],
                    };
                    self.entry(
                        &SelectedValueEntry::Path(path),
                        output_type,
                        &input_field_type,
                    );
                }
            }
        }
        if is_one_of {
            if object.fields.len() != 1 {
                self.error(format!(
                    "a selected object value for the @oneOf input type \"{input_type_name}\" must \
                     select exactly one field"
                ));
            }
        } else {
            for (name, input_field) in &input_object.fields {
                if input_field.ty.is_non_null()
                    && input_field.default_value.is_none()
                    && !seen.contains(name)
                {
                    self.error(format!(
                        "required input field \"{input_type_name}.{name}\" is not selected"
                    ));
                }
            }
        }
    }

    fn list(&mut self, list: &SelectedListValue, selected: &ast::Type, expected: &ast::Type) {
        let (ast::Type::List(output_item) | ast::Type::NonNullList(output_item)) = selected else {
            self.error(format!(
                "a list selection requires a list, but the selected type is \"{selected}\""
            ));
            return;
        };
        let (ast::Type::List(expected_item) | ast::Type::NonNullList(expected_item)) = expected
        else {
            self.error(format!(
                "a list selection produces a list, but the expected type is \"{expected}\""
            ));
            return;
        };
        match list {
            SelectedListValue::List(inner) => self.list(inner, output_item, expected_item),
            SelectedListValue::Value(value) => {
                if output_item.is_list() {
                    self.error(format!(
                        "the selected list has nested list elements of type \"{output_item}\"; \
                         use a nested list selection (\"[[...]]\")"
                    ));
                    return;
                }
                let named = output_item.inner_named_type();
                if !self.output.is_composite(named) {
                    self.error(format!(
                        "a list selection requires a list of composite types, but the elements \
                         have type \"{named}\""
                    ));
                    return;
                }
                self.value(value, named, expected_item);
            }
        }
    }

    /// Whether a selected output value of type `output` can fill an input of type `expected`.
    /// The named types and list depths must be identical, without coercion, so that a key or a
    /// requirement has one type across source schemas.
    fn matches(&self, output: &ast::Type, expected: &ast::Type) -> bool {
        if self.nullability == Nullability::Key && output.is_non_null() && !expected.is_non_null() {
            return false;
        }
        match (output, expected) {
            (
                ast::Type::List(o) | ast::Type::NonNullList(o),
                ast::Type::List(e) | ast::Type::NonNullList(e),
            ) => self.matches(o, e),
            (
                ast::Type::Named(o) | ast::Type::NonNullNamed(o),
                ast::Type::Named(e) | ast::Type::NonNullNamed(e),
            ) => o == e,
            _ => false,
        }
    }
}

/// Composition merges an output field into the type that is nullable wherever any of its
/// definitions is, so a field defined in several source schemas is validated with that type.
/// Definitions that differ otherwise fail to merge, and the first one is kept.
fn least_restrictive(merged: &ast::Type, other: &ast::Type) -> ast::Type {
    let ty = match (merged, other) {
        (
            ast::Type::List(m) | ast::Type::NonNullList(m),
            ast::Type::List(o) | ast::Type::NonNullList(o),
        ) => least_restrictive(m, o).list(),
        _ => merged.clone().nullable(),
    };
    if merged.is_non_null() && other.is_non_null() {
        ty.non_null()
    } else {
        ty
    }
}

/// Whether a constant value literal coerces to `ty` in `schema` (GraphQL input coercion).
pub(crate) fn const_value_coercible(schema: &Schema, value: &ast::Value, ty: &ast::Type) -> bool {
    if let ast::Value::Null = value {
        return !ty.is_non_null();
    }
    match ty {
        ast::Type::List(item) | ast::Type::NonNullList(item) => match value {
            ast::Value::List(items) => items
                .iter()
                .all(|item_value| const_value_coercible(schema, item_value, item)),
            // A single value coerces to a list of one.
            other => const_value_coercible(schema, other, item),
        },
        ast::Type::Named(name) | ast::Type::NonNullNamed(name) => {
            match (schema.types.get(name), value) {
                (Some(ExtendedType::Enum(enum_)), ast::Value::Enum(value)) => {
                    enum_.values.contains_key(value)
                }
                (Some(ExtendedType::InputObject(input)), ast::Value::Object(fields)) => {
                    let mut names = IndexSet::default();
                    if !fields
                        .iter()
                        .all(|(field_name, _)| names.insert(field_name))
                    {
                        return false;
                    }
                    // `@oneOf`: exactly one field, and it is not null.
                    if input.directives.has("oneOf")
                        && !matches!(&fields[..], [(_, value)] if !matches!(**value, ast::Value::Null))
                    {
                        return false;
                    }
                    fields.iter().all(|(field_name, field_value)| {
                        input
                            .fields
                            .get(field_name)
                            .is_some_and(|f| const_value_coercible(schema, field_value, &f.ty))
                    }) && input.fields.iter().all(|(field_name, field)| {
                        !field.ty.is_non_null()
                            || field.default_value.is_some()
                            || fields.iter().any(|(n, _)| n == field_name)
                    })
                }
                (Some(ExtendedType::Scalar(_)), value) => match name.as_str() {
                    "Int" => matches!(value, ast::Value::Int(i) if i.try_to_i32().is_ok()),
                    // A float must be finite: a literal too large for `f64` does not coerce.
                    "Float" => match value {
                        ast::Value::Int(i) => i.try_to_f64().is_ok(),
                        ast::Value::Float(f) => f.try_to_f64().is_ok(),
                        _ => false,
                    },
                    "String" => matches!(value, ast::Value::String(_)),
                    "Boolean" => matches!(value, ast::Value::Boolean(_)),
                    "ID" => matches!(value, ast::Value::String(_) | ast::Value::Int(_)),
                    // Custom scalars accept any literal.
                    _ => true,
                },
                _ => false,
            }
        }
    }
}
