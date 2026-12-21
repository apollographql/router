//! Extraction of GraphQL Federation (composite schemas) subgraphs from a supergraph.
//!
//! Composition records source-schema metadata in join v0.6 (see
//! [`crate::composite_schemas::internal`] and the merger): `@join__field(lookup:, lookupArguments:,
//! requireArguments:)` and `@join__graph(sourceSchema:, internalDefinitions:)`. Extraction turns it
//! back into `@lookup`, `@is` and `@require` applications on the extracted subgraph, restores the
//! `@internal` elements, and leaves `_entities` out of source schemas.

use std::fmt::Display;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast;
use apollo_compiler::ast::FieldDefinition;
use apollo_compiler::ast::InputValueDefinition;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::InputObjectType;
use apollo_compiler::schema::ObjectType;
use itertools::Itertools;

use super::subgraph::FederationSubgraph;
use crate::bail;
use crate::composite_schemas::internal::ONE_OF_DIRECTIVE_NAME;
use crate::composite_schemas::validation::is_federation_root_field;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::link::federation_spec_definition::FEDERATION_FIELD_ARGUMENT_NAME;
use crate::link::federation_spec_definition::FEDERATION_FIELDS_ARGUMENT_NAME;
use crate::link::federation_spec_definition::FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_LOOKUP_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_PROVIDES_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FederationSpecDefinition;
use crate::link::join_spec_definition::FieldDirectiveArguments;
use crate::link::join_spec_definition::JoinArgument;
use crate::link::join_spec_definition::JoinSpecDefinition;
use crate::link::spec_definition::SpecDefinition;
use crate::schema::FederationSchema;
use crate::schema::field_selection_map;
use crate::schema::position::InputObjectTypeDefinitionPosition;
use crate::schema::position::ObjectFieldDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;

/// The graphs (by `join__Graph` value) that are GraphQL Federation source schemas, with their
/// internal definitions, if any, parsed and checked.
pub(super) type CompositeGraphs = IndexMap<Name, Option<ast::Document>>;

/// Find the graphs that `@join__graph(sourceSchema: true)` marks as source schemas.
pub(super) fn composite_graphs(
    supergraph_schema: &FederationSchema,
    join_spec_definition: &JoinSpecDefinition,
) -> Result<CompositeGraphs, FederationError> {
    let mut graphs = CompositeGraphs::default();
    if !join_spec_definition.supports_composite_schemas() {
        return Ok(graphs);
    }
    let graph_directive = join_spec_definition.graph_directive_definition(supergraph_schema)?;
    for (value_name, value) in join_spec_definition
        .graph_enum_definition(supergraph_schema)?
        .values
        .iter()
    {
        let Some(application) = value.directives.get(&graph_directive.name) else {
            continue;
        };
        let arguments = join_spec_definition.graph_directive_arguments(application)?;
        if arguments.source_schema {
            let internal_definitions = arguments
                .internal_definitions
                .map(|sdl| parse_internal_definitions(arguments.name, sdl))
                .transpose()?;
            graphs.insert(value_name.clone(), internal_definitions);
        } else if arguments.internal_definitions.is_some() {
            // Validation only allows `@internal` on lookups and the paths leading to them.
            return Err(SingleFederationError::InvalidFederationSupergraph {
                message: format!(
                    "@join__graph records internal definitions for subgraph \"{}\", but does \
                     not mark it as a source schema",
                    arguments.name
                ),
            }
            .into());
        }
    }
    Ok(graphs)
}

/// Check that a graph is marked as a source schema when its extracted subgraph applies `@lookup`
/// or `@require`, since only a source schema loses `_entities`. A marked graph may apply neither
/// when another subgraph overrides all its lookups, but then none of its keys is resolvable.
pub(super) fn check_source_schema_marker(
    subgraph: &FederationSubgraph,
    federation_spec_definition: &FederationSpecDefinition,
    is_marked: bool,
) -> Result<(), FederationError> {
    let is_source_schema =
        crate::composite_schemas::is_composite_schema(&subgraph.schema, federation_spec_definition);
    let message = match (is_marked, is_source_schema) {
        (false, true) => format!(
            "subgraph \"{}\" applies @lookup or @require, but @join__graph does not mark it as a source schema",
            subgraph.name
        ),
        (true, false) if has_resolvable_key(subgraph, federation_spec_definition)? => format!(
            "@join__graph marks subgraph \"{}\" as a source schema, but it has resolvable keys \
             and applies neither @lookup nor @require",
            subgraph.name
        ),
        _ => return Ok(()),
    };
    Err(SingleFederationError::InvalidFederationSupergraph { message }.into())
}

fn has_resolvable_key(
    subgraph: &FederationSubgraph,
    federation_spec_definition: &FederationSpecDefinition,
) -> Result<bool, FederationError> {
    let key = federation_spec_definition
        .key_directive_definition(&subgraph.schema)?
        .name
        .clone();
    for ty in subgraph.schema.schema().types.values() {
        for application in ty.directives().get_all(&key) {
            if federation_spec_definition
                .key_directive_arguments(application)?
                .resolvable
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn directive_name(
    federation_spec_definition: &FederationSpecDefinition,
    schema: &FederationSchema,
    name_in_spec: &Name,
) -> Result<Name, FederationError> {
    federation_spec_definition
        .directive_name_in_schema(schema, name_in_spec)
        .ok_or_else(|| {
            SingleFederationError::InvalidFederationSupergraph {
                message: format!("extracted subgraph does not define @{name_in_spec}"),
            }
            .into()
        })
}

fn invalid_join_field(message: String) -> FederationError {
    SingleFederationError::InvalidFederationSupergraph { message }.into()
}

/// The `@is` or `@require` application restoring the selection map of `argument`.
fn selection_map_directive(
    name: Name,
    selection: &str,
    argument: &str,
) -> Result<Node<ast::Directive>, FederationError> {
    if field_selection_map::parse(selection).is_err() {
        return Err(invalid_join_field(format!(
            "invalid selection \"{selection}\" for argument \"{argument}\" in @join__field"
        )));
    }
    Ok(Node::new(ast::Directive {
        name,
        arguments: vec![Node::new(ast::Argument {
            name: FEDERATION_FIELD_ARGUMENT_NAME,
            value: Node::new(ast::Value::String(selection.to_string())),
        })],
    }))
}

/// Apply a field's lookup metadata to the extracted field: `@lookup`, the lookup's arguments with
/// `@is` on the mapped ones, and the `@require` arguments the merged schema does not have.
pub(super) fn apply_field_metadata(
    subgraph_field: &mut FieldDefinition,
    application: &FieldDirectiveArguments,
    schema: &FederationSchema,
    federation_spec_definition: &FederationSpecDefinition,
) -> Result<(), FederationError> {
    if application.lookup {
        subgraph_field.directives.push(Node::new(ast::Directive {
            name: directive_name(
                federation_spec_definition,
                schema,
                &FEDERATION_LOOKUP_DIRECTIVE_NAME_IN_SPEC,
            )?,
            arguments: Vec::new(),
        }));
    }
    if !application.lookup_arguments.is_empty() {
        let is = directive_name(
            federation_spec_definition,
            schema,
            &FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC,
        )?;
        restore_lookup_arguments(subgraph_field, &application.lookup_arguments, &is, schema)?;
    }
    if !application.require_arguments.is_empty() {
        let require = directive_name(
            federation_spec_definition,
            schema,
            &FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC,
        )?;
        restore_require_arguments(
            subgraph_field,
            &application.require_arguments,
            &require,
            schema,
        )?;
    }
    if application.lookup_arguments.is_empty() && application.require_arguments.is_empty() {
        return Ok(());
    }
    let mut names = IndexSet::default();
    if let Some(duplicate) = subgraph_field
        .arguments
        .iter()
        .find(|argument| !names.insert(&argument.name))
    {
        return Err(invalid_join_field(format!(
            "duplicate argument \"{}\" on field \"{}\" in @join__field",
            duplicate.name, subgraph_field.name
        )));
    }
    Ok(())
}

fn restore_lookup_arguments(
    subgraph_field: &mut FieldDefinition,
    lookup_arguments: &[JoinArgument],
    is: &Name,
    schema: &FederationSchema,
) -> Result<(), FederationError> {
    // Rebuilt in the graph's order, as the merged field may lack some of them.
    let mut merged = std::mem::take(&mut subgraph_field.arguments);
    for recorded in lookup_arguments {
        let mut argument = recorded_argument(recorded, schema)?;
        // Merging may have changed the type of an argument every graph has, so only its
        // description and directives come from the merged field.
        if let Some(index) = merged.iter().position(|a| a.name == recorded.name) {
            let merged = merged.remove(index);
            let argument = argument.make_mut();
            argument.description = merged.description.clone();
            argument.directives = merged.directives.clone();
        }
        if let Some(selection) = recorded.selection {
            argument.make_mut().directives.push(selection_map_directive(
                is.clone(),
                selection,
                recorded.name,
            )?);
        }
        subgraph_field.arguments.push(argument);
    }
    subgraph_field.arguments.extend(merged);
    Ok(())
}

fn restore_require_arguments(
    subgraph_field: &mut FieldDefinition,
    require_arguments: &[JoinArgument],
    require: &Name,
    schema: &FederationSchema,
) -> Result<(), FederationError> {
    for recorded in require_arguments {
        let Some(selection) = recorded.selection else {
            return Err(invalid_join_field(format!(
                "@join__field(requireArguments:) has no selection for argument \"{}\"",
                recorded.name
            )));
        };
        let mut argument = recorded_argument(recorded, schema)?;
        argument.make_mut().directives.push(selection_map_directive(
            require.clone(),
            selection,
            recorded.name,
        )?);
        subgraph_field.arguments.push(argument);
    }
    Ok(())
}

/// The definition of an argument recorded in `@join__field`, without directives.
fn recorded_argument(
    recorded: &JoinArgument,
    schema: &FederationSchema,
) -> Result<Node<InputValueDefinition>, FederationError> {
    let invalid = |what: &str| {
        invalid_join_field(format!(
            "invalid {what} for argument \"{}\" in @join__field",
            recorded.name
        ))
    };
    let invalid_type = || invalid(&format!("type \"{}\"", recorded.type_));
    let ty = ast::Type::parse(recorded.type_, "type.graphql").map_err(|_| invalid_type())?;
    // The parser stops after the type, so anything following it is rejected here.
    let written: String = recorded.type_.split_whitespace().collect();
    if ty.to_string() != written {
        return Err(invalid_type());
    }
    let is_input_type = matches!(
        schema.schema().types.get(ty.inner_named_type()),
        Some(ExtendedType::Scalar(_) | ExtendedType::Enum(_) | ExtendedType::InputObject(_))
    );
    if !is_input_type {
        return Err(invalid_type());
    }
    // Reserved names parse as names but fail when the argument is inserted.
    let name = Name::new(recorded.name)
        .ok()
        .filter(|name| !name.starts_with("__"))
        .ok_or_else(|| invalid("name"))?;
    Ok(Node::new(InputValueDefinition {
        description: None,
        name,
        ty: Node::new(ty),
        default_value: recorded.default.cloned().map(Node::new),
        directives: Default::default(),
    }))
}

/// Rename the specification-named directives of an internal-definitions field to their names in
/// the extracted subgraph.
fn rename_directives(field: &FieldDefinition, renames: &[(Name, Name)]) -> Node<FieldDefinition> {
    let rename = |directives: &ast::DirectiveList| {
        ast::DirectiveList(
            directives
                .iter()
                .map(|d| match renames.iter().find(|(spec, _)| *spec == d.name) {
                    Some((_, in_schema)) => Node::new(ast::Directive {
                        name: in_schema.clone(),
                        arguments: d.arguments.clone(),
                    }),
                    None => d.clone(),
                })
                .collect(),
        )
    };
    Node::new(FieldDefinition {
        description: field.description.clone(),
        name: field.name.clone(),
        arguments: field
            .arguments
            .iter()
            .map(|argument| {
                Node::new(InputValueDefinition {
                    description: argument.description.clone(),
                    name: argument.name.clone(),
                    ty: argument.ty.clone(),
                    default_value: argument.default_value.clone(),
                    directives: rename(&argument.directives),
                })
            })
            .collect(),
        ty: field.ty.clone(),
        directives: rename(&field.directives),
    })
}

fn invalid_internal_definitions(subgraph_name: &str, details: impl Display) -> FederationError {
    SingleFederationError::InvalidFederationSupergraph {
        message: format!(
            "invalid @join__graph(internalDefinitions:) for subgraph \"{subgraph_name}\": {details}"
        ),
    }
    .into()
}

/// Report an error from adding an internal definition to the extracted subgraph, such as a
/// reference to a type it lacks, as an invalid supergraph rather than as an internal error.
fn invalid_internal_definition(subgraph_name: &str, error: FederationError) -> FederationError {
    let details = error
        .into_errors()
        .into_iter()
        .map(|error| match error {
            SingleFederationError::Internal { message } => message,
            error => error.to_string(),
        })
        .join("; ");
    invalid_internal_definitions(subgraph_name, details)
}

fn parse_internal_definitions(
    subgraph_name: &str,
    sdl: &str,
) -> Result<ast::Document, FederationError> {
    let document = ast::Document::parse(sdl, "internal.graphql")
        .map_err(|e| invalid_internal_definitions(subgraph_name, e.errors))?;
    check_internal_definitions(&document)
        .map_err(|details| invalid_internal_definitions(subgraph_name, details))?;
    Ok(document)
}

/// Composition records internal definitions with only `@lookup`, `@is`, `@require` and `@oneOf`,
/// so anything else is a corrupted supergraph. Checking up front reports it as such, instead of
/// as a failure to build or validate the extracted subgraph.
fn check_internal_definitions(document: &ast::Document) -> Result<(), String> {
    for definition in &document.definitions {
        let (type_name, directives, fields) = match definition {
            ast::Definition::ObjectTypeDefinition(object) => {
                (&object.name, &object.directives, &object.fields)
            }
            ast::Definition::ObjectTypeExtension(object) => {
                (&object.name, &object.directives, &object.fields)
            }
            ast::Definition::InputObjectTypeDefinition(input) => {
                check_name(&input.name)?;
                check_directives(
                    input.name.as_str(),
                    &input.directives,
                    &[ONE_OF_DIRECTIVE_NAME],
                )?;
                for field in &input.fields {
                    check_name(&field.name)?;
                    check_directives(
                        &format!("{}.{}", input.name, field.name),
                        &field.directives,
                        &[],
                    )?;
                }
                continue;
            }
            _ => continue,
        };
        check_name(type_name)?;
        check_directives(type_name.as_str(), directives, &[])?;
        for field in fields {
            check_name(&field.name)?;
            if is_federation_root_field(&field.name) {
                return Err(format!(
                    "field \"{type_name}.{}\" is reserved for federation",
                    field.name
                ));
            }
            let coordinate = format!("{type_name}.{}", field.name);
            check_directives(
                &coordinate,
                &field.directives,
                &[
                    FEDERATION_LOOKUP_DIRECTIVE_NAME_IN_SPEC,
                    FEDERATION_PROVIDES_DIRECTIVE_NAME_IN_SPEC,
                ],
            )?;
            for argument in &field.arguments {
                let coordinate = format!("{coordinate}({}:)", argument.name);
                check_directives(
                    &coordinate,
                    &argument.directives,
                    &[
                        FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC,
                        FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC,
                    ],
                )?;
            }
        }
    }
    Ok(())
}

fn check_name(name: &Name) -> Result<(), String> {
    if name.starts_with("__") {
        return Err(format!("name \"{name}\" is reserved"));
    }
    Ok(())
}

/// Only `allowed` directives may appear on `coordinate`. `@is` and `@require` take a selection
/// map, `@provides` a field set, the others no arguments.
fn check_directives(
    coordinate: &str,
    directives: &ast::DirectiveList,
    allowed: &[Name],
) -> Result<(), String> {
    for directive in directives.iter() {
        let takes_selection = directive.name == FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC
            || directive.name == FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC;
        if !allowed.contains(&directive.name) {
            return Err(format!(
                "directive @{} on \"{coordinate}\" is not allowed",
                directive.name
            ));
        }
        // The field set is checked when the extracted subgraph is validated.
        if directive.name == FEDERATION_PROVIDES_DIRECTIVE_NAME_IN_SPEC {
            if !matches!(
                directive.arguments.as_slice(),
                [argument] if argument.name == FEDERATION_FIELDS_ARGUMENT_NAME
                    && argument.value.as_str().is_some()
            ) {
                return Err(format!(
                    "@provides on \"{coordinate}\" has no \"fields\" string argument"
                ));
            }
            continue;
        }
        if !takes_selection {
            if !directive.arguments.is_empty() {
                return Err(format!(
                    "directive @{} on \"{coordinate}\" takes no arguments",
                    directive.name
                ));
            }
            continue;
        }
        let selection = match directive.arguments.as_slice() {
            [argument] if argument.name == FEDERATION_FIELD_ARGUMENT_NAME => {
                argument.value.as_str()
            }
            _ => None,
        };
        if !selection.is_some_and(|selection| field_selection_map::parse(selection).is_ok()) {
            return Err(format!(
                "@{} on \"{coordinate}\" has no valid selection map in its \"field\" argument",
                directive.name
            ));
        }
    }
    Ok(())
}

/// First phase of restoring a graph's `@internal` elements: add the types (internal object types
/// empty, internal input types complete), before any field referencing them is extracted.
pub(super) fn add_internal_types(
    subgraph: &mut FederationSubgraph,
    document: &ast::Document,
) -> Result<(), FederationError> {
    let subgraph_name = &subgraph.name;
    let schema = &mut subgraph.schema;
    // Internal types are not extracted from the supergraph: the graph does not contribute them to
    // the merged types, even when another graph has a public type of the same name.
    for definition in &document.definitions {
        let name = match definition {
            ast::Definition::ObjectTypeDefinition(object) => &object.name,
            ast::Definition::InputObjectTypeDefinition(input) => &input.name,
            _ => continue,
        };
        if schema.schema().types.contains_key(name) || schema.referencers().contains_type_name(name)
        {
            return Err(invalid_internal_definitions(
                subgraph_name,
                format!("type \"{name}\" is already defined"),
            ));
        }
        let result = match definition {
            ast::Definition::ObjectTypeDefinition(object) => {
                ensure_object(schema, name, object.description.clone())
            }
            _ => InputObjectTypeDefinitionPosition {
                type_name: name.clone(),
            }
            .pre_insert(schema),
        };
        result.map_err(|e| invalid_internal_definition(subgraph_name, e))?;
    }
    // Input objects are inserted once all of them are pre-inserted, as they may reference each
    // other.
    for definition in &document.definitions {
        if let ast::Definition::InputObjectTypeDefinition(input) = definition {
            InputObjectTypeDefinitionPosition {
                type_name: input.name.clone(),
            }
            .insert(
                schema,
                Node::new(InputObjectType {
                    description: input.description.clone(),
                    name: input.name.clone(),
                    directives: input.directives.iter().cloned().collect(),
                    fields: input
                        .fields
                        .iter()
                        .map(|field| (field.name.clone(), Node::new((**field).clone())))
                        .collect(),
                }),
            )
            .map_err(|e| invalid_internal_definition(subgraph_name, e))?;
        }
    }
    Ok(())
}

fn ensure_object(
    schema: &mut FederationSchema,
    name: &Name,
    description: Option<Node<str>>,
) -> Result<(), FederationError> {
    if schema.schema().types.contains_key(name) {
        return Ok(());
    }
    let position = ObjectTypeDefinitionPosition::new(name.clone());
    position.pre_insert(schema)?;
    position.insert(
        schema,
        Node::new(ObjectType {
            description,
            name: name.clone(),
            implements_interfaces: Default::default(),
            directives: Default::default(),
            fields: Default::default(),
        }),
    )
}

/// Second phase of restoring a graph's `@internal` elements: add the internal fields (on internal
/// types and on public root types), and the interfaces internal types implement, which are public
/// and extracted by now.
pub(super) fn add_internal_definitions(
    subgraph: &mut FederationSubgraph,
    document: &ast::Document,
    federation_spec_definition: &FederationSpecDefinition,
) -> Result<(), FederationError> {
    let subgraph_name = &subgraph.name;
    let schema = &mut subgraph.schema;
    let renames: Vec<(Name, Name)> = [
        FEDERATION_LOOKUP_DIRECTIVE_NAME_IN_SPEC,
        FEDERATION_PROVIDES_DIRECTIVE_NAME_IN_SPEC,
        FEDERATION_IS_DIRECTIVE_NAME_IN_SPEC,
        FEDERATION_REQUIRE_DIRECTIVE_NAME_IN_SPEC,
    ]
    .into_iter()
    .map(|spec| directive_name(federation_spec_definition, schema, &spec).map(|name| (spec, name)))
    .collect::<Result<_, _>>()?;

    for definition in &document.definitions {
        let (type_name, fields, interfaces) = match definition {
            ast::Definition::ObjectTypeDefinition(object) => (
                &object.name,
                &object.fields,
                object.implements_interfaces.as_slice(),
            ),
            ast::Definition::ObjectTypeExtension(object) => {
                // Internal fields of a public type extend it. The query root is added to the
                // extracted subgraph even when it has only internal fields.
                if object.name != "Query" && !schema.schema().types.contains_key(&object.name) {
                    return Err(invalid_internal_definitions(
                        subgraph_name,
                        format!("type \"{}\" is extended but not defined", object.name),
                    ));
                }
                (&object.name, &object.fields, [].as_slice())
            }
            // Added by `add_internal_types`.
            ast::Definition::InputObjectTypeDefinition(_) => continue,
            _ => {
                return Err(invalid_internal_definitions(
                    subgraph_name,
                    "unexpected definition",
                ));
            }
        };
        ensure_object(schema, type_name, None)
            .map_err(|e| invalid_internal_definition(subgraph_name, e))?;
        let position = ObjectTypeDefinitionPosition::new(type_name.clone());
        for interface in interfaces {
            position
                .insert_implements_interface(schema, Node::new(interface.clone()))
                .map_err(|e| invalid_internal_definition(subgraph_name, e))?;
        }
        for field in fields {
            add_internal_field(schema, type_name, field, &renames)
                .map_err(|e| invalid_internal_definition(subgraph_name, e))?;
        }
    }
    Ok(())
}

fn add_internal_field(
    schema: &mut FederationSchema,
    type_name: &Name,
    field: &Node<FieldDefinition>,
    renames: &[(Name, Name)],
) -> Result<(), FederationError> {
    let position = ObjectFieldDefinitionPosition {
        type_name: type_name.clone(),
        field_name: field.name.clone(),
    };
    if position.try_get(schema.schema()).is_some() {
        bail!("field \"{position}\" is defined more than once");
    }
    let mut names = IndexSet::default();
    if let Some(duplicate) = field
        .arguments
        .iter()
        .find(|argument| !names.insert(&argument.name))
    {
        bail!(
            "argument \"{type_name}.{}({}:)\" is defined more than once",
            field.name,
            duplicate.name
        );
    }
    position.insert(schema, rename_directives(field, renames))
}
