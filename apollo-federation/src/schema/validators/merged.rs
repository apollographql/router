use std::sync::LazyLock;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast::InputValueDefinition;
use apollo_compiler::ast::Type;
use apollo_compiler::ast::Value;
use apollo_compiler::executable::Field;
use apollo_compiler::executable::FieldSet;
use apollo_compiler::executable::Selection;
use apollo_compiler::executable::SelectionSet;
use apollo_compiler::schema::Directive;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::FieldDefinition;
use apollo_compiler::schema::InputObjectType;
use apollo_compiler::validation::Valid;
use indexmap::IndexMap;
use indexmap::IndexSet;
use itertools::Itertools;
use regex::Regex;

use crate::bail;
use crate::ensure;
use crate::error::CompositionError;
use crate::error::FederationError;
use crate::error::HasLocations;
use crate::error::Locations;
use crate::error::SingleFederationError;
use crate::schema::FederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::InterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::schema::position::TypeDefinitionPosition;
use crate::schema::validators::from_context::parse_context;
use crate::subgraph::typestate::Subgraph;
use crate::subgraph::typestate::Validated;
use crate::utils::human_readable::human_readable_list;
use crate::utils::human_readable::human_readable_subgraph_names;

// PORT_NOTE: Named `postMergeValidations` in the JS codebase, but adjusted here to follow the
// naming convention in this directory. Note that this was normally a method in `Merger`, but as
// noted below, the logic overlaps with subgraph validation logic, so to facilitate that future
// de-duplication we're putting it here.
// TODO: The code here largely duplicates logic that is in subgraph schema validation, except that
// when it detects an error, it provides an error in terms of subgraph inputs (rather than what the
// merged/supergraph schema). We could try to avoid that duplication in the future.
pub(crate) fn validate_merged_schema(
    supergraph_schema: &FederationSchema,
    subgraphs: &[Subgraph<Validated>],
    errors: &mut Vec<CompositionError>,
) -> Result<(), FederationError> {
    for type_pos in supergraph_schema.get_types() {
        let Ok(type_pos) = ObjectOrInterfaceTypeDefinitionPosition::try_from(type_pos) else {
            continue;
        };
        let interface_names = match &type_pos {
            ObjectOrInterfaceTypeDefinitionPosition::Object(type_pos) => {
                &type_pos
                    .get(supergraph_schema.schema())?
                    .implements_interfaces
            }
            ObjectOrInterfaceTypeDefinitionPosition::Interface(type_pos) => {
                &type_pos
                    .get(supergraph_schema.schema())?
                    .implements_interfaces
            }
        };
        for interface_name in interface_names {
            let interface_pos = InterfaceTypeDefinitionPosition::new(Name::clone(interface_name));
            for interface_field_pos in interface_pos.fields(supergraph_schema.schema())? {
                let field_pos = type_pos.field(interface_field_pos.field_name.clone());
                if field_pos.get(supergraph_schema.schema()).is_err() {
                    // This means that the type was defined (or at least implemented the interface)
                    // only in subgraphs where the interface didn't have that field.
                    let mut locations: Locations = Vec::new();
                    let subgraphs_with_interface_field: Vec<_> = subgraphs
                        .iter()
                        .filter(|subgraph| {
                            interface_field_pos.get(subgraph.schema().schema()).is_ok()
                        })
                        .inspect(|subgraph| {
                            locations.extend(interface_field_pos.locations(subgraph));
                        })
                        .map(|subgraph| subgraph.name.clone())
                        .collect();
                    let subgraphs_with_type_implementing_interface: Vec<_> = subgraphs
                        .iter()
                        .filter(|subgraph| {
                            let Some(subgraph_type) =
                                subgraph.schema().schema().types.get(type_pos.type_name())
                            else {
                                return false;
                            };
                            match &subgraph_type {
                                ExtendedType::Object(subgraph_type) => {
                                    subgraph_type.implements_interfaces.contains(interface_name)
                                }
                                ExtendedType::Interface(subgraph_type) => {
                                    subgraph_type.implements_interfaces.contains(interface_name)
                                }
                                _ => false,
                            }
                        })
                        .inspect(|subgraph| {
                            locations.extend(type_pos.locations(subgraph));
                        })
                        .map(|subgraph| subgraph.name.clone())
                        .collect();
                    errors.push(CompositionError::InterfaceFieldNoImplem {
                        message: format!(
                            "Interface field \"{}\" is declared in {} but type \"{}\", which implements \"{}\" only in {} does not have field \"{}\".",
                            interface_field_pos,
                            human_readable_subgraph_names(subgraphs_with_interface_field.iter()),
                            type_pos,
                            interface_name,
                            human_readable_subgraph_names(subgraphs_with_type_implementing_interface.iter()),
                            interface_field_pos.field_name,
                        ),
                        locations,
                    });
                }

                // TODO: Should we validate more? Can we have some invalid implementation of a field
                // post-merging?
            }
        }
    }

    // We need to redo some validation for @requires after merging. The reason is that each subgraph
    // validates that its own @requires are valid relative to its own schema, but "requirements" are
    // really requested from _other_ subgraphs (by definition of @requires really), and there are a
    // few situations (see the details below) where validity within the @requires-declaring subgraph
    // does not entail validity for all subgraphs that would have to provide those "requirements".
    // To summarize, we need to re-validate every @requires against the supergraph to guarantee it
    // will always work at runtime.
    for subgraph in subgraphs.iter() {
        let requires_directive_definition_name = &subgraph
            .metadata()
            .federation_spec_definition()
            .requires_directive_definition(subgraph.schema())?
            .name;
        let requires_referencers = subgraph
            .schema()
            .referencers
            .get_directive(requires_directive_definition_name);
        // Note that @requires is only supported on object fields.
        for parent_field_pos in &requires_referencers.object_fields {
            let Some(requires_directive) = parent_field_pos
                .get(subgraph.schema().schema())?
                .directives
                .get(requires_directive_definition_name)
            else {
                bail!("@requires unexpectedly missing from field that references it");
            };
            let requires_directive_locations = requires_directive.locations(subgraph);
            let requires_arguments = &subgraph
                .metadata()
                .federation_spec_definition()
                .requires_directive_arguments(requires_directive)?;
            // The supergraph check would either accept the value (an @inaccessible input field or
            // enum value is kept in the supergraph) or reject it with an error that does not name
            // the subgraph causing it. Once these errors explain the field set, it adds nothing.
            if validate_requires_argument_values(
                supergraph_schema,
                subgraph,
                parent_field_pos,
                requires_directive,
                &requires_directive_locations,
                requires_arguments.fields,
                subgraphs,
                errors,
            )? {
                continue;
            }
            // The type should exist in the supergraph schema. There are a few types we don't merge,
            // but those are from specific link/core features and they shouldn't have @requires. In
            // fact, if we were to not merge a type with a @requires, this would essentially mean
            // that @requires would not work, so its worth catching the issue early if this ever
            // happens for some reason. And of course, the type should be composite since it's also
            // one in at least the subgraph we're currently checking.
            let parent_type_pos_in_supergraph: CompositeTypeDefinitionPosition = supergraph_schema
                .get_type(&parent_field_pos.type_name)?
                .try_into()?;

            let Err(error) = FieldSet::parse_and_validate(
                Valid::assume_valid_ref(supergraph_schema.schema()),
                parent_type_pos_in_supergraph.type_name().clone(),
                requires_arguments.fields,
                "field_set.graphql",
            ) else {
                continue;
            };
            // Providing a useful error message to the user here is tricky in the general case
            // because what we checked is that a given subgraph @requires application is invalid "on
            // the supergraph", but the user seeing the error will not have the supergraph, so we
            // need to express the error in terms of the subgraphs.
            //
            // But in practice, there is only a handful of cases that can trigger an error here.
            // Indeed, at this point we know that:
            //  - The @requires application is valid in its original subgraph.
            //  - There was no merging errors (we don't call this method otherwise).
            // This eliminates the risk of the error being due to some invalid syntax, some
            // selection set on a non-composite type or missing selection set on a composite one
            // (merging would have errored), some unknown field in the field set (output types
            // are merged by union, so any field in the subgraph will be in the supergraph), or even
            // any error due to the types of fields involved (because the merged type is always a
            // (non-strict) supertype of its counterpart in any subgraph, and anything that could be
            // queried in a subtype can be queried on a supertype).
            //
            // As such, the only errors that we can have here are due to field arguments: because
            // they are merged by intersection, it _is_ possible that something that is valid in a
            // subgraph is not valid in the supergraph. And the only 2 things that can make such an
            // invalidity are:
            //  1. An argument may not be in the supergraph: it is in the subgraph, but not in all
            //     the subgraphs having the field, and the `@requires` passes a concrete value to
            //     that argument.
            //  2. The type of an argument in the supergraph is a strict subtype of the type of that
            //     argument in the subgraph (the one with the `@requires`) _and_ the @requires
            //     field set relies on the type difference. Now, argument types are input types, and
            //     the only subtyping difference that can occur with input types is related to
            //     nullability (input types support neither interfaces nor unions), so the only case
            //     this can happen is if a field `x` has some argument `a` with type `A` in the
            //     subgraph but type `A!` with no default in the supergraph, _and_ the `@requires`
            //     field set queries that field `x` _without_ a value for `a` (valid when `a` has
            //     type `A` but not with `A!` and no default).
            // So to ensure we provide good error messages, we brute-force detecting those 2
            // possible cases and have a special treatment for each.
            //
            // Note that this detection is based on pattern-matching the error message, which is
            // somewhat fragile, but because we only have 2 cases, we can easily cover them with
            // unit tests, which means there is no practical risk of a message change breaking this
            // code and being released undetected. A cleaner implementation would probably require
            // having error codes and variants for all the GraphQL validations. The apollo-compiler
            // crate has this already, but it's crate-private and potentially unstable, so we can't
            // use that for now.
            for error in FederationError::from(error).into_errors() {
                let SingleFederationError::InvalidGraphQL { message } = error else {
                    errors.push(CompositionError::SubgraphError {
                        subgraph: subgraph.name.to_string(),
                        error,
                        locations: requires_directive.locations(subgraph),
                    });
                    continue;
                };
                if let Some(captures) =
                    APOLLO_COMPILER_UNDEFINED_ARGUMENT_PATTERN.captures(&message)
                {
                    let Some(argument_name) = captures.get(1).map(|m| m.as_str()) else {
                        bail!("Unexpectedly no argument name in undefined argument error regex")
                    };
                    let Some(type_name) = captures.get(2).map(|m| m.as_str()) else {
                        bail!("Unexpectedly no type name in undefined argument error regex")
                    };
                    let Some(field_name) = captures.get(3).map(|m| m.as_str()) else {
                        bail!("Unexpectedly no field name in undefined argument error regex")
                    };
                    add_requires_error(
                        parent_field_pos,
                        requires_directive,
                        &requires_directive_locations,
                        &subgraph.name,
                        type_name,
                        field_name,
                        argument_name,
                        |field_definition| {
                            Ok(field_definition.argument_by_name(argument_name).is_none())
                        },
                        |incompatible_subgraphs| {
                            Ok(format!(
                                "cannot provide a value for argument \"{argument_name}\" of field \"{type_name}.{field_name}\" as argument \"{argument_name}\" is not defined in {incompatible_subgraphs}",
                            ))
                        },
                        subgraphs,
                        errors,
                    )?;
                    continue;
                }
                if let Some(captures) = APOLLO_COMPILER_REQUIRED_ARGUMENT_PATTERN.captures(&message)
                {
                    let Some(type_name) = captures.get(1).map(|m| m.as_str()) else {
                        bail!("Unexpectedly no type name in required argument error regex");
                    };
                    let Some(field_name) = captures.get(2).map(|m| m.as_str()) else {
                        bail!("Unexpectedly no field name in required argument error regex");
                    };
                    let Some(argument_name) = captures.get(3).map(|m| m.as_str()) else {
                        bail!("Unexpectedly no argument name in required argument error regex");
                    };
                    add_requires_error(
                        parent_field_pos,
                        requires_directive,
                        &requires_directive_locations,
                        &subgraph.name,
                        type_name,
                        field_name,
                        argument_name,
                        |field_definition| {
                            Ok(field_definition
                                .argument_by_name(argument_name)
                                .map(|arg| arg.is_required())
                                .unwrap_or_default())
                        },
                        |incompatible_subgraphs| {
                            Ok(format!(
                                "no value provided for argument \"{argument_name}\" of field \"{type_name}.{field_name}\" but a value is mandatory as \"{argument_name}\" is required in {incompatible_subgraphs}",
                            ))
                        },
                        subgraphs,
                        errors,
                    )?;
                    continue;
                }
                bail!(
                    "Unexpected error throw by {} when evaluated on supergraph: {}",
                    requires_directive,
                    message,
                );
            }
        }
        validate_from_context_argument_values(supergraph_schema, subgraph, subgraphs, errors)?;
    }
    Ok(())
}

/// Where a value in a `@requires` or `@fromContext` argument literal sits: directly in the
/// argument or in an input object field.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ValueOwner {
    Argument,
    InputField { type_name: Name, field_name: Name },
}

/// A part of a `@requires` or `@fromContext` argument that a subgraph cannot accept.
#[derive(PartialEq, Eq, Hash)]
enum ArgumentValueIssue {
    UndefinedArgument,
    MissingRequiredArgument,
    UndefinedInputField {
        type_name: Name,
        field_name: Name,
    },
    UndefinedEnumValue {
        type_name: Name,
        value: Name,
    },
    MissingRequiredInputField {
        type_name: Name,
        field_name: Name,
    },
    /// `list_depth` is the number of list types between the owner's type and the null.
    Null {
        owner: ValueOwner,
        list_depth: usize,
    },
}

impl ArgumentValueIssue {
    /// The locations of the definitions in `other_field`'s subgraph that cause this issue, or
    /// `None` when that subgraph accepts the argument.
    fn locations_in(&self, other_field: &OtherField, argument_name: &Name) -> Option<Locations> {
        let subgraph = other_field.subgraph;
        let schema = subgraph.schema().schema();
        let input_object = |type_name: &Name| match schema.types.get(type_name) {
            Some(ExtendedType::InputObject(ty)) => Some(ty),
            _ => None,
        };
        match self {
            ArgumentValueIssue::UndefinedArgument => node_locations(
                subgraph,
                other_field
                    .resolved()
                    .filter(|definition| definition.argument_by_name(argument_name).is_none()),
            ),
            ArgumentValueIssue::MissingRequiredArgument => node_locations(
                subgraph,
                other_field
                    .resolved()
                    .filter_map(|definition| definition.argument_by_name(argument_name))
                    .filter(|argument| argument.is_required()),
            ),
            ArgumentValueIssue::UndefinedInputField {
                type_name,
                field_name,
            } => input_object(type_name)
                .filter(|ty| !ty.fields.contains_key(field_name))
                .map(|ty| subgraph.node_locations(ty)),
            ArgumentValueIssue::UndefinedEnumValue { type_name, value } => {
                match schema.types.get(type_name) {
                    Some(ExtendedType::Enum(ty)) if !ty.values.contains_key(value) => {
                        Some(subgraph.node_locations(ty))
                    }
                    _ => None,
                }
            }
            ArgumentValueIssue::MissingRequiredInputField {
                type_name,
                field_name,
            } => input_object(type_name)
                .and_then(|ty| ty.fields.get(field_name))
                .filter(|field| field.is_required())
                .map(|field| subgraph.node_locations(field)),
            ArgumentValueIssue::Null { owner, list_depth } => {
                let definitions = match owner {
                    ValueOwner::Argument => other_field.arguments(argument_name).collect(),
                    ValueOwner::InputField {
                        type_name,
                        field_name,
                    } => input_object(type_name)
                        .and_then(|ty| ty.fields.get(field_name))
                        .into_iter()
                        .collect::<Vec<_>>(),
                };
                node_locations(
                    subgraph,
                    definitions
                        .into_iter()
                        .filter(|definition| is_non_null_at_depth(&definition.ty, *list_depth)),
                )
            }
        }
    }

    fn message(
        &self,
        type_name: &str,
        field_name: &str,
        argument_name: &str,
        incompatible_subgraphs: &str,
    ) -> String {
        let in_argument =
            format!("in argument \"{argument_name}\" of field \"{type_name}.{field_name}\"");
        match self {
            ArgumentValueIssue::UndefinedArgument => format!(
                "cannot provide a value for argument \"{argument_name}\" of field \"{type_name}.{field_name}\" as argument \"{argument_name}\" is not defined in {incompatible_subgraphs}",
            ),
            ArgumentValueIssue::MissingRequiredArgument => format!(
                "no value provided for argument \"{argument_name}\" of field \"{type_name}.{field_name}\" but a value is mandatory as \"{argument_name}\" is required in {incompatible_subgraphs}",
            ),
            ArgumentValueIssue::UndefinedInputField {
                type_name: input_type_name,
                field_name: input_field_name,
            } => format!(
                "cannot provide a value for input field \"{input_type_name}.{input_field_name}\" {in_argument} as \"{input_type_name}.{input_field_name}\" is not defined in {incompatible_subgraphs}",
            ),
            ArgumentValueIssue::UndefinedEnumValue {
                type_name: enum_type_name,
                value,
            } => format!(
                "cannot provide enum value \"{enum_type_name}.{value}\" {in_argument} as \"{enum_type_name}.{value}\" is not defined in {incompatible_subgraphs}",
            ),
            ArgumentValueIssue::MissingRequiredInputField {
                type_name: input_type_name,
                field_name: input_field_name,
            } => format!(
                "no value provided for input field \"{input_type_name}.{input_field_name}\" {in_argument} but a value is mandatory as \"{input_type_name}.{input_field_name}\" is required in {incompatible_subgraphs}",
            ),
            ArgumentValueIssue::Null { owner, list_depth } => {
                let (target, subject) = match owner {
                    ValueOwner::Argument => (
                        format!(
                            "argument \"{argument_name}\" of field \"{type_name}.{field_name}\""
                        ),
                        format!("argument \"{argument_name}\""),
                    ),
                    ValueOwner::InputField {
                        type_name: input_type_name,
                        field_name: input_field_name,
                    } => (
                        format!(
                            "input field \"{input_type_name}.{input_field_name}\" {in_argument}"
                        ),
                        format!("\"{input_type_name}.{input_field_name}\""),
                    ),
                };
                if *list_depth == 0 {
                    format!(
                        "cannot provide null for {target} as {subject} is non-nullable in {incompatible_subgraphs}",
                    )
                } else {
                    format!(
                        "cannot provide null for a list item of {target} as list items of {subject} are non-nullable in {incompatible_subgraphs}",
                    )
                }
            }
        }
    }
}

/// The locations of `nodes`, or `None` when there are none.
fn node_locations<'a, T: 'a>(
    subgraph: &Subgraph<Validated>,
    nodes: impl Iterator<Item = &'a Node<T>>,
) -> Option<Locations> {
    let locations = nodes
        .flat_map(|node| subgraph.node_locations(node))
        .collect::<Locations>();
    (!locations.is_empty()).then_some(locations)
}

fn is_non_null_at_depth(ty: &Type, list_depth: usize) -> bool {
    let mut ty = ty;
    for _ in 0..list_depth {
        if !ty.is_list() {
            return false;
        }
        ty = ty.item_type();
    }
    ty.is_non_null()
}

/// Reports parts of the `@requires` argument literals that a subgraph cannot accept. Returns
/// whether any error was reported.
#[allow(clippy::too_many_arguments)]
fn validate_requires_argument_values(
    supergraph_schema: &FederationSchema,
    subgraph: &Subgraph<Validated>,
    parent_field_pos: &ObjectFieldDefinitionPosition,
    requires_directive: &Directive,
    requires_directive_locations: &Locations,
    fields: &str,
    subgraphs: &[Subgraph<Validated>],
    errors: &mut Vec<CompositionError>,
) -> Result<bool, FederationError> {
    // Not validated, since the field set can be valid only against the supergraph, for example
    // with a fragment on a type that implements the interface in another subgraph. Subgraph
    // validation already rejected field sets that do not build against the subgraph.
    let Ok(field_set) = FieldSet::parse(
        Valid::assume_valid_ref(subgraph.schema().schema()),
        parent_field_pos.type_name.clone(),
        fields,
        "field_set.graphql",
    ) else {
        return Ok(false);
    };
    let mut value_errors = IndexMap::default();
    collect_argument_value_errors(
        supergraph_schema,
        &field_set.selection_set,
        subgraphs,
        &mut value_errors,
    );
    let reported = !value_errors.is_empty();
    for (message, other_locations) in value_errors {
        let mut locations = requires_directive_locations.clone();
        locations.extend(other_locations);
        errors.push(CompositionError::SubgraphError {
            subgraph: subgraph.name.to_string(),
            error: SingleFederationError::RequiresInvalidFields {
                coordinate: parent_field_pos.to_string(),
                application: requires_directive.to_string(),
                message,
            },
            locations,
        });
    }
    Ok(reported)
}

/// Reports parts of the `@fromContext` selection argument literals that a subgraph cannot accept.
/// The selection is fetched like a `@requires` field set, so the same subgraphs receive the
/// literals.
fn validate_from_context_argument_values(
    supergraph_schema: &FederationSchema,
    subgraph: &Subgraph<Validated>,
    subgraphs: &[Subgraph<Validated>],
    errors: &mut Vec<CompositionError>,
) -> Result<(), FederationError> {
    // Both fail before federation 2.8, which has no contexts to check.
    let (Ok(context_directives), Ok(from_context_directives)) = (
        subgraph.schema().context_directive_applications(),
        subgraph.schema().from_context_directive_applications(),
    ) else {
        return Ok(());
    };
    let mut types_by_context: IndexMap<&str, Vec<Name>> = IndexMap::default();
    for context_directive in context_directives.iter().flatten() {
        types_by_context
            .entry(context_directive.arguments().name)
            .or_default()
            .push(context_directive.target().type_name().clone());
    }
    let from_context_name = &subgraph
        .metadata()
        .federation_spec_definition()
        .from_context_directive_definition(subgraph.schema())?
        .name;
    for from_context in from_context_directives.iter().flatten() {
        // Subgraph validation already reported a malformed field or an unknown context.
        let (Some(context), Some(selection)) = parse_context(from_context.arguments.field) else {
            continue;
        };
        let Some(context_types) = types_by_context.get(context.as_str()) else {
            continue;
        };
        let mut value_errors = IndexMap::default();
        for context_type in context_types {
            // Not validated for the same reason as `@requires` field sets.
            let Ok(field_set) = FieldSet::parse(
                Valid::assume_valid_ref(subgraph.schema().schema()),
                context_type.clone(),
                selection.as_str(),
                "from_context.graphql",
            ) else {
                continue;
            };
            collect_argument_value_errors(
                supergraph_schema,
                &field_set.selection_set,
                subgraphs,
                &mut value_errors,
            );
        }
        if value_errors.is_empty() {
            continue;
        }
        let target = &from_context.target;
        let mut from_context_locations = Locations::new();
        if let Some(directive) = target
            .get(subgraph.schema().schema())?
            .directives
            .get(from_context_name)
        {
            from_context_locations.extend(directive.locations(subgraph));
        }
        for (message, other_locations) in value_errors {
            let mut locations = from_context_locations.clone();
            locations.extend(other_locations);
            errors.push(CompositionError::SubgraphError {
                subgraph: subgraph.name.to_string(),
                error: SingleFederationError::ContextSelectionInvalid {
                    message: format!(
                        "Context \"{context}\" is used in \"{target}\" but the selection is invalid: {message}"
                    ),
                },
                locations,
            });
        }
    }
    Ok(())
}

/// Collects the arguments in `selection_set` that some subgraph resolving their field cannot
/// accept, keyed by message, with the locations of the definitions causing each one. Each literal
/// is sent as is to a subgraph resolving the field, so it has to be valid there and not just in
/// the supergraph.
fn collect_argument_value_errors(
    supergraph_schema: &FederationSchema,
    selection_set: &SelectionSet,
    subgraphs: &[Subgraph<Validated>],
    out: &mut IndexMap<String, Locations>,
) {
    let mut fields = Vec::new();
    collect_fields(selection_set, &mut fields);

    for (type_name, field) in fields {
        let other_fields = subgraphs
            .iter()
            .map(|other_subgraph| {
                OtherField::new(
                    supergraph_schema,
                    other_subgraph,
                    subgraphs,
                    type_name,
                    &field.name,
                )
            })
            .collect::<Vec<_>>();
        let omitted_required_arguments = other_fields
            .iter()
            .flat_map(OtherField::resolved)
            .flat_map(|definition| &definition.arguments)
            .filter(|argument| argument.is_required())
            .map(|argument| &argument.name);
        let argument_names = field
            .arguments
            .iter()
            .map(|argument| &argument.name)
            .chain(omitted_required_arguments)
            .collect::<IndexSet<_>>();
        for argument_name in argument_names {
            let value = field
                .arguments
                .iter()
                .find(|argument| &argument.name == argument_name)
                .map(|argument| &*argument.value);
            let issues = argument_issues(
                supergraph_schema,
                type_name,
                &field.name,
                argument_name,
                value,
                &other_fields,
            );
            for issue in issues {
                // Blame the subgraphs the value is sent to. Only when none of them rejects it
                // did the supergraph alone reject it, and then the subgraphs whose input types
                // dropped the field or value are named instead.
                let mut incompatible =
                    incompatible_subgraphs(&issue, &other_fields, argument_name, true);
                if incompatible.is_empty() {
                    incompatible =
                        incompatible_subgraphs(&issue, &other_fields, argument_name, false);
                }
                // No subgraph explains the issue, so leave it to the supergraph check.
                if incompatible.is_empty() {
                    continue;
                }
                let mut locations = Locations::new();
                for (_, other_locations) in &incompatible {
                    locations.extend(other_locations.iter().cloned());
                }
                let message = issue.message(
                    type_name,
                    &field.name,
                    argument_name,
                    &describe_incompatible_subgraphs(&incompatible, type_name, &field.name),
                );
                out.entry(message).or_insert(locations);
            }
        }
    }
}

/// Names the incompatible subgraphs for an error message. A subgraph can lack the field on the
/// type the selection names and still resolve it through other types, such as the
/// implementations of an interface, so those are named too to explain why it is blamed.
fn describe_incompatible_subgraphs(
    incompatible: &[(&OtherField, Locations)],
    type_name: &Name,
    field_name: &Name,
) -> String {
    let subgraphs = human_readable_subgraph_names(
        incompatible
            .iter()
            .map(|(other_field, _)| other_field.subgraph.name.as_str()),
    );
    let resolving_types = incompatible
        .iter()
        .flat_map(|(other_field, _)| other_field.resolving_types_other_than(type_name))
        .collect::<IndexSet<_>>();
    if resolving_types.is_empty() {
        return subgraphs;
    }
    let verb = if incompatible.len() == 1 {
        "resolves"
    } else {
        "resolve"
    };
    let coordinates = human_readable_list(
        resolving_types
            .iter()
            .map(|object_type| format!("\"{object_type}.{field_name}\"")),
        Default::default(),
    );
    format!("{subgraphs}, which {verb} \"{type_name}.{field_name}\" through {coordinates}")
}

/// The subgraphs whose definitions cause `issue`, among those that resolve the field or those
/// that do not, with the locations of those definitions.
fn incompatible_subgraphs<'a, 'b>(
    issue: &ArgumentValueIssue,
    other_fields: &'b [OtherField<'a>],
    argument_name: &Name,
    resolving: bool,
) -> Vec<(&'b OtherField<'a>, Locations)> {
    other_fields
        .iter()
        .filter(|other_field| other_field.resolves() == resolving)
        .filter_map(|other_field| {
            issue
                .locations_in(other_field, argument_name)
                .map(|locations| (other_field, locations))
        })
        .collect()
}

/// The issues with an argument in the subgraphs resolving the field and in the supergraph.
/// `value` is `None` when the selection omits the argument.
fn argument_issues(
    supergraph_schema: &FederationSchema,
    type_name: &Name,
    field_name: &Name,
    argument_name: &Name,
    value: Option<&Value>,
    other_fields: &[OtherField],
) -> IndexSet<ArgumentValueIssue> {
    let mut issues = IndexSet::default();
    for (other_field, definition) in other_fields.iter().flat_map(|other_field| {
        other_field
            .resolved()
            .map(move |definition| (other_field, definition))
    }) {
        match (definition.argument_by_name(argument_name), value) {
            (None, Some(_)) => {
                issues.insert(ArgumentValueIssue::UndefinedArgument);
            }
            (Some(argument_definition), None) => {
                if argument_definition.is_required() {
                    issues.insert(ArgumentValueIssue::MissingRequiredArgument);
                }
            }
            (Some(argument_definition), Some(value)) => collect_argument_value_issues(
                other_field.subgraph.schema().schema(),
                &argument_definition.ty,
                &ValueOwner::Argument,
                0,
                value,
                &mut issues,
            ),
            (None, None) => {}
        }
    }
    // Input types are also merged from subgraphs that do not resolve the field, so the supergraph
    // can reject a value that every resolving subgraph accepts.
    let supergraph_argument = supergraph_schema
        .schema()
        .type_field(type_name, field_name)
        .ok()
        .and_then(|definition| definition.argument_by_name(argument_name));
    if let (Some(argument_definition), Some(value)) = (supergraph_argument, value) {
        collect_argument_value_issues(
            supergraph_schema.schema(),
            &argument_definition.ty,
            &ValueOwner::Argument,
            0,
            value,
            &mut issues,
        );
    }
    issues
}

/// A field of a `@requires` or `@fromContext` selection as another subgraph defines it.
struct OtherField<'a> {
    subgraph: &'a Subgraph<Validated>,
    /// The definitions of the field in this subgraph that the query planner can fetch, and so
    /// send the argument values to, with the object types defining them.
    resolved: Vec<(Name, &'a Node<FieldDefinition>)>,
    /// The definitions of the field in this subgraph that it does not resolve.
    unresolved: Vec<&'a Node<FieldDefinition>>,
}

impl<'a> OtherField<'a> {
    fn new(
        supergraph_schema: &FederationSchema,
        subgraph: &'a Subgraph<Validated>,
        subgraphs: &[Subgraph<Validated>],
        type_name: &Name,
        field_name: &Name,
    ) -> Self {
        let mut other_field = Self {
            subgraph,
            resolved: Vec::new(),
            unresolved: Vec::new(),
        };
        for object_type in resolving_object_types(supergraph_schema, subgraph, type_name) {
            let field_pos = object_type.field(field_name.clone());
            let Some(definition) = field_pos.try_get(subgraph.schema().schema()) else {
                continue;
            };
            let resolves = !subgraph
                .metadata()
                .is_field_fully_external(&field_pos.into())
                && !is_overridden(subgraph, subgraphs, &object_type.type_name, field_name);
            if resolves {
                other_field
                    .resolved
                    .push((object_type.type_name, definition));
            } else {
                other_field.unresolved.push(definition);
            }
        }
        other_field
    }

    fn resolves(&self) -> bool {
        !self.resolved.is_empty()
    }

    fn resolved(&self) -> impl Iterator<Item = &'a Node<FieldDefinition>> {
        self.resolved.iter().map(|(_, definition)| *definition)
    }

    /// The object types this subgraph resolves the field through, when they are not the type
    /// the selection names, such as the implementations of an interface.
    fn resolving_types_other_than<'b>(
        &'b self,
        type_name: &'b Name,
    ) -> impl Iterator<Item = &'b Name> {
        self.resolved
            .iter()
            .map(|(object_type, _)| object_type)
            .filter(move |object_type| *object_type != type_name)
    }

    /// The argument's definitions in the subgraph's resolving fields, or in its unresolved fields
    /// when it resolves none of them.
    fn arguments(
        &self,
        argument_name: &Name,
    ) -> impl Iterator<Item = &'a Node<InputValueDefinition>> {
        let definitions = if self.resolves() {
            self.resolved().collect()
        } else {
            self.unresolved.clone()
        };
        definitions
            .into_iter()
            .filter_map(|definition| definition.argument_by_name(argument_name))
    }
}

/// The object types in `subgraph` whose fields the query planner fetches for a field of
/// `type_name`. For an interface these are its implementations in the supergraph, since the
/// subgraph's interface may not declare the field and its objects may not implement the
/// interface there. For an object type the subgraph does not define, the `@interfaceObject` types
/// of the interfaces it implements stand in for it. These can be interfaces other than
/// `type_name`, and one can stand in for several implementations.
fn resolving_object_types(
    supergraph_schema: &FederationSchema,
    subgraph: &Subgraph<Validated>,
    type_name: &Name,
) -> Vec<ObjectTypeDefinitionPosition> {
    let schema = subgraph.schema();
    if let Ok(TypeDefinitionPosition::Object(object_type)) = schema.get_type(type_name) {
        return vec![object_type];
    }
    let interface_type = match supergraph_schema.get_type(type_name) {
        Ok(TypeDefinitionPosition::Interface(interface_type)) => interface_type,
        Ok(TypeDefinitionPosition::Object(object_type)) => {
            return interface_objects_for(supergraph_schema, subgraph, &object_type);
        }
        _ => return Vec::new(),
    };
    supergraph_schema
        .possible_runtime_types(interface_type.into())
        .unwrap_or_default()
        .into_iter()
        .flat_map(
            |object_type| match schema.get_type(&object_type.type_name) {
                Ok(TypeDefinitionPosition::Object(_)) => vec![object_type],
                _ => interface_objects_for(supergraph_schema, subgraph, &object_type),
            },
        )
        .collect::<IndexSet<_>>()
        .into_iter()
        .collect()
}

/// The `@interfaceObject` types in `subgraph` for the supergraph interfaces `object_type`
/// implements.
fn interface_objects_for(
    supergraph_schema: &FederationSchema,
    subgraph: &Subgraph<Validated>,
    object_type: &ObjectTypeDefinitionPosition,
) -> Vec<ObjectTypeDefinitionPosition> {
    let Ok(object_type) = object_type.get(supergraph_schema.schema()) else {
        return Vec::new();
    };
    object_type
        .implements_interfaces
        .iter()
        .filter(|interface_name| subgraph.metadata().is_interface_object_type(interface_name))
        .map(|interface_name| ObjectTypeDefinitionPosition::new((**interface_name).clone()))
        .collect()
}

/// Whether another subgraph takes the field from `subgraph` with an `@override` that has no
/// `label`. The supergraph then never serves the field from `subgraph`. A labelled override can
/// still route requests to either subgraph, so it does not count.
fn is_overridden(
    subgraph: &Subgraph<Validated>,
    subgraphs: &[Subgraph<Validated>],
    type_name: &Name,
    field_name: &Name,
) -> bool {
    subgraphs.iter().any(|other| {
        let Some(override_name) = other.override_directive_name() else {
            return false;
        };
        let Ok(field) = other.schema().schema().type_field(type_name, field_name) else {
            return false;
        };
        field.directives.get_all(&override_name).any(|directive| {
            directive
                .specified_argument_by_name("from")
                .and_then(|from| from.as_str())
                == Some(subgraph.name.as_str())
                && directive.specified_argument_by_name("label").is_none()
        })
    })
}

fn collect_fields<'a>(selection_set: &'a SelectionSet, out: &mut Vec<(&'a Name, &'a Field)>) {
    for selection in &selection_set.selections {
        match selection {
            Selection::Field(field) => {
                out.push((&selection_set.ty, field));
                collect_fields(&field.selection_set, out);
            }
            Selection::InlineFragment(fragment) => {
                collect_fields(&fragment.selection_set, out);
            }
            // Field sets cannot contain named fragments.
            Selection::FragmentSpread(_) => {}
        }
    }
}

/// Walks `value` as a value of type `ty` in `schema` and collects what `schema` does not accept.
/// Does not descend into an undefined input field, since its type is unknown in `schema`.
fn collect_argument_value_issues(
    schema: &Schema,
    ty: &Type,
    owner: &ValueOwner,
    list_depth: usize,
    value: &Value,
    out: &mut IndexSet<ArgumentValueIssue>,
) {
    match value {
        Value::Null => {
            if ty.is_non_null() {
                out.insert(ArgumentValueIssue::Null {
                    owner: owner.clone(),
                    list_depth,
                });
            }
        }
        Value::List(items) if ty.is_list() => {
            for item in items {
                collect_argument_value_issues(
                    schema,
                    ty.item_type(),
                    owner,
                    list_depth + 1,
                    item,
                    out,
                );
            }
        }
        // Input coercion accepts a single value for a list.
        _ if ty.is_list() => {
            collect_argument_value_issues(
                schema,
                ty.item_type(),
                owner,
                list_depth + 1,
                value,
                out,
            );
        }
        Value::Object(fields) => {
            if let Some(ExtendedType::InputObject(input_type)) =
                schema.types.get(ty.inner_named_type())
            {
                collect_input_object_value_issues(schema, input_type, fields, out);
            }
        }
        Value::Enum(enum_value) => match schema.types.get(ty.inner_named_type()) {
            Some(ExtendedType::Enum(enum_type)) if !enum_type.values.contains_key(enum_value) => {
                out.insert(ArgumentValueIssue::UndefinedEnumValue {
                    type_name: enum_type.name.clone(),
                    value: enum_value.clone(),
                });
            }
            _ => {}
        },
        _ => {}
    }
}

fn collect_input_object_value_issues(
    schema: &Schema,
    input_type: &InputObjectType,
    fields: &[(Name, Node<Value>)],
    out: &mut IndexSet<ArgumentValueIssue>,
) {
    for (field_name, field_value) in fields {
        match input_type.fields.get(field_name) {
            Some(field_definition) => collect_argument_value_issues(
                schema,
                &field_definition.ty,
                &ValueOwner::InputField {
                    type_name: input_type.name.clone(),
                    field_name: field_name.clone(),
                },
                0,
                field_value,
                out,
            ),
            None => {
                out.insert(ArgumentValueIssue::UndefinedInputField {
                    type_name: input_type.name.clone(),
                    field_name: field_name.clone(),
                });
            }
        }
    }
    for (field_name, field_definition) in &input_type.fields {
        if field_definition.is_required() && !fields.iter().any(|(name, _)| name == field_name) {
            out.insert(ArgumentValueIssue::MissingRequiredInputField {
                type_name: input_type.name.clone(),
                field_name: field_name.clone(),
            });
        }
    }
}

// This matches the error message for `DiagnosticData::UndefinedArgument` as defined in
// https://github.com/apollographql/apollo-rs/blob/apollo-compiler%401.28.0/crates/apollo-compiler/src/validation/diagnostics.rs#L36
static APOLLO_COMPILER_UNDEFINED_ARGUMENT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"the argument `((?-u:\w)+)` is not supported by `((?-u:\w)+)\.((?-u:\w)+)`"#)
        .unwrap()
});

// This matches the error message for `DiagnosticData::RequiredArgument` as defined in
// https://github.com/apollographql/apollo-rs/blob/apollo-compiler%401.28.0/crates/apollo-compiler/src/validation/diagnostics.rs#L88
static APOLLO_COMPILER_REQUIRED_ARGUMENT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"the required argument `((?-u:\w)+)\.((?-u:\w)+)\(((?-u:\w)+):\)` is not provided"#,
    )
    .unwrap()
});

#[allow(clippy::too_many_arguments)]
fn add_requires_error(
    requires_parent_field_pos: &ObjectFieldDefinitionPosition,
    requires_application: &Directive,
    requires_directive_locations: &Locations,
    subgraph_name: &str,
    type_name: &str,
    field_name: &str,
    argument_name: &str,
    is_field_incompatible: impl Fn(&FieldDefinition) -> Result<bool, FederationError>,
    message_for_incompatible_subgraphs: impl Fn(&str) -> Result<String, FederationError>,
    subgraphs: &[Subgraph<Validated>],
    errors: &mut Vec<CompositionError>,
) -> Result<(), FederationError> {
    let type_name = Name::new(type_name)?;
    let field_name = Name::new(field_name)?;
    let argument_name = Name::new(argument_name)?;
    let mut locations = Vec::with_capacity(subgraphs.len() + requires_directive_locations.len());
    locations.extend_from_slice(requires_directive_locations);
    let incompatible_subgraph_names = subgraphs
        .iter()
        .map(|other_subgraph| {
            if other_subgraph.name == subgraph_name {
                return Ok(None);
            }
            let Ok(type_pos_in_other_subgraph) = other_subgraph.schema().get_type(&type_name)
            else {
                return Ok(None);
            };
            let Ok(type_pos_in_other_subgraph) =
                ObjectOrInterfaceTypeDefinitionPosition::try_from(type_pos_in_other_subgraph)
            else {
                return Ok(None);
            };
            let Some(field_in_other_subgraph) = type_pos_in_other_subgraph
                .field(field_name.clone())
                .try_get(other_subgraph.schema().schema())
            else {
                return Ok(None);
            };
            let is_field_incompatible = is_field_incompatible(field_in_other_subgraph)?;
            if is_field_incompatible {
                locations.extend(other_subgraph.node_locations(field_in_other_subgraph));
                Ok::<_, FederationError>(Some(other_subgraph.name.to_string()))
            } else {
                Ok(None)
            }
        })
        .process_results(|iter| iter.flatten().collect::<Vec<_>>())?;
    ensure!(
        !incompatible_subgraph_names.is_empty(),
        "Got error on argument \"{}\" of field \"{}\" but no \"incompatible\" subgraphs",
        argument_name,
        field_name,
    );
    let incompatible_subgraph_names =
        human_readable_subgraph_names(incompatible_subgraph_names.into_iter());
    let message = message_for_incompatible_subgraphs(&incompatible_subgraph_names)?;

    errors.push(CompositionError::SubgraphError {
        subgraph: subgraph_name.to_string(),
        error: SingleFederationError::RequiresInvalidFields {
            coordinate: requires_parent_field_pos.to_string(),
            application: requires_application.to_string(),
            message,
        },
        locations,
    });
    Ok(())
}
