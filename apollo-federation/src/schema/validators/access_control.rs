use std::collections::BTreeSet;
use std::sync::LazyLock;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast::Directive;
use apollo_compiler::ast::Value;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::parser::SourceMap;

use crate::bail;
use crate::compat::CoerceOptions;
use crate::compat::coerce_value;
use crate::error::CompositionError;
use crate::error::FederationError;
use crate::error::MultipleFederationErrors;
use crate::error::NonStringAuthRequirementValue;
use crate::error::SingleFederationError;
use crate::error::SubgraphLocation;
use crate::internal_error;
use crate::link::authenticated_spec_definition::AUTHENTICATED_DIRECTIVE_NAME_IN_SPEC;
use crate::link::authenticated_spec_definition::AUTHENTICATED_VERSIONS;
use crate::link::context_spec_definition::CONTEXT_VERSIONS;
use crate::link::federation_spec_definition::get_federation_spec_definition_from_subgraph;
use crate::link::join_spec_definition::JoinSpecDefinition;
use crate::link::policy_spec_definition::POLICY_DIRECTIVE_NAME_IN_SPEC;
use crate::link::policy_spec_definition::POLICY_POLICIES_ARGUMENT_NAME;
use crate::link::policy_spec_definition::POLICY_VERSIONS;
use crate::link::requires_scopes_spec_definition::REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC;
use crate::link::requires_scopes_spec_definition::REQUIRES_SCOPES_SCOPES_ARGUMENT_NAME;
use crate::link::requires_scopes_spec_definition::REQUIRES_SCOPES_VERSIONS;
use crate::link::spec::Identity;
use crate::link::spec_definition::SpecDefinition;
use crate::merger::hints::HintCode;
use crate::operation::FieldSelection;
use crate::operation::Selection;
use crate::operation::SelectionSet;
use crate::schema::FederationSchema;
use crate::schema::ValidFederationSchema;
use crate::schema::argument_composition_strategies::dnf_conjunction;
use crate::schema::field_set::parse_field_set;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::DirectiveTargetPosition;
use crate::schema::position::HasAppliedDirectives;
use crate::schema::position::ObjectOrInterfaceFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::subgraph_metadata::SubgraphMetadata;
use crate::subgraph::SubgraphError;
use crate::subgraph::spec::CONTEXT_DIRECTIVE_NAME;
use crate::subgraph::spec::FROM_CONTEXT_DIRECTIVE_NAME;
use crate::subgraph::spec::REQUIRES_DIRECTIVE_NAME;
use crate::subgraph::typestate::Subgraph;
use crate::subgraph::typestate::Validated;
use crate::supergraph::CompositionHint;

pub(crate) fn validate_no_access_control_on_interfaces(
    schema: &ValidFederationSchema,
    metadata: &SubgraphMetadata,
    errors: &mut MultipleFederationErrors,
) -> Result<(), FederationError> {
    let federation_spec = get_federation_spec_definition_from_subgraph(schema)?;
    for directive in [
        AUTHENTICATED_DIRECTIVE_NAME_IN_SPEC,
        REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC,
        POLICY_DIRECTIVE_NAME_IN_SPEC,
    ] {
        if let Some(directive_name) = federation_spec.directive_name_in_schema(schema, &directive) {
            let references = schema.referencers().get_directive(&directive_name);
            for interface_field in &references.interface_fields {
                errors
                    .errors
                    .push(SingleFederationError::AuthRequirementsAppliedOnInterface {
                        directive_name: directive_name.to_string(),
                        coordinate: interface_field.to_string(),
                        kind: "field".to_string(),
                    })
            }
            for interface_type in &references.interface_types {
                errors
                    .errors
                    .push(SingleFederationError::AuthRequirementsAppliedOnInterface {
                        directive_name: directive_name.to_string(),
                        coordinate: interface_type.to_string(),
                        kind: "interface".to_string(),
                    })
            }
            for object_type in &references.object_types {
                if metadata.is_interface_object_type(&object_type.type_name) {
                    errors
                        .errors
                        .push(SingleFederationError::AuthRequirementsAppliedOnInterface {
                            directive_name: directive_name.to_string(),
                            coordinate: object_type.to_string(),
                            kind: "interface object".to_string(),
                        })
                }
            }
        }
    }
    Ok(())
}

/// Validates that the `scopes` of `@requiresScopes` and the `policies` of `@policy` are lists of
/// lists of strings, with nothing but a string as an item of an inner list.
///
/// `Scope` and `Policy` are custom scalars, so GraphQL validation accepts any value for them,
/// including a further level of lists. But the router reads them as strings, and a scope or policy
/// that isn't one can't be matched against what a request has, so the requirement it's part of
/// couldn't be enforced as written.
///
/// This expects the arguments to have been through `coerce_access_control_arguments()`, so that
/// values relying on list input coercion already are lists of lists.
pub(crate) fn validate_access_control_values_are_strings(
    schema: &ValidFederationSchema,
    errors: &mut MultipleFederationErrors,
) -> Result<(), FederationError> {
    /// Collects the items of the inner lists that aren't strings. A value that isn't a list of
    /// lists is an internal error, since coercion should have made it one.
    fn non_strings<'a>(
        value: &'a Node<Value>,
        directive_name: &Name,
        argument_name: &Name,
        coordinate: &dyn std::fmt::Display,
    ) -> Result<Vec<&'a Node<Value>>, FederationError> {
        let not_coerced = || {
            internal_error!(
                "Argument \"{argument_name}\" of @{directive_name} on \"{coordinate}\" is {}, \
                 which is not a list of lists: it was expected to be coerced before validation",
                value.serialize().no_indent()
            )
        };
        let mut found = Vec::new();
        for alternative in value.as_list().ok_or_else(not_coerced)? {
            found.extend(
                alternative
                    .as_list()
                    .ok_or_else(not_coerced)?
                    .iter()
                    .filter(|item| !matches!(item.as_ref(), Value::String(_))),
            );
        }
        Ok(found)
    }

    /// The value rewritten as a GraphQL string, when that's plausibly what was meant: `admin`
    /// becomes `"admin"`, and `1` becomes `"1"`. Lists and objects have no such rewrite.
    fn quoted(value: &Value) -> Option<String> {
        let text = match value {
            Value::Enum(name) => name.to_string(),
            Value::Int(int) => int.as_str().to_owned(),
            Value::Float(float) => float.as_str().to_owned(),
            Value::Boolean(boolean) => boolean.to_string(),
            _ => return None,
        };
        Some(Value::String(text).serialize().no_indent().to_string())
    }

    fn validate<T: HasAppliedDirectives + std::fmt::Display>(
        position: &T,
        schema: &FederationSchema,
        directive_name: &Name,
        argument_name: &Name,
        errors: &mut MultipleFederationErrors,
    ) -> Result<(), FederationError> {
        for application in position.get_applied_directives(schema, directive_name) {
            let Some(value) = application
                .as_ref()
                .specified_argument_by_name(argument_name)
            else {
                bail!(
                    "Required argument \"{argument_name}\" of @{directive_name} on \"{position}\" was not present"
                );
            };
            let found = non_strings(value, directive_name, argument_name, position)?;
            if found.is_empty() {
                continue;
            }
            errors
                .errors
                .push(SingleFederationError::NonStringAuthRequirement {
                    directive_name: directive_name.to_string(),
                    argument_name: argument_name.to_string(),
                    coordinate: position.to_string(),
                    values: found
                        .iter()
                        .map(|value| NonStringAuthRequirementValue {
                            written: value.serialize().no_indent().to_string(),
                            quoted: quoted(value),
                        })
                        .collect(),
                });
        }
        Ok(())
    }

    let federation_spec = get_federation_spec_definition_from_subgraph(schema)?;
    for (directive, argument_name) in [
        (
            REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC,
            REQUIRES_SCOPES_SCOPES_ARGUMENT_NAME,
        ),
        (POLICY_DIRECTIVE_NAME_IN_SPEC, POLICY_POLICIES_ARGUMENT_NAME),
    ] {
        let Some(directive_name) = federation_spec.directive_name_in_schema(schema, &directive)
        else {
            continue;
        };
        let referencers = schema.referencers().get_directive(&directive_name);
        macro_rules! validate_all {
            ($($positions:ident),*) => {
                $(for position in &referencers.$positions {
                    validate(position, schema, &directive_name, &argument_name, errors)?;
                })*
            };
        }
        validate_all!(
            object_types,
            object_fields,
            interface_types,
            interface_fields,
            scalar_types,
            enum_types
        );
    }
    Ok(())
}

/// Applies GraphQL list input coercion to the `scopes` argument of `@requiresScopes` and the
/// `policies` argument of `@policy` in a subgraph, returning a hint for each application whose
/// value relied on it.
///
/// Those arguments are lists of lists, and GraphQL validation accepts a non-list value for a list
/// type, so `"a"` and `["a", "b"]` are valid ways to write `[["a"]]` and `[["a"], ["b"]]`. Merging
/// reads these values as lists of lists (and copies them into the supergraph for router to do the
/// same), so they are given that nesting here. The hint is because the result is easy to get wrong:
/// `["a", "b"]` reads like one list of requirements, but coerces to two alternatives.
pub(crate) fn coerce_access_control_arguments(
    subgraph_name: &str,
    schema: &mut FederationSchema,
) -> Result<Vec<CompositionHint>, FederationError> {
    let federation_spec = get_federation_spec_definition_from_subgraph(schema)?;

    let mut hints = Vec::new();
    for (directive, argument_name) in [
        (
            REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC,
            REQUIRES_SCOPES_SCOPES_ARGUMENT_NAME,
        ),
        (POLICY_DIRECTIVE_NAME_IN_SPEC, POLICY_POLICIES_ARGUMENT_NAME),
    ] {
        let Some(directive_name) = federation_spec.directive_name_in_schema(schema, &directive)
        else {
            continue;
        };
        // The name is resolved from the spec whether or not the subgraph has the directive, so a
        // subgraph without its definition just isn't using it.
        let Some(definition) = schema.schema().directive_definitions.get(&directive_name) else {
            continue;
        };
        let Some(argument) = definition.argument_by_name(&argument_name) else {
            bail!(
                "Subgraph \"{subgraph_name}\" has no definition of argument \"{argument_name}\" for @{directive_name}"
            );
        };
        let argument_type = argument.ty.as_ref().clone();

        // The positions are copied out of the schema, since it's mutated while going through them.
        let positions: Vec<_> = schema
            .referencers()
            .get_directive(&directive_name)
            .iter()
            .collect();
        for position in positions {
            position.update_directive_arguments(
                schema,
                &directive_name,
                |schema, application| {
                    let schema = schema.schema();
                    // GraphQL validation hasn't run yet, so the subgraph author may have left out the
                    // argument. That's reported by validation afterwards, as is a value that can't be
                    // coerced, so neither is an error here. Nor is giving the argument more than
                    // once, where only the first is looked at.
                    let index = application
                        .arguments
                        .iter()
                        .position(|argument| argument.name == argument_name)?;
                    let written = &application.arguments[index].value;
                    // Besides wrapping non-list values given for list types (which
                    // `coerce_and_validate_schema_values()` deliberately doesn't do for schemas),
                    // `coerce_value()` also turns enum values into strings for the String type and
                    // strings into enum values for enum types, and partially validates the value.
                    // Scopes and policies are custom scalars, which it leaves alone and accepts any
                    // value for, so only the wrapping applies here. It stops at a null given for a
                    // non-null type, which may leave the value partly coerced, but validation
                    // rejects such a value afterwards, so the result is ignored.
                    let mut coerced = written.clone();
                    _ = coerce_value(
                        &schema.types,
                        &mut coerced,
                        &argument_type,
                        &CoerceOptions {
                            coerce_non_list_values_for_list_types: true,
                        },
                    );
                    if coerced == *written {
                        return None;
                    }
                    hints.push(implicitly_coerced_hint(
                        subgraph_name,
                        &position,
                        application,
                        &argument_name,
                        written,
                        &coerced,
                        &schema.sources,
                    ));
                    let mut arguments = application.arguments.clone();
                    arguments[index].make_mut().value = coerced;
                    Some(arguments)
                },
            )?;
        }
    }
    Ok(hints)
}

/// The hint for an application of an access control directive whose argument was `written` as a
/// value that list input coercion turned into `coerced`.
fn implicitly_coerced_hint(
    subgraph_name: &str,
    position: &DirectiveTargetPosition,
    application: &Node<Directive>,
    argument_name: &Name,
    written: &Node<Value>,
    coerced: &Node<Value>,
    sources: &SourceMap,
) -> CompositionHint {
    // Left empty when the application has no source location, rather than made up.
    let locations = application
        .line_column_range(sources)
        .map(|range| SubgraphLocation {
            subgraph: subgraph_name.to_owned(),
            range,
        })
        .into_iter()
        .collect();
    CompositionHint {
        definition: HintCode::ImplicitlyCoercedAccessControlArgument.definition(),
        message: format!(
            "[{subgraph_name}] Argument \"{argument_name}\" of @{directive} on \"{position}\" is \
             {written}, which is not a list of lists, so GraphQL list input coercion makes it \
             {coerced}. In a list of lists, every item of an inner list is required and any \
             one inner list is sufficient, which may not be what the value as written suggests. \
             Write the value as a list of lists instead of relying on coercion.",
            directive = application.name,
            written = written.serialize().no_indent(),
            coerced = coerced.serialize().no_indent(),
        ),
        locations,
    }
}

// need to verify usage of @requires and @fromContext on fields that require authorization
pub(crate) fn validate_transitive_access_control_requirements_in_the_supergraph(
    join_spec_definition: &JoinSpecDefinition,
    subgraph_names_to_join_spec_name: &IndexMap<String, Name>,
    supergraph_schema: &FederationSchema,
    subgraphs: &[Subgraph<Validated>],
    errors: &mut Vec<CompositionError>,
) -> Result<(), FederationError> {
    let mut fields_with_requires: IndexSet<ObjectOrInterfaceFieldDefinitionPosition> =
        Default::default();
    let mut fields_with_from_context: IndexSet<ObjectOrInterfaceFieldDefinitionPosition> =
        Default::default();
    // first we capture locations where @requires and @fromContext is applied as those will be
    // converted to arguments to @join__field in the supergraph
    for subgraph in subgraphs.iter() {
        let requires_directive_name = &subgraph
            .metadata()
            .federation_spec_definition()
            .requires_directive_definition(subgraph.schema())?
            .name;
        let requires_referencers = subgraph
            .schema()
            .referencers
            .get_directive(requires_directive_name);
        // @requires should only be present in the subgraphs on the object fields
        // but in the supergraph it could be either on object field or interface (object) field
        for field in &requires_referencers.object_fields {
            fields_with_requires.insert(
                ObjectOrInterfaceTypeDefinitionPosition::try_from(
                    supergraph_schema.get_type(&field.type_name)?,
                )?
                .field(field.field_name.clone()),
            );
        }

        let from_context_directive = subgraph.metadata()
            .federation_spec_definition()
            .try_directive_definition(
                subgraph.schema(),
                &crate::link::federation_spec_definition::FEDERATION_FROM_CONTEXT_DIRECTIVE_NAME_IN_SPEC
            );
        if let Some(from_context_directive) = from_context_directive {
            let from_context_referencers = subgraph
                .schema()
                .referencers()
                .get_directive(&from_context_directive.name);
            // @fromContext should only be present in the subgraphs on the object field arguments
            // but in the supergraph it can be either on object field or interface (object) field
            for argument in &from_context_referencers.object_field_arguments {
                fields_with_from_context.insert(
                    ObjectOrInterfaceTypeDefinitionPosition::try_from(
                        supergraph_schema.get_type(&argument.type_name)?,
                    )?
                    .field(argument.field_name.clone()),
                );
            }
        }
    }

    let mut validator = AccessControlValidator::new(
        supergraph_schema,
        join_spec_definition,
        subgraph_names_to_join_spec_name,
    )?;
    // Checking implementations assumes that each implementation has every field of its interfaces.
    // If merge validation already reported errors, that may not hold, and composition fails anyway.
    // GraphQL validation of the supergraph runs later, so no errors here doesn't mean the
    // supergraph is valid.
    validator.merge_reported_errors = !errors.is_empty();
    for requires_coordinate in fields_with_requires {
        errors.extend(validator.validate_requires(requires_coordinate)?);
    }
    for context_coordinate in fields_with_from_context {
        errors.extend(validator.validate_from_context(context_coordinate)?);
    }
    Ok(())
}

struct AccessControlValidator<'validator> {
    valid_schema: ValidFederationSchema,
    join_spec_names_to_subgraph_names: IndexMap<Name, String>,
    join_spec_definition: &'validator JoinSpecDefinition,
    join_field_directive_name: Name,
    authenticated_directive_name: Option<Name>,
    requires_scopes_directive_name: Option<Name>,
    policy_directive_name: Option<Name>,
    contexts: IndexMap<String, IndexSet<Name>>,
    /// Whether merge validation reported errors before this check. When true, implementations of
    /// interface fields aren't checked.
    merge_reported_errors: bool,
}

impl<'validator> AccessControlValidator<'validator> {
    fn new(
        supergraph_schema: &FederationSchema,
        join_spec_definition: &'validator JoinSpecDefinition,
        subgraph_names_to_join_spec_name: &IndexMap<String, Name>,
    ) -> Result<Self, FederationError> {
        let valid_schema = ValidFederationSchema::new_assume_valid(supergraph_schema.clone())
            .map_err(|(_, err)| err)?;
        let join_spec_names_to_subgraph_names: IndexMap<Name, String> =
            subgraph_names_to_join_spec_name
                .iter()
                .map(|(k, v)| (v.clone(), k.clone()))
                .collect();
        let join_field_directive_name = join_spec_definition
            .field_directive_definition(supergraph_schema)?
            .name
            .clone();

        let Some(links_metadata) = supergraph_schema.metadata() else {
            bail!("Missing links metadata in supergraph schema");
        };

        // TODO could this be passed from merger?
        let authenticated_directive_name = links_metadata
            .for_identity(&Identity::authenticated_identity())
            .and_then(|authenticated_spec| {
                AUTHENTICATED_VERSIONS
                    .find(&authenticated_spec.url.version)
                    .and_then(|authenticated_definition| {
                        authenticated_definition.directive_name_in_schema(
                            supergraph_schema,
                            &AUTHENTICATED_DIRECTIVE_NAME_IN_SPEC,
                        )
                    })
            });
        let requires_scopes_directive_name = links_metadata
            .for_identity(&Identity::requires_scopes_identity())
            .and_then(|requires_scopes_spec| {
                REQUIRES_SCOPES_VERSIONS
                    .find(&requires_scopes_spec.url.version)
                    .and_then(|requires_scopes_definition| {
                        requires_scopes_definition.directive_name_in_schema(
                            supergraph_schema,
                            &REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC,
                        )
                    })
            });
        let policy_directive_name = links_metadata
            .for_identity(&Identity::policy_identity())
            .and_then(|policy_spec| {
                POLICY_VERSIONS
                    .find(&policy_spec.url.version)
                    .and_then(|policy_definition| {
                        policy_definition.directive_name_in_schema(
                            supergraph_schema,
                            &POLICY_DIRECTIVE_NAME_IN_SPEC,
                        )
                    })
            });

        let mut contexts: IndexMap<String, IndexSet<Name>> = IndexMap::default();
        if let Some(context_spec_definition) = links_metadata
            .for_identity(&Identity::context_identity())
            .and_then(|context_spec| CONTEXT_VERSIONS.find(&context_spec.url.version))
            && let Some(context_directive_name) = context_spec_definition
                .directive_name_in_schema(supergraph_schema, &CONTEXT_DIRECTIVE_NAME)
        {
            let references = supergraph_schema
                .referencers
                .get_directive(&context_directive_name);
            for composite_type in references.composite_type_positions() {
                for context_directive in composite_type
                    .get_applied_directives(supergraph_schema, &context_directive_name)
                {
                    let context_name = context_spec_definition
                        .context_directive_arguments(context_directive)?
                        .name;
                    contexts
                        .entry(context_name.to_string())
                        .or_default()
                        .insert(composite_type.type_name().clone());
                }
            }
        }

        Ok(Self {
            valid_schema,
            join_spec_names_to_subgraph_names,
            join_spec_definition,
            join_field_directive_name,
            authenticated_directive_name,
            requires_scopes_directive_name,
            policy_directive_name,
            contexts,
            merge_reported_errors: false,
        })
    }

    pub(crate) fn validate_requires(
        &self,
        requires_position: ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Vec<CompositionError>, FederationError> {
        let mut errors = self.validate_requires_on(&requires_position, &requires_position)?;
        // Composition already fails, so skip the implementations to avoid repeating the error.
        if !errors.is_empty() {
            return Ok(errors);
        }
        for implementation_position in self.implementation_positions(&requires_position)? {
            errors.extend(self.validate_requires_on(&requires_position, &implementation_position)?);
        }
        Ok(errors)
    }

    /// Verifies the `@requires` selections of `requires_position` against the auth requirements of
    /// `auth_position`, which is either `requires_position` itself or one of its implementations.
    fn validate_requires_on(
        &self,
        requires_position: &ObjectOrInterfaceFieldDefinitionPosition,
        auth_position: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Vec<CompositionError>, FederationError> {
        let auth_requirements_on_requires = self.calculate_auth_requirements_to_verify(
            requires_position,
            auth_position,
            &REQUIRES_DIRECTIVE_NAME,
        )?;
        let join_directives_on_requires = requires_position
            .get_applied_directives(&self.valid_schema.schema, &self.join_field_directive_name);
        let mut errors = vec![];
        for join_directive_on_requires in &join_directives_on_requires {
            let join_field_args = &self
                .join_spec_definition
                .field_directive_arguments(join_directive_on_requires)?;
            if let Some(requires_field_set) = join_field_args.requires {
                let parsed_field_set = parse_field_set(
                    &self.valid_schema,
                    requires_position.type_name().into(),
                    requires_field_set,
                    false,
                )?;
                // Narrow the selections onto `auth_position`'s type, as the query planner does, so
                // they resolve to the fields actually read for it. On an object type, a fragment
                // such as `... on Node` can't narrow it further, so it's removed instead of being
                // checked against the interface, whose auth combines all implementations.
                // Fragments that can't apply (e.g. under a field whose type an implementation
                // narrows) are dropped.
                //
                // Narrowing can fail when the supergraph is invalid in a way that's only reported
                // later, e.g. an implementation field whose type isn't a subtype of the interface
                // field's. The selection is then checked as parsed, against the interface's fields,
                // whose auth combines the implementations', instead of failing with an internal
                // error or being skipped. If that check passes, composition goes on to report the
                // validation error.
                let field_set = match parsed_field_set.flatten_unnecessary_fragments(
                    &auth_position.parent().into(),
                    &self.valid_schema,
                ) {
                    Ok(narrowed_field_set) => narrowed_field_set,
                    Err(_) => parsed_field_set,
                };
                if let Err(e) = self.verify_auth_requirements_on_selection_set(
                    &field_set,
                    &auth_requirements_on_requires,
                ) {
                    errors.extend(
                        self.enhance_error_message_with_subgraph_info(e, &join_field_args.graph),
                    );
                };
            }
        }
        Ok(errors)
    }

    pub(crate) fn validate_from_context(
        &self,
        context_position: ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Vec<CompositionError>, FederationError> {
        let mut errors = self.validate_from_context_on(&context_position, &context_position)?;
        // Composition already fails, so skip the implementations to avoid repeating the error.
        if !errors.is_empty() {
            return Ok(errors);
        }
        for implementation_position in self.implementation_positions(&context_position)? {
            errors.extend(
                self.validate_from_context_on(&context_position, &implementation_position)?,
            );
        }
        Ok(errors)
    }

    /// Verifies the `@fromContext` selections of `context_position` against the auth requirements
    /// of `auth_position`, which is either `context_position` itself or one of its implementations.
    fn validate_from_context_on(
        &self,
        context_position: &ObjectOrInterfaceFieldDefinitionPosition,
        auth_position: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Vec<CompositionError>, FederationError> {
        let auth_requirements_on_context = self.calculate_auth_requirements_to_verify(
            context_position,
            auth_position,
            &FROM_CONTEXT_DIRECTIVE_NAME,
        )?;
        let join_directives_on_from_context = context_position
            .get_applied_directives(&self.valid_schema.schema, &self.join_field_directive_name);
        let mut errors = vec![];
        for join_directive_on_from_context in join_directives_on_from_context {
            let join_field_args = &self
                .join_spec_definition
                .field_directive_arguments(join_directive_on_from_context)?;
            if let Some(context_arguments) = &join_field_args.context_arguments {
                for context_arg in context_arguments {
                    if let Some(target_type_names) = self.contexts.get(context_arg.context) {
                        // we need to verify against all possible contexts
                        for target_type_name in target_type_names {
                            let target_type = self.valid_schema.get_type(target_type_name)?;
                            let target_type_auth_requirements =
                                self.read_auth_requirements_from_element(&target_type)?;
                            if !auth_requirements_on_context
                                .satisfies(&target_type_auth_requirements)
                            {
                                let error =
                                    SingleFederationError::MissingTransitiveAuthRequirements {
                                        message: format!(
                                            "{} does not specify necessary @authenticated, @requiresScopes and/or @policy auth requirements to access the transitive data in context {} from @fromContext selection set.",
                                            auth_requirements_on_context.describe_field(),
                                            context_arg.context
                                        ),
                                    };
                                errors.extend(self.enhance_error_message_with_subgraph_info(
                                    error,
                                    &join_field_args.graph,
                                ));
                            } else {
                                let context_selection_set = parse_field_set(
                                    &self.valid_schema,
                                    target_type.type_name().into(),
                                    context_arg.selection,
                                    false,
                                )?;
                                if let Err(e) = self.verify_auth_requirements_on_selection_set(
                                    &context_selection_set,
                                    &auth_requirements_on_context,
                                ) {
                                    errors.extend(self.enhance_error_message_with_subgraph_info(
                                        e,
                                        &join_field_args.graph,
                                    ));
                                };
                            }
                        }
                    } else {
                        bail!(
                            "Requested @context \"{}\" does not exist in the schema",
                            context_arg.context
                        );
                    }
                }
            }
        }
        Ok(errors)
    }

    /// Returns the field of each implementation when `position` is an interface field, and nothing
    /// otherwise.
    ///
    /// In the supergraph, an `@interfaceObject` field with `@requires` or `@fromContext` is an
    /// interface field, but clients reach it through the implementations. An interface's
    /// type-level auth can come from only some implementations, or combine theirs, so passing the
    /// check on the interface field doesn't mean each implementation's requirements cover the
    /// transitive data.
    fn implementation_positions(
        &self,
        position: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Vec<ObjectOrInterfaceFieldDefinitionPosition>, FederationError> {
        let ObjectOrInterfaceFieldDefinitionPosition::Interface(interface_field) = position else {
            return Ok(vec![]);
        };
        if self.merge_reported_errors {
            return Ok(vec![]);
        }
        Ok(self
            .valid_schema
            .possible_runtime_types(interface_field.parent().into())?
            .into_iter()
            .map(|object_type| object_type.field(interface_field.field_name.clone()).into())
            .collect())
    }

    /// Calculates the auth requirements of `target_position`, which is either `reported_position`
    /// or one of its implementations. Errors name `reported_position`, the field that the user
    /// wrote, and the implementation when it differs.
    fn calculate_auth_requirements_to_verify(
        &self,
        reported_position: &ObjectOrInterfaceFieldDefinitionPosition,
        target_position: &ObjectOrInterfaceFieldDefinitionPosition,
        target_directive: &Name,
    ) -> Result<AuthRequirements, FederationError> {
        let requires_authenticated =
            self.authenticated_directive_name
                .as_ref()
                .is_some_and(|directive_name| {
                    let is_field_authenticated = !target_position
                        .get_applied_directives(&self.valid_schema.schema, directive_name)
                        .is_empty();
                    let is_type_authenticated = !target_position
                        .parent()
                        .get_applied_directives(&self.valid_schema.schema, directive_name)
                        .is_empty();
                    is_field_authenticated || is_type_authenticated
                });
        let required_scopes: Option<BTreeSet<BTreeSet<String>>> = self
            .requires_scopes_directive_name
            .as_ref()
            .map(|directive_name| {
                calculate_disjunction_value(
                    target_position,
                    &self.valid_schema.schema,
                    directive_name,
                    &REQUIRES_SCOPES_SCOPES_ARGUMENT_NAME,
                )
            })
            .transpose()?
            .flatten();
        let required_policies: Option<BTreeSet<BTreeSet<String>>> = self
            .policy_directive_name
            .as_ref()
            .map(|directive_name| {
                calculate_disjunction_value(
                    target_position,
                    &self.valid_schema.schema,
                    directive_name,
                    &POLICY_POLICIES_ARGUMENT_NAME,
                )
            })
            .transpose()?
            .flatten();
        Ok(AuthRequirements {
            field_coordinate: reported_position.to_string(),
            implementation: (target_position != reported_position)
                .then(|| target_position.type_name().clone()),
            directive: target_directive.clone(),
            requirements: AuthRequirementsOnElement {
                is_authenticated: requires_authenticated,
                policies: required_policies,
                scopes: required_scopes,
            },
        })
    }

    fn verify_auth_requirements_on_selection_set(
        &self,
        selection_set: &SelectionSet,
        auth_requirements: &AuthRequirements,
    ) -> Result<(), FederationError> {
        for selection in selection_set.selections.values() {
            match selection {
                Selection::Field(field_selection) => {
                    self.verify_auth_on_field_selection(field_selection, auth_requirements)?;
                    if let Some(field_subselection) = &field_selection.selection_set {
                        self.verify_auth_requirements_on_selection_set(
                            field_subselection,
                            auth_requirements,
                        )?;
                    }
                }
                Selection::InlineFragment(inline_selection) => {
                    if let Some(condition) =
                        &inline_selection.inline_fragment.type_condition_position
                    {
                        self.verify_auth_on_type_condition(condition, auth_requirements)?;
                    }
                    self.verify_auth_requirements_on_selection_set(
                        &inline_selection.selection_set,
                        auth_requirements,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn verify_auth_on_field_selection(
        &self,
        field_selection: &FieldSelection,
        auth_requirements: &AuthRequirements,
    ) -> Result<(), FederationError> {
        let field_position = &field_selection.field.field_position;
        let field_reqs = self.read_auth_requirements_from_element(field_position)?;

        let field_return_type_position = field_selection.field.output_base_type()?;
        let field_return_type_reqs =
            self.read_auth_requirements_from_element(&field_return_type_position)?;

        if !auth_requirements.satisfies(&field_reqs)
            || !auth_requirements.satisfies(&field_return_type_reqs)
        {
            Err(FederationError::SingleFederationError(
                SingleFederationError::MissingTransitiveAuthRequirements {
                    message: format!(
                        "{} does not specify necessary @authenticated, @requiresScopes and/or @policy auth requirements to access the transitive field \"{field_position}\" data from @{} selection set.",
                        auth_requirements.describe_field(),
                        auth_requirements.directive
                    ),
                },
            ))
        } else {
            Ok(())
        }
    }

    fn verify_auth_on_type_condition(
        &self,
        condition_position: &CompositeTypeDefinitionPosition,
        auth_requirements: &AuthRequirements,
    ) -> Result<(), FederationError> {
        let condition_reqs = self.read_auth_requirements_from_element(condition_position)?;
        if !auth_requirements.satisfies(&condition_reqs) {
            Err(FederationError::SingleFederationError(
                SingleFederationError::MissingTransitiveAuthRequirements {
                    message: format!(
                        "{} does not specify necessary @authenticated, @requiresScopes and/or @policy auth requirements to access the transitive data in inline fragment type condition \"{condition_position}\" from @{} selection set.",
                        auth_requirements.describe_field(),
                        auth_requirements.directive
                    ),
                },
            ))
        } else {
            Ok(())
        }
    }

    fn read_auth_requirements_from_element<T: HasAppliedDirectives>(
        &self,
        element: &T,
    ) -> Result<Option<AuthRequirementsOnElement>, FederationError> {
        let requires_authenticated =
            self.authenticated_directive_name
                .as_ref()
                .is_some_and(|directive_name| {
                    !element
                        .get_applied_directives(&self.valid_schema.schema, directive_name)
                        .is_empty()
                });
        let required_scopes: Option<BTreeSet<BTreeSet<String>>> = self
            .requires_scopes_directive_name
            .as_ref()
            .map(|directive_name| {
                parse_optional_disjunction_value_from_element(
                    element,
                    &self.valid_schema.schema,
                    directive_name,
                    &REQUIRES_SCOPES_SCOPES_ARGUMENT_NAME,
                )
            })
            .transpose()?
            .flatten();
        let required_policies: Option<BTreeSet<BTreeSet<String>>> = self
            .policy_directive_name
            .as_ref()
            .map(|directive_name| {
                parse_optional_disjunction_value_from_element(
                    element,
                    &self.valid_schema.schema,
                    directive_name,
                    &POLICY_POLICIES_ARGUMENT_NAME,
                )
            })
            .transpose()?
            .flatten();
        if requires_authenticated || required_scopes.is_some() || required_policies.is_some() {
            Ok(Some(AuthRequirementsOnElement {
                is_authenticated: requires_authenticated,
                scopes: required_scopes,
                policies: required_policies,
            }))
        } else {
            Ok(None)
        }
    }

    fn enhance_error_message_with_subgraph_info(
        &self,
        error: impl Into<FederationError>,
        target_subgraph: &Option<Name>,
    ) -> Vec<CompositionError> {
        if let Some(subgraph_name) = target_subgraph
            .as_ref()
            .and_then(|s| self.join_spec_names_to_subgraph_names.get(s))
        {
            let subgraph_error = SubgraphError::new_without_locations(subgraph_name, error.into());
            subgraph_error.to_composition_errors().collect()
        } else {
            // should only ever be a SingleFederationError but just in case....
            error
                .into()
                .into_errors()
                .iter()
                .map(|e| CompositionError::MergeValidationError { error: e.clone() })
                .collect()
        }
    }
}

fn calculate_disjunction_value(
    position: &ObjectOrInterfaceFieldDefinitionPosition,
    schema: &FederationSchema,
    directive_name: &Name,
    argument_name: &Name,
) -> Result<Option<BTreeSet<BTreeSet<String>>>, FederationError> {
    let mut to_merge = vec![];
    if let Some(val) = position
        .get_applied_directives(schema, directive_name)
        .first()
        .map(|directive| read_disjunction_argument_value(argument_name, directive))
        .transpose()?
    {
        to_merge.push(val.clone());
    }
    if let Some(val) = position
        .parent()
        .get_applied_directives(schema, directive_name)
        .first()
        .map(|directive| read_disjunction_argument_value(argument_name, directive))
        .transpose()?
    {
        to_merge.push(val.clone());
    }

    if to_merge.is_empty() {
        Ok(None)
    } else {
        let merged = dnf_conjunction(&to_merge);
        Ok(Some(parse_disjunction_value(&merged)))
    }
}

fn parse_optional_disjunction_value_from_element<T: HasAppliedDirectives>(
    element: &T,
    schema: &FederationSchema,
    directive_name: &Name,
    argument_name: &Name,
) -> Result<Option<BTreeSet<BTreeSet<String>>>, FederationError> {
    Ok(element
        .get_applied_directives(schema, directive_name)
        .first()
        .map(|directive| read_disjunction_argument_value(argument_name, directive.as_ref()))
        .transpose()?
        .map(parse_disjunction_value))
}

fn read_disjunction_argument_value<'directive>(
    argument_name: &Name,
    application: &'directive Directive,
) -> Result<&'directive Value, FederationError> {
    application
        .specified_argument_by_name(argument_name)
        .ok_or_else(|| {
            internal_error!(
                "Required argument \"{argument_name}\" of directive \"@{}\" was not present.",
                application.name
            )
        })
        .map(|v| v.as_ref())
}

fn parse_disjunction_value(value: &Value) -> BTreeSet<BTreeSet<String>> {
    value
        .as_list()
        .map(|disjunctions| {
            disjunctions
                .iter()
                .map(|d| {
                    d.as_ref()
                        .as_list()
                        .map_or_else(BTreeSet::default, |conjunctions| {
                            conjunctions.iter().map(|c| c.to_string()).collect()
                        })
                })
                .collect::<BTreeSet<BTreeSet<String>>>()
        })
        // Normally for DNF, you'd consider [] to be always false and [[]] to be always true,
        // and code that uses any()/all() needs no special-casing to work with these
        // definitions. However, router special-cases [] to also mean true, and so if we're
        // about to do any evaluation on DNFs, we need to do these conversions beforehand.
        .filter(|dnf| !dnf.is_empty())
        .unwrap_or_else(|| EMPTY_DNF_SET.clone())
}

static EMPTY_DNF_SET: LazyLock<BTreeSet<BTreeSet<String>>> = LazyLock::new(|| {
    let mut set = BTreeSet::new();
    set.insert(BTreeSet::default());
    set
});

#[derive(Debug)]
struct AuthRequirements {
    /// The field with `@requires` or `@fromContext`, as the user wrote it.
    field_coordinate: String,
    /// The implementation whose requirements are verified, when the field is an `@interfaceObject`
    /// field checked on one of the implementations it stands in for.
    implementation: Option<Name>,
    directive: Name,
    requirements: AuthRequirementsOnElement,
}

impl AuthRequirements {
    /// Describes the field for error messages, e.g. `Field "Node.leaked" (via implementation
    /// "PublicUser")`.
    fn describe_field(&self) -> String {
        match &self.implementation {
            Some(implementation) => format!(
                "Field \"{}\" (via implementation \"{implementation}\")",
                self.field_coordinate
            ),
            None => format!("Field \"{}\"", self.field_coordinate),
        }
    }

    fn satisfies(&self, other: &Option<AuthRequirementsOnElement>) -> bool {
        // auth requirements on element have to be an implication of type + field requirements
        other
            .as_ref()
            .is_none_or(|o| self.requirements.satisfies(o))
    }
}

#[derive(Clone, Debug)]
struct AuthRequirementsOnElement {
    is_authenticated: bool,
    scopes: Option<BTreeSet<BTreeSet<String>>>,
    policies: Option<BTreeSet<BTreeSet<String>>>,
}

impl AuthRequirementsOnElement {
    fn satisfies(&self, other: &AuthRequirementsOnElement) -> bool {
        let authenticated_satisfied = self.is_authenticated || !other.is_authenticated;
        let scopes_satisfied =
            AuthRequirementsOnElement::is_implication(&self.scopes, &other.scopes);
        let policies_satisfied =
            AuthRequirementsOnElement::is_implication(&self.policies, &other.policies);
        authenticated_satisfied && scopes_satisfied && policies_satisfied
    }

    // Whether the left DNF expression materially implies the right one.
    // See: https://en.wikipedia.org/wiki/Material_conditional
    fn is_implication(
        first: &Option<BTreeSet<BTreeSet<String>>>,
        second: &Option<BTreeSet<BTreeSet<String>>>,
    ) -> bool {
        // No requirements are the same as requirements that are always true.
        let first_normalized = first.as_ref().unwrap_or_else(|| &EMPTY_DNF_SET);
        let second_normalized = second.as_ref().unwrap_or_else(|| &EMPTY_DNF_SET);

        // outer elements follow OR rules so we need all conditions to match as we don't know which one will be provided at runtime
        first_normalized.iter().all(|first_inner| {
            second_normalized.iter().any(|second_inner| {
                // inner elements follow AND rules which means that
                // ALL elements from second_inner has to be present in the first_inner
                first_inner.is_superset(second_inner)
            })
        })
    }
}
