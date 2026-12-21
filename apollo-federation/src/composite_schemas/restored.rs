//! Validation of what extraction restores from join v0.6 metadata: the `@require` arguments and
//! `@internal` elements removed before merging, and the `@is` maps of lookup arguments.
//!
//! Extraction builds a source schema's public input and enum types from the merged types, which
//! keep only the input fields and enum values that every defining subgraph has, and are `@oneOf` if
//! any subgraph marks them so. A default value or a selection map that is valid in its own source
//! schema can therefore be invalid once restored. Public default values get the same check from
//! the validation of the merged schema.

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::InputObjectType;

use super::cross_schema::MapOutputs;
use super::internal::NormalizedSourceSchema;
use super::validation::fields_of;
use crate::error::CompositionError;
use crate::error::FederationError;
use crate::error::HasLocations;
use crate::error::Locations;
use crate::error::SingleFederationError;
use crate::internal_error;
use crate::link::federation_spec_definition::FEDERATION_FIELD_ARGUMENT_NAME;
use crate::link::federation_spec_definition::FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC;
use crate::schema::field_selection_map;
use crate::schema::field_selection_map::validate::InputSchema;
use crate::schema::field_selection_map::validate::const_value_coercible;
use crate::schema::field_selection_map::validate::validate;
use crate::subgraph::typestate::Subgraph;
use crate::subgraph::typestate::Validated;

pub(crate) fn validate_restored_elements(
    merged: &Schema,
    subgraphs: &[Subgraph<Validated>],
    errors: &mut Vec<CompositionError>,
) -> Result<(), FederationError> {
    let outputs = MapOutputs::new(subgraphs);
    for subgraph in subgraphs {
        let Some(source_schema) = subgraph.source_schema() else {
            continue;
        };
        let internal = source_schema
            .removed
            .internal_definitions
            .clone()
            .unwrap_or_default();
        // Extraction restores internal input types from their own definitions, even when another
        // subgraph has a public input type of the same name.
        let restored_inputs: Vec<&Node<ast::InputObjectTypeDefinition>> = internal
            .definitions
            .iter()
            .filter_map(|definition| match definition {
                ast::Definition::InputObjectTypeDefinition(input) => Some(input),
                _ => None,
            })
            .collect();
        let input = RestoredInputs::new(merged, &restored_inputs);
        validate_default_values(subgraph, source_schema, &restored_inputs, &input, errors);
        for map in restored_maps(subgraph, source_schema, &internal) {
            validate_map(&map, subgraph, &outputs, &input, errors)?;
        }
    }
    Ok(())
}

/// The merged schema's input types, with the internal input types extraction restores for one
/// graph from their own definitions taking the place of any merged type of the same name.
struct RestoredInputs<'a> {
    merged: &'a Schema,
    restored: IndexMap<Name, ExtendedType>,
}

impl<'a> RestoredInputs<'a> {
    fn new(merged: &'a Schema, restored_inputs: &[&Node<ast::InputObjectTypeDefinition>]) -> Self {
        let restored = restored_inputs
            .iter()
            .map(|input| {
                let restored = InputObjectType {
                    description: None,
                    name: input.name.clone(),
                    directives: input.directives.iter().cloned().collect(),
                    fields: input
                        .fields
                        .iter()
                        .map(|field| (field.name.clone(), Node::new((**field).clone())))
                        .collect(),
                };
                (
                    input.name.clone(),
                    ExtendedType::InputObject(Node::new(restored)),
                )
            })
            .collect();
        Self { merged, restored }
    }
}

impl InputSchema for RestoredInputs<'_> {
    fn input_type(&self, name: &Name) -> Option<&ExtendedType> {
        self.restored
            .get(name)
            .or_else(|| self.merged.types.get(name))
    }
}

fn validate_default_values(
    subgraph: &Subgraph<Validated>,
    source_schema: &NormalizedSourceSchema,
    restored_inputs: &[&Node<ast::InputObjectTypeDefinition>],
    input: &dyn InputSchema,
    errors: &mut Vec<CompositionError>,
) {
    let message = |definition: &ast::InputValueDefinition, coordinate: String| {
        let default = definition.default_value.as_ref()?;
        if const_value_coercible(input, default, &definition.ty) {
            return None;
        }
        Some(format!(
            "The default value {} of \"{coordinate}\" in subgraph \"{}\" is not valid for type \
             \"{}\" as merged across subgraphs.",
            default.serialize().no_indent(),
            subgraph.name,
            definition.ty.inner_named_type(),
        ))
    };
    for ((type_name, field_name), arguments) in &source_schema.removed.require_arguments {
        for argument in arguments {
            let coordinate = format!("{type_name}.{field_name}({}:)", argument.name);
            if let Some(message) = message(argument, coordinate) {
                errors.push(CompositionError::ArgumentDefaultMismatch {
                    message,
                    locations: argument.locations(subgraph),
                });
            }
        }
    }
    for input_type in restored_inputs {
        for field in &input_type.fields {
            let coordinate = format!("{}.{}", input_type.name, field.name);
            if let Some(message) = message(field, coordinate) {
                // Internal definitions are recorded as reprinted SDL, without source locations.
                errors.push(CompositionError::InputFieldDefaultMismatch {
                    message,
                    locations: Locations::new(),
                });
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MapKind {
    Is,
    Require,
}

/// A selection map extraction restores on an argument.
struct RestoredMap<'a> {
    kind: MapKind,
    /// The output type the map selects from.
    root: &'a Name,
    coordinate: String,
    argument: &'a Node<ast::InputValueDefinition>,
    directive: &'a Node<ast::Directive>,
    locations: Locations,
}

/// The `@is` maps of public lookups, the `@require` maps removed from public fields, and both on
/// internal fields.
fn restored_maps<'a>(
    subgraph: &'a Subgraph<Validated>,
    source_schema: &'a NormalizedSourceSchema,
    internal: &'a ast::Document,
) -> Vec<RestoredMap<'a>> {
    let names = &source_schema.names;
    let mut maps = Vec::new();
    for (type_name, ty) in &subgraph.validated_schema().schema().types {
        for field in fields_of(ty).into_iter().flat_map(|fields| fields.values()) {
            for argument in &field.arguments {
                if let Some(directive) = argument.directives.get(&names.is) {
                    maps.push(RestoredMap {
                        kind: MapKind::Is,
                        root: field.ty.inner_named_type(),
                        coordinate: format!("{type_name}.{}({}:)", field.name, argument.name),
                        argument,
                        directive,
                        locations: argument.locations(subgraph),
                    });
                }
            }
        }
    }
    for ((type_name, field_name), arguments) in &source_schema.removed.require_arguments {
        for argument in arguments {
            if let Some(directive) = argument.directives.get(&names.require) {
                maps.push(RestoredMap {
                    kind: MapKind::Require,
                    root: type_name,
                    coordinate: format!("{type_name}.{field_name}({}:)", argument.name),
                    argument,
                    directive,
                    locations: argument.locations(subgraph),
                });
            }
        }
    }
    for definition in &internal.definitions {
        let (type_name, fields) = match definition {
            ast::Definition::ObjectTypeDefinition(object) => (&object.name, &object.fields),
            ast::Definition::ObjectTypeExtension(object) => (&object.name, &object.fields),
            _ => continue,
        };
        for field in fields {
            maps.extend(internal_field_maps(type_name, field));
        }
    }
    maps
}

/// The maps of an internal field, whose directives are recorded under their specification names.
fn internal_field_maps<'a>(
    type_name: &'a Name,
    field: &'a Node<ast::FieldDefinition>,
) -> impl Iterator<Item = RestoredMap<'a>> {
    field.arguments.iter().flat_map(move |argument| {
        [
            (MapKind::Is, FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC),
            (MapKind::Require, FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC),
        ]
        .into_iter()
        .filter_map(move |(kind, name)| {
            let directive = argument.directives.get(&name)?;
            Some(RestoredMap {
                kind,
                root: match kind {
                    MapKind::Is => field.ty.inner_named_type(),
                    MapKind::Require => type_name,
                },
                coordinate: format!("{type_name}.{}({}:)", field.name, argument.name),
                argument,
                directive,
                locations: Locations::new(),
            })
        })
    })
}

fn validate_map(
    map: &RestoredMap<'_>,
    subgraph: &Subgraph<Validated>,
    outputs: &MapOutputs<'_>,
    input: &dyn InputSchema,
    errors: &mut Vec<CompositionError>,
) -> Result<(), FederationError> {
    // Maps were validated against each source schema before merging.
    let selection = map
        .directive
        .specified_argument_by_name(&FEDERATION_FIELD_ARGUMENT_NAME)
        .and_then(|value| value.as_str())
        .and_then(|text| field_selection_map::parse(text).ok())
        .ok_or_else(|| internal_error!("invalid selection map on \"{}\"", map.coordinate))?;
    let (label, validation_errors) = match map.kind {
        MapKind::Is => (
            "is",
            validate(&selection, &outputs.is(), map.root, input, &map.argument.ty),
        ),
        MapKind::Require => (
            "require",
            validate(
                &selection,
                &outputs.require(&subgraph.name),
                map.root,
                input,
                &map.argument.ty,
            ),
        ),
    };
    for error in validation_errors {
        let message = format!(
            "The @{label} directive on \"{}\" has a field selection map \"{selection}\" that is \
             invalid for the input types as merged across subgraphs: {}.",
            map.coordinate, error.message
        );
        errors.push(CompositionError::SubgraphError {
            subgraph: subgraph.name.clone(),
            error: match map.kind {
                MapKind::Is => SingleFederationError::IsInvalidFields { message },
                MapKind::Require => SingleFederationError::RequireInvalidFields { message },
            },
            locations: map.locations.clone(),
        });
    }
    Ok(())
}
