mod composite;
mod join_directive;
mod subgraph;

use std::fmt::Write;
use std::ops::Deref;
use std::ops::Not;
use std::sync::Arc;
use std::sync::LazyLock;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast::FieldDefinition;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::executable;
use apollo_compiler::executable::FieldSet;
use apollo_compiler::name;
use apollo_compiler::schema::DirectiveDefinition;
use apollo_compiler::schema::DirectiveList;
use apollo_compiler::schema::DirectiveLocation;
use apollo_compiler::schema::EnumType;
use apollo_compiler::schema::EnumValueDefinition;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::ExtensionId;
use apollo_compiler::schema::InputObjectType;
use apollo_compiler::schema::InputValueDefinition;
use apollo_compiler::schema::InterfaceType;
use apollo_compiler::schema::NamedType;
use apollo_compiler::schema::ObjectType;
use apollo_compiler::schema::ScalarType;
use apollo_compiler::schema::Type;
use apollo_compiler::schema::UnionType;
use apollo_compiler::validation::Valid;
use itertools::Itertools;
use time::OffsetDateTime;

use self::subgraph::FederationSubgraph;
use self::subgraph::FederationSubgraphs;
pub use self::subgraph::ValidFederationSubgraph;
pub use self::subgraph::ValidFederationSubgraphs;
use crate::ApiSchemaOptions;
use crate::api_schema;
use crate::compat::coerce_and_validate_schema_values;
use crate::error::FederationError;
use crate::error::Locations;
use crate::error::MultipleFederationErrors;
use crate::error::SingleFederationError;
use crate::link::context_spec_definition::ContextSpecDefinition;
use crate::link::cost_spec_definition::CostSpecDefinition;
use crate::link::federation_spec_definition::FEDERATION_VERSIONS;
use crate::link::federation_spec_definition::FederationSpecDefinition;
use crate::link::federation_spec_definition::get_federation_spec_definition_from_subgraph;
use crate::link::join_spec_definition::ContextArgument;
use crate::link::join_spec_definition::FieldDirectiveArguments;
use crate::link::join_spec_definition::JoinSpecDefinition;
use crate::link::join_spec_definition::TypeDirectiveArguments;
use crate::link::spec::Identity;
use crate::link::spec::Version;
use crate::link::spec_definition::SpecDefinition;
use crate::schema::FederationSchema;
use crate::schema::ValidFederationSchema;
use crate::schema::field_set::FieldSetValidation;
use crate::schema::field_set::parse_field_set_without_normalization;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::DirectiveDefinitionPosition;
use crate::schema::position::EnumTypeDefinitionPosition;
use crate::schema::position::FieldDefinitionPosition;
use crate::schema::position::InputObjectFieldDefinitionPosition;
use crate::schema::position::InputObjectTypeDefinitionPosition;
use crate::schema::position::InterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;
use crate::schema::position::SchemaRootDefinitionPosition;
use crate::schema::position::TypeDefinitionPosition;
use crate::schema::position::UnionTypeDefinitionPosition;
use crate::schema::position::is_graphql_reserved_name;
use crate::schema::type_and_directive_specification::FieldSpecification;
use crate::schema::type_and_directive_specification::ObjectTypeSpecification;
use crate::schema::type_and_directive_specification::ScalarTypeSpecification;
use crate::schema::type_and_directive_specification::TypeAndDirectiveSpecification;
use crate::schema::type_and_directive_specification::UnionTypeSpecification;
use crate::subgraph::typestate::new_empty_federation_2_subgraph_schema;
use crate::utils::FallibleIterator;
use crate::utils::field_selections;

#[derive(Debug)]
pub struct Supergraph<S> {
    state: S,
}

impl Supergraph<Merged> {
    pub fn with_hints(schema: ValidFederationSchema, hints: Vec<CompositionHint>) -> Self {
        Self {
            state: Merged { schema, hints },
        }
    }

    pub fn parse(schema_str: &str) -> Result<Self, FederationError> {
        let mut schema = Schema::parse(schema_str, "schema.graphql")?;
        coerce_and_validate_schema_values(&mut schema)?;
        let schema = schema.validate()?;
        Ok(Self {
            state: Merged {
                schema: ValidFederationSchema::new(schema)?,
                hints: vec![],
            },
        })
    }

    pub fn assume_satisfiable(self) -> Supergraph<Satisfiable> {
        Supergraph::new(self.state.schema, vec![])
    }

    /// Supergraph schema
    pub fn schema(&self) -> &ValidFederationSchema {
        &self.state.schema
    }

    pub fn hints(&self) -> &Vec<CompositionHint> {
        &self.state.hints
    }

    pub fn hints_mut(&mut self) -> &mut Vec<CompositionHint> {
        &mut self.state.hints
    }
}

impl Supergraph<Satisfiable> {
    pub fn new(schema: ValidFederationSchema, hints: Vec<CompositionHint>) -> Self {
        Supergraph {
            state: Satisfiable {
                schema,
                // TODO: These fields aren't computed by satisfiability (and instead by query
                // planning). Not sure why they're here, but we should check if we need them, and
                // if we do, compute them.
                metadata: SupergraphMetadata {
                    interface_types_with_interface_objects: Default::default(),
                    abstract_types_with_inconsistent_runtime_types: Default::default(),
                },
                hints,
            },
        }
    }

    /// Generates an API Schema from this supergraph schema. The API Schema represents the combined
    /// API of the supergraph that's visible to end users.
    pub fn to_api_schema(
        &self,
        options: ApiSchemaOptions,
    ) -> Result<ValidFederationSchema, FederationError> {
        api_schema::to_api_schema(self.state.schema.clone(), options)
    }

    /// Supergraph schema
    pub fn schema(&self) -> &ValidFederationSchema {
        &self.state.schema
    }

    pub fn metadata(&self) -> &SupergraphMetadata {
        &self.state.metadata
    }

    pub fn hints(&self) -> &Vec<CompositionHint> {
        &self.state.hints
    }

    pub fn hints_mut(&mut self) -> &mut Vec<CompositionHint> {
        &mut self.state.hints
    }
}

#[derive(Clone, Debug)]
pub struct Merged {
    schema: ValidFederationSchema,
    hints: Vec<CompositionHint>,
}

#[derive(Clone, Debug)]
pub struct Satisfiable {
    schema: ValidFederationSchema,
    metadata: SupergraphMetadata,
    hints: Vec<CompositionHint>,
}

#[derive(Clone, Debug)]
#[allow(unused)]
#[allow(unreachable_pub)]
pub struct SupergraphMetadata {
    /// A set of the names of interface types for which at least one subgraph use an
    /// @interfaceObject to abstract that interface.
    interface_types_with_interface_objects: IndexSet<InterfaceTypeDefinitionPosition>,
    /// A set of the names of interface or union types that have inconsistent "runtime types" across
    /// subgraphs.
    abstract_types_with_inconsistent_runtime_types: IndexSet<Name>,
}

pub use crate::merger::hints::HintCode;

// TODO this should be expanded as needed
//  @see apollo-federation-types BuildMessage for what is currently used by rover
#[derive(Clone, Debug)]
pub struct CompositionHint {
    pub definition: &'static HintCodeDefinition,
    pub message: String,
    pub locations: Locations,
}

impl CompositionHint {
    pub fn code(&self) -> &str {
        self.definition.code()
    }

    pub fn level(&self) -> &HintLevel {
        self.definition.level()
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Variants are declared from least to most severe so the derived ordering can be used as a
/// threshold, e.g. `level >= HintLevel::Info`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HintLevel {
    #[default]
    Debug,
    Info,
    Warn,
}

impl HintLevel {
    pub fn name(&self) -> &'static str {
        match self {
            HintLevel::Warn => "WARN",
            HintLevel::Info => "INFO",
            HintLevel::Debug => "DEBUG",
        }
    }
}

#[derive(Clone, Debug)]
pub struct HintCodeDefinition {
    code: String,
    level: HintLevel,
    description: String,
}

impl HintCodeDefinition {
    pub(crate) fn new(
        code: impl Into<String>,
        level: HintLevel,
        description: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            level,
            description: description.into(),
        }
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn level(&self) -> &HintLevel {
        &self.level
    }

    pub fn description(&self) -> &str {
        &self.description
    }
}

/// The oldest join spec version that can be extracted into subgraphs. Older versions are rejected
/// with [`SingleFederationError::UnsupportedFederationVersion`].
const MIN_SUPPORTED_JOIN_VERSION: Version = Version { major: 0, minor: 3 };

/// Assumes the given schema has been validated.
///
/// TODO: A lot of common data gets passed around in the functions called by this one, considering
/// making an e.g. ExtractSubgraphs struct to contain the data.
pub(crate) fn extract_subgraphs_from_supergraph(
    supergraph_schema: &FederationSchema,
    validate_extracted_subgraphs: Option<bool>,
) -> Result<ValidFederationSubgraphs, FederationError> {
    let validate_extracted_subgraphs = validate_extracted_subgraphs.unwrap_or(true);
    let validate_default_values = supergraph_schema.schema().validate_default_values;
    let (link_spec_definition, join_spec_definition, context_spec_definition) =
        crate::validate_supergraph_for_query_planning(supergraph_schema)?;
    let join_version = join_spec_definition.version();
    let is_fed_1 = *join_version == Version { major: 0, minor: 1 };
    let composite_graphs = composite::composite_graphs(supergraph_schema, join_spec_definition)?;
    let (mut subgraphs, federation_spec_definitions, graph_enum_value_name_to_subgraph_name) =
        collect_empty_subgraphs(
            supergraph_schema,
            join_spec_definition,
            validate_default_values,
        )?;

    let filtered_types: Vec<_> = supergraph_schema
        .get_types()
        .fallible_filter(|type_definition_position| {
            join_spec_definition
                .is_spec_type_name(supergraph_schema, type_definition_position.type_name())
                .map(Not::not)
        })
        .and_then_filter(|type_definition_position| {
            link_spec_definition
                .is_spec_type_name(supergraph_schema, type_definition_position.type_name())
                .map(Not::not)
        })
        .try_collect()?;
    if is_fed_1 {
        let unsupported = SingleFederationError::UnsupportedFederationVersion {
            message: String::from(
                "Supergraphs composed with federation version 1 are not supported. Please recompose your supergraph with federation version 2 or greater",
            ),
        };
        return Err(unsupported.into());
    } else if *join_version < MIN_SUPPORTED_JOIN_VERSION {
        let unsupported = SingleFederationError::UnsupportedFederationVersion {
            message: format!(
                "Supergraphs using join spec v{join_version} are not supported (minimum supported version is v{MIN_SUPPORTED_JOIN_VERSION}). Please recompose your supergraph with federation version 2.3 or greater",
            ),
        };
        return Err(unsupported.into());
    } else {
        extract_subgraphs_from_fed_2_supergraph(
            supergraph_schema,
            &mut subgraphs,
            &graph_enum_value_name_to_subgraph_name,
            &federation_spec_definitions,
            join_spec_definition,
            context_spec_definition,
            &filtered_types,
            &composite_graphs,
        )?;
    }

    let mut valid_subgraphs = ValidFederationSubgraphs::new();
    for (_, mut subgraph) in subgraphs {
        let valid_subgraph_schema = if validate_extracted_subgraphs {
            match subgraph.schema.validate_or_return_self() {
                Ok(schema) => schema,
                Err((schema, error)) => {
                    subgraph.schema = schema;
                    if is_fed_1 {
                        let message = String::from(
                            "Supergraphs composed with federation version 1 are not supported. Please recompose your supergraph with federation version 2 or greater",
                        );
                        return Err(SingleFederationError::UnsupportedFederationVersion {
                            message,
                        }
                        .into());
                    } else {
                        let mut message = format!(
                            "Unexpected error extracting {} from the supergraph: this is either a bug, or the supergraph has been corrupted.\n\nDetails:\n{error}",
                            subgraph.name,
                        );
                        maybe_dump_subgraph_schema(subgraph, &mut message);
                        return Err(
                            SingleFederationError::InvalidFederationSupergraph { message }.into(),
                        );
                    }
                }
            }
        } else {
            // We ignore the result here, since we're just looking to coerce here (note that
            // `validate_or_return_self()` will call `coerce_and_validate_schema_values()` and not
            // ignore the result).
            let _ = coerce_and_validate_schema_values(subgraph.schema.schema_mut());
            subgraph.schema.assume_valid()?
        };
        valid_subgraphs.add(ValidFederationSubgraph {
            name: subgraph.name,
            url: subgraph.url,
            schema: valid_subgraph_schema,
        })?;
    }

    Ok(valid_subgraphs)
}

type CollectEmptySubgraphsOk = (
    FederationSubgraphs,
    IndexMap<Name, &'static FederationSpecDefinition>,
    IndexMap<Name, Arc<str>>,
);
fn collect_empty_subgraphs(
    supergraph_schema: &FederationSchema,
    join_spec_definition: &JoinSpecDefinition,
    validate_default_values: bool,
) -> Result<CollectEmptySubgraphsOk, FederationError> {
    let mut subgraphs = FederationSubgraphs::new();
    let graph_directive_definition =
        join_spec_definition.graph_directive_definition(supergraph_schema)?;
    let graph_enum = join_spec_definition.graph_enum_definition(supergraph_schema)?;
    let mut federation_spec_definitions = IndexMap::default();
    let mut graph_enum_value_name_to_subgraph_name = IndexMap::default();
    for (enum_value_name, enum_value_definition) in graph_enum.values.iter() {
        let graph_application = enum_value_definition
            .directives
            .get(&graph_directive_definition.name)
            .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                message: format!(
                    "Value \"{enum_value_name}\" of join__Graph enum has no @join__graph directive"
                ),
            })?;
        let graph_arguments = join_spec_definition.graph_directive_arguments(graph_application)?;
        let subgraph = FederationSubgraph {
            name: graph_arguments.name.to_owned(),
            url: graph_arguments.url.to_owned(),
            schema: new_empty_federation_2_subgraph_schema(validate_default_values)?,
            graph_enum_value: enum_value_name.clone(),
        };
        let federation_link = &subgraph
            .schema
            .metadata()
            .as_ref()
            .and_then(|metadata| metadata.for_identity(&Identity::federation_identity()))
            .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                message: "Subgraph unexpectedly does not use federation spec".to_owned(),
            })?;
        let federation_spec_definition = FEDERATION_VERSIONS
            .find(&federation_link.url.version)
            .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                message: "Subgraph unexpectedly does not use a supported federation spec version"
                    .to_owned(),
            })?;
        subgraphs.add(subgraph)?;
        graph_enum_value_name_to_subgraph_name
            .insert(enum_value_name.clone(), graph_arguments.name.into());
        federation_spec_definitions.insert(enum_value_name.clone(), federation_spec_definition);
    }
    Ok((
        subgraphs,
        federation_spec_definitions,
        graph_enum_value_name_to_subgraph_name,
    ))
}

struct TypeInfo {
    name: NamedType,
    // IndexMap<subgraph_enum_value: String, is_interface_object: bool>
    subgraph_info: IndexMap<Name, bool>,
}

struct TypeInfos {
    object_types: Vec<TypeInfo>,
    interface_types: Vec<TypeInfo>,
    union_types: Vec<TypeInfo>,
    enum_types: Vec<TypeInfo>,
    input_object_types: Vec<TypeInfo>,
}

#[allow(clippy::too_many_arguments)]
fn extract_subgraphs_from_fed_2_supergraph(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    federation_spec_definitions: &IndexMap<Name, &'static FederationSpecDefinition>,
    join_spec_definition: &'static JoinSpecDefinition,
    context_spec_definition: Option<&'static ContextSpecDefinition>,
    filtered_types: &Vec<TypeDefinitionPosition>,
    composite_graphs: &composite::CompositeGraphs,
) -> Result<(), FederationError> {
    let TypeInfos {
        object_types,
        interface_types,
        union_types,
        enum_types,
        input_object_types,
    } = add_all_empty_subgraph_types(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
        federation_spec_definitions,
        join_spec_definition,
        context_spec_definition,
        filtered_types,
    )?;

    for (graph_enum_value, internal_definitions) in composite_graphs {
        if let Some(internal_definitions) = internal_definitions {
            let subgraph = get_subgraph(
                subgraphs,
                graph_enum_value_name_to_subgraph_name,
                graph_enum_value,
            )?;
            composite::add_internal_types(subgraph, internal_definitions)?;
        }
    }

    extract_object_type_content(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
        federation_spec_definitions,
        join_spec_definition,
        &object_types,
    )?;
    extract_interface_type_content(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
        federation_spec_definitions,
        join_spec_definition,
        &interface_types,
    )?;
    extract_union_type_content(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
        join_spec_definition,
        &union_types,
    )?;
    extract_enum_type_content(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
        join_spec_definition,
        &enum_types,
    )?;
    extract_input_object_type_content(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
        join_spec_definition,
        &input_object_types,
    )?;

    join_directive::extract(
        supergraph_schema,
        subgraphs,
        graph_enum_value_name_to_subgraph_name,
    )?;

    // We add all the "executable" directive definitions from the supergraph to each subgraphs, as
    // those may be part of a query and end up in any subgraph fetches. We do this "last" to make
    // sure that if one of the directives uses a type for an argument, that argument exists. Note
    // that we don't bother with non-executable directive definitions at the moment since we
    // don't extract their applications. It might become something we need later, but we don't so
    // far. Accordingly, we skip any potentially applied directives in the argument of the copied
    // definition, because we haven't copied type-system directives.
    let all_executable_directive_definitions = supergraph_schema
        .schema()
        .directive_definitions
        .values()
        .filter(|directive| !directive.is_built_in())
        .filter_map(|directive_definition| {
            let executable_locations = directive_definition
                .locations
                .iter()
                .filter(|location| EXECUTABLE_DIRECTIVE_LOCATIONS.contains(*location))
                .copied()
                .collect::<IndexSet<_>>();
            if executable_locations.is_empty() {
                return None;
            }
            Some(Node::new(DirectiveDefinition {
                description: None,
                name: directive_definition.name.clone(),
                arguments: directive_definition
                    .arguments
                    .iter()
                    .map(|argument| {
                        Node::new(InputValueDefinition {
                            description: None,
                            name: argument.name.clone(),
                            ty: argument.ty.clone(),
                            default_value: argument.default_value.clone(),
                            directives: Default::default(),
                        })
                    })
                    .collect::<Vec<_>>(),
                repeatable: directive_definition.repeatable,
                locations: executable_locations,
                directives: Default::default(),
            }))
        })
        .collect::<Vec<_>>();
    for (graph_enum_value, subgraph_name) in graph_enum_value_name_to_subgraph_name {
        let subgraph = subgraphs.get_mut(subgraph_name).ok_or_else(|| {
            FederationError::internal(
                "All subgraphs should have been created by \"collect_empty_subgraphs()\"",
            )
        })?;
        let federation_spec_definition = federation_spec_definitions
            .get(graph_enum_value)
            .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                message: "Subgraph unexpectedly does not use federation spec".to_owned(),
            })?;
        let is_composite = composite_graphs.contains_key(graph_enum_value);
        if let Some(Some(internal_definitions)) = composite_graphs.get(graph_enum_value) {
            composite::add_internal_definitions(
                subgraph,
                internal_definitions,
                federation_spec_definition,
            )?;
        }
        remove_inactive_requires_and_provides_from_subgraph(
            supergraph_schema,
            &mut subgraph.schema,
            FieldSetValidation::Validate,
        )?;
        composite::check_source_schema_marker(subgraph, federation_spec_definition, is_composite)?;
        add_federation_operations(subgraph, federation_spec_definition, !is_composite)?;
        remove_unused_types_from_subgraph(&mut subgraph.schema)?;
        for definition in all_executable_directive_definitions.iter() {
            let pos = DirectiveDefinitionPosition {
                directive_name: definition.name.clone(),
            };
            pos.pre_insert(&mut subgraph.schema)?;
            pos.insert(&mut subgraph.schema, definition.clone())?;
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_all_empty_subgraph_types(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    federation_spec_definitions: &IndexMap<Name, &'static FederationSpecDefinition>,
    join_spec_definition: &'static JoinSpecDefinition,
    context_spec_definition: Option<&'static ContextSpecDefinition>,
    filtered_types: &Vec<TypeDefinitionPosition>,
) -> Result<TypeInfos, FederationError> {
    let type_directive_definition =
        join_spec_definition.type_directive_definition(supergraph_schema)?;

    let mut object_types: Vec<TypeInfo> = Vec::new();
    let mut interface_types: Vec<TypeInfo> = Vec::new();
    let mut union_types: Vec<TypeInfo> = Vec::new();
    let mut enum_types: Vec<TypeInfo> = Vec::new();
    let mut input_object_types: Vec<TypeInfo> = Vec::new();

    for type_definition_position in filtered_types {
        let type_ = type_definition_position.get(supergraph_schema.schema())?;
        let type_directive_applications: Vec<_> = type_
            .directives()
            .get_all(&type_directive_definition.name)
            .map(|directive| join_spec_definition.type_directive_arguments(directive))
            .try_collect()?;
        let types_mut = match &type_definition_position {
            TypeDefinitionPosition::Scalar(pos) => {
                // Scalar are a bit special in that they don't have any sub-component, so we don't
                // track them beyond adding them to the proper subgraphs. It's also simple because
                // there is no possible key so there is exactly one @join__type application for each
                // subgraph having the scalar (and most arguments cannot be present).
                for type_directive_application in &type_directive_applications {
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        &type_directive_application.graph,
                    )?;

                    pos.pre_insert(&mut subgraph.schema)?;
                    pos.insert(
                        &mut subgraph.schema,
                        Node::new(ScalarType {
                            description: None,
                            name: pos.type_name.clone(),
                            directives: Default::default(),
                        }),
                    )?;

                    CostSpecDefinition::propagate_demand_control_directives_for_scalar(
                        supergraph_schema,
                        &mut subgraph.schema,
                        pos,
                    )?;
                }
                None
            }
            TypeDefinitionPosition::Object(_) => Some(&mut object_types),
            TypeDefinitionPosition::Interface(_) => Some(&mut interface_types),
            TypeDefinitionPosition::Union(_) => Some(&mut union_types),
            TypeDefinitionPosition::Enum(_) => Some(&mut enum_types),
            TypeDefinitionPosition::InputObject(_) => Some(&mut input_object_types),
        };
        if let Some(types_mut) = types_mut {
            types_mut.push(add_empty_type(
                type_definition_position.clone(),
                &type_directive_applications,
                type_.directives(),
                supergraph_schema,
                subgraphs,
                graph_enum_value_name_to_subgraph_name,
                federation_spec_definitions,
                context_spec_definition,
            )?);
        }
    }

    Ok(TypeInfos {
        object_types,
        interface_types,
        union_types,
        enum_types,
        input_object_types,
    })
}

#[allow(clippy::too_many_arguments)]
fn add_empty_type(
    type_definition_position: TypeDefinitionPosition,
    type_directive_applications: &Vec<TypeDirectiveArguments>,
    directives: &DirectiveList,
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    federation_spec_definitions: &IndexMap<Name, &'static FederationSpecDefinition>,
    context_spec_definition: Option<&'static ContextSpecDefinition>,
) -> Result<TypeInfo, FederationError> {
    // In fed2, we always mark all types with `@join__type` but making sure.
    if type_directive_applications.is_empty() {
        return Err(SingleFederationError::InvalidFederationSupergraph {
            message: format!("Missing @join__type on \"{type_definition_position}\""),
        }
        .into());
    }
    let mut type_info = TypeInfo {
        name: type_definition_position.type_name().clone(),
        subgraph_info: IndexMap::default(),
    };
    for type_directive_application in type_directive_applications {
        let subgraph = get_subgraph(
            subgraphs,
            graph_enum_value_name_to_subgraph_name,
            &type_directive_application.graph,
        )?;
        let federation_spec_definition = federation_spec_definitions
            .get(&type_directive_application.graph)
            .ok_or_else(|| SingleFederationError::Internal {
                message: format!(
                    "Missing federation spec info for subgraph enum value \"{}\"",
                    type_directive_application.graph
                ),
            })?;

        if !type_info
            .subgraph_info
            .contains_key(&type_directive_application.graph)
        {
            let mut is_interface_object = false;
            match &type_definition_position {
                TypeDefinitionPosition::Scalar(_) => {
                    return Err(SingleFederationError::Internal {
                        message: "\"add_empty_type()\" shouldn't be called for scalars".to_owned(),
                    }
                    .into());
                }
                TypeDefinitionPosition::Object(pos) => {
                    pos.pre_insert(&mut subgraph.schema)?;
                    pos.insert(
                        &mut subgraph.schema,
                        Node::new(ObjectType {
                            description: None,
                            name: pos.type_name.clone(),
                            implements_interfaces: Default::default(),
                            directives: Default::default(),
                            fields: Default::default(),
                        }),
                    )?;
                    if pos.type_name == "Query" {
                        let root_pos = SchemaRootDefinitionPosition {
                            root_kind: SchemaRootDefinitionKind::Query,
                        };
                        if root_pos.try_get(subgraph.schema.schema()).is_none() {
                            root_pos.insert(&mut subgraph.schema, pos.type_name.to_node(None))?;
                        }
                    } else if pos.type_name == "Mutation" {
                        let root_pos = SchemaRootDefinitionPosition {
                            root_kind: SchemaRootDefinitionKind::Mutation,
                        };
                        if root_pos.try_get(subgraph.schema.schema()).is_none() {
                            root_pos.insert(&mut subgraph.schema, pos.type_name.to_node(None))?;
                        }
                    } else if pos.type_name == "Subscription" {
                        let root_pos = SchemaRootDefinitionPosition {
                            root_kind: SchemaRootDefinitionKind::Subscription,
                        };
                        if root_pos.try_get(subgraph.schema.schema()).is_none() {
                            root_pos.insert(&mut subgraph.schema, pos.type_name.to_node(None))?;
                        }
                    }
                }
                TypeDefinitionPosition::Interface(pos) => {
                    if type_directive_application.is_interface_object {
                        is_interface_object = true;
                        let interface_object_directive = federation_spec_definition
                            .interface_object_directive(&subgraph.schema)?;
                        let pos = ObjectTypeDefinitionPosition {
                            type_name: pos.type_name.clone(),
                        };
                        pos.pre_insert(&mut subgraph.schema)?;
                        pos.insert(
                            &mut subgraph.schema,
                            Node::new(ObjectType {
                                description: None,
                                name: pos.type_name.clone(),
                                implements_interfaces: Default::default(),
                                directives: DirectiveList(vec![Node::new(
                                    interface_object_directive,
                                )]),
                                fields: Default::default(),
                            }),
                        )?;
                    } else {
                        pos.pre_insert(&mut subgraph.schema)?;
                        pos.insert(
                            &mut subgraph.schema,
                            Node::new(InterfaceType {
                                description: None,
                                name: pos.type_name.clone(),
                                implements_interfaces: Default::default(),
                                directives: Default::default(),
                                fields: Default::default(),
                            }),
                        )?;
                    }
                }
                TypeDefinitionPosition::Union(pos) => {
                    pos.pre_insert(&mut subgraph.schema)?;
                    pos.insert(
                        &mut subgraph.schema,
                        Node::new(UnionType {
                            description: None,
                            name: pos.type_name.clone(),
                            directives: Default::default(),
                            members: Default::default(),
                        }),
                    )?;
                }
                TypeDefinitionPosition::Enum(pos) => {
                    pos.pre_insert(&mut subgraph.schema)?;
                    pos.insert(
                        &mut subgraph.schema,
                        Node::new(EnumType {
                            description: None,
                            name: pos.type_name.clone(),
                            directives: Default::default(),
                            values: Default::default(),
                        }),
                    )?;
                }
                TypeDefinitionPosition::InputObject(pos) => {
                    // The supergraph doesn't record which subgraphs applied `@oneOf`, so every
                    // subgraph gets it. Composition already checked that its fields and defaults
                    // satisfy `@oneOf` in each of them.
                    let one_of = directives.get("oneOf").cloned();
                    pos.pre_insert(&mut subgraph.schema)?;
                    pos.insert(
                        &mut subgraph.schema,
                        Node::new(InputObjectType {
                            description: None,
                            name: pos.type_name.clone(),
                            directives: one_of.into_iter().collect(),
                            fields: Default::default(),
                        }),
                    )?;
                }
            };
            type_info.subgraph_info.insert(
                type_directive_application.graph.clone(),
                is_interface_object,
            );
        }

        if let Some(key) = &type_directive_application.key {
            let mut key_directive = Node::new(federation_spec_definition.key_directive(
                &subgraph.schema,
                key,
                type_directive_application.resolvable,
            )?);
            if type_directive_application.extension {
                let ext_id = ExtensionId::new(&key_directive);
                key_directive.set_extension_id(ext_id);
            }
            let subgraph_type_definition_position = subgraph
                .schema
                .get_type(type_definition_position.type_name())?;
            match &subgraph_type_definition_position {
                TypeDefinitionPosition::Scalar(_) => {
                    return Err(SingleFederationError::Internal {
                        message: "\"add_empty_type()\" shouldn't be called for scalars".to_owned(),
                    }
                    .into());
                }
                _ => {
                    subgraph_type_definition_position
                        .insert_directive(&mut subgraph.schema, key_directive)?;
                }
            };
        }
    }

    if let Some(context_spec_definition) = context_spec_definition {
        let context_directive_definition =
            context_spec_definition.context_directive_definition(supergraph_schema)?;
        for directive in directives.get_all(&context_directive_definition.name) {
            let context_directive_application =
                context_spec_definition.context_directive_arguments(directive)?;
            let (subgraph_name, context_name) = context_directive_application
                .name
                .rsplit_once("__")
                .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                    message: format!(
                        "Invalid context \"{}\" in supergraph schema",
                        context_directive_application.name
                    ),
                })?;
            let subgraph = subgraphs.get_mut(subgraph_name).ok_or_else(|| {
                SingleFederationError::Internal {
                    message:
                        "All subgraphs should have been created by \"collect_empty_subgraphs()\""
                            .to_owned(),
                }
            })?;
            let federation_spec_definition = federation_spec_definitions
                .get(&subgraph.graph_enum_value)
                .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                    message: "Subgraph unexpectedly does not use federation spec".to_owned(),
                })?;
            let context_directive = federation_spec_definition
                .context_directive(&subgraph.schema, context_name.to_owned())?;
            let subgraph_type_definition_position: CompositeTypeDefinitionPosition = subgraph
                .schema
                .get_type(type_definition_position.type_name())?
                .try_into()?;
            subgraph_type_definition_position
                .insert_directive(&mut subgraph.schema, Node::new(context_directive))?;
        }
    }

    Ok(type_info)
}

fn extract_object_type_content(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    federation_spec_definitions: &IndexMap<Name, &'static FederationSpecDefinition>,
    join_spec_definition: &JoinSpecDefinition,
    info: &[TypeInfo],
) -> Result<(), FederationError> {
    let field_directive_definition =
        join_spec_definition.field_directive_definition(supergraph_schema)?;
    // join__implements was added in join 0.2, and this method does not run for join 0.1, so it
    // should be defined.
    let implements_directive_definition = join_spec_definition
        .implements_directive_definition(supergraph_schema)?
        .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
            message: "@join__implements should exist for a fed2 supergraph".to_owned(),
        })?;

    for TypeInfo {
        name: type_name,
        subgraph_info,
    } in info.iter()
    {
        let pos = ObjectTypeDefinitionPosition {
            type_name: (*type_name).clone(),
        };
        let type_ = pos.get(supergraph_schema.schema())?;

        for directive in type_
            .directives
            .get_all(&implements_directive_definition.name)
        {
            let implements_directive_application =
                join_spec_definition.implements_directive_arguments(directive)?;
            if !subgraph_info.contains_key(&implements_directive_application.graph) {
                return Err(
                    SingleFederationError::InvalidFederationSupergraph {
                        message: format!(
                            "@join__implements cannot exist on \"{}\" for subgraph \"{}\" without type-level @join__type",
                            type_name,
                            implements_directive_application.graph,
                        ),
                    }.into()
                );
            }
            let subgraph = get_subgraph(
                subgraphs,
                graph_enum_value_name_to_subgraph_name,
                &implements_directive_application.graph,
            )?;
            pos.insert_implements_interface(
                &mut subgraph.schema,
                Name::new(implements_directive_application.interface)?.to_node(None),
            )?;
        }

        for graph_enum_value in subgraph_info.keys() {
            let subgraph = get_subgraph(
                subgraphs,
                graph_enum_value_name_to_subgraph_name,
                graph_enum_value,
            )?;

            CostSpecDefinition::propagate_demand_control_directives_for_object(
                supergraph_schema,
                &mut subgraph.schema,
                &pos,
            )?;
        }

        for (field_name, field) in type_.fields.iter() {
            let field_pos = pos.field(field_name.clone());
            let mut field_directive_applications = Vec::new();
            for directive in field.directives.get_all(&field_directive_definition.name) {
                field_directive_applications
                    .push(join_spec_definition.field_directive_arguments(directive)?);
            }
            if field_directive_applications.is_empty() {
                // In a fed2 subgraph, no @join__field means that the field is in all the subgraphs
                // in which the type is.
                let is_shareable = subgraph_info.len() > 1;
                for graph_enum_value in subgraph_info.keys() {
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    let federation_spec_definition = federation_spec_definitions
                        .get(graph_enum_value)
                        .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                            message: "Subgraph unexpectedly does not use federation spec"
                                .to_owned(),
                        })?;
                    add_subgraph_field(
                        field_pos.clone().into(),
                        field,
                        supergraph_schema,
                        subgraph,
                        federation_spec_definition,
                        is_shareable,
                        None,
                    )?;
                }
            } else {
                let is_shareable = field_directive_applications
                    .iter()
                    .filter(|field_directive_application| {
                        !field_directive_application.external.unwrap_or(false)
                            && !field_directive_application.user_overridden.unwrap_or(false)
                    })
                    .count()
                    > 1;

                for field_directive_application in &field_directive_applications {
                    let Some(graph_enum_value) = &field_directive_application.graph else {
                        // We use a @join__field with no graph to indicates when a field in the
                        // supergraph does not come directly from any subgraph and there is thus
                        // nothing to do to "extract" it.
                        continue;
                    };
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    let federation_spec_definition = federation_spec_definitions
                        .get(graph_enum_value)
                        .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                            message: "Subgraph unexpectedly does not use federation spec"
                                .to_owned(),
                        })?;
                    if !subgraph_info.contains_key(graph_enum_value) {
                        return Err(
                            SingleFederationError::InvalidFederationSupergraph {
                                message: format!(
                                    "@join__field cannot exist on {type_name}.{field_name} for subgraph {graph_enum_value} without type-level @join__type",
                                ),
                            }.into()
                        );
                    }
                    add_subgraph_field(
                        field_pos.clone().into(),
                        field,
                        supergraph_schema,
                        subgraph,
                        federation_spec_definition,
                        is_shareable,
                        Some(field_directive_application),
                    )?;
                }
            }
        }
    }

    Ok(())
}

fn extract_interface_type_content(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    federation_spec_definitions: &IndexMap<Name, &'static FederationSpecDefinition>,
    join_spec_definition: &JoinSpecDefinition,
    info: &[TypeInfo],
) -> Result<(), FederationError> {
    let field_directive_definition =
        join_spec_definition.field_directive_definition(supergraph_schema)?;
    // join_implements was added in join 0.2, and this method does not run for join 0.1, so it
    // should be defined.
    let implements_directive_definition = join_spec_definition
        .implements_directive_definition(supergraph_schema)?
        .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
            message: "@join__implements should exist for a fed2 supergraph".to_owned(),
        })?;

    for TypeInfo {
        name: type_name,
        subgraph_info,
    } in info.iter()
    {
        let pos = InterfaceTypeDefinitionPosition {
            type_name: (*type_name).clone(),
        };
        let type_ = pos.get(supergraph_schema.schema())?;
        fn get_pos(
            subgraph: &FederationSubgraph,
            subgraph_info: &IndexMap<Name, bool>,
            graph_enum_value: &Name,
            type_name: NamedType,
        ) -> Result<ObjectOrInterfaceTypeDefinitionPosition, FederationError> {
            let is_interface_object = *subgraph_info.get(graph_enum_value).ok_or_else(|| {
                SingleFederationError::InvalidFederationSupergraph {
                    message: format!(
                        "@join__implements cannot exist on {type_name} for subgraph {graph_enum_value} without type-level @join__type",
                    ),
                }
            })?;
            Ok(match subgraph.schema.get_type(&type_name)? {
                TypeDefinitionPosition::Object(pos) => {
                    if !is_interface_object {
                        return Err(
                            SingleFederationError::Internal {
                                message: "\"extract_interface_type_content()\" encountered an unexpected interface object type in subgraph".to_owned(),
                            }.into()
                        );
                    }
                    pos.into()
                }
                TypeDefinitionPosition::Interface(pos) => {
                    if is_interface_object {
                        return Err(
                            SingleFederationError::Internal {
                                message: "\"extract_interface_type_content()\" encountered an interface type in subgraph that should have been an interface object".to_owned(),
                            }.into()
                        );
                    }
                    pos.into()
                }
                _ => {
                    return Err(
                        SingleFederationError::Internal {
                            message: "\"extract_interface_type_content()\" encountered non-object/interface type in subgraph".to_owned(),
                        }.into()
                    );
                }
            })
        }

        for directive in type_
            .directives
            .get_all(&implements_directive_definition.name)
        {
            let implements_directive_application =
                join_spec_definition.implements_directive_arguments(directive)?;
            let subgraph = get_subgraph(
                subgraphs,
                graph_enum_value_name_to_subgraph_name,
                &implements_directive_application.graph,
            )?;
            let pos = get_pos(
                subgraph,
                subgraph_info,
                &implements_directive_application.graph,
                type_name.clone(),
            )?;
            match pos {
                ObjectOrInterfaceTypeDefinitionPosition::Object(pos) => {
                    pos.insert_implements_interface(
                        &mut subgraph.schema,
                        Name::new(implements_directive_application.interface)?.to_node(None),
                    )?;
                }
                ObjectOrInterfaceTypeDefinitionPosition::Interface(pos) => {
                    pos.insert_implements_interface(
                        &mut subgraph.schema,
                        Name::new(implements_directive_application.interface)?.to_node(None),
                    )?;
                }
            }
        }

        for (field_name, field) in type_.fields.iter() {
            let mut field_directive_applications = Vec::new();
            for directive in field.directives.get_all(&field_directive_definition.name) {
                field_directive_applications
                    .push(join_spec_definition.field_directive_arguments(directive)?);
            }
            if field_directive_applications.is_empty() {
                // In a fed2 subgraph, no @join__field means that the field is in all the subgraphs
                // in which the type is.
                for graph_enum_value in subgraph_info.keys() {
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    let pos =
                        get_pos(subgraph, subgraph_info, graph_enum_value, type_name.clone())?;
                    let federation_spec_definition = federation_spec_definitions
                        .get(graph_enum_value)
                        .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                            message: "Subgraph unexpectedly does not use federation spec"
                                .to_owned(),
                        })?;
                    add_subgraph_field(
                        pos.field(field_name.clone()),
                        field,
                        supergraph_schema,
                        subgraph,
                        federation_spec_definition,
                        false,
                        None,
                    )?;
                }
            } else {
                for field_directive_application in &field_directive_applications {
                    let Some(graph_enum_value) = &field_directive_application.graph else {
                        // We use a @join__field with no graph to indicates when a field in the
                        // supergraph does not come directly from any subgraph and there is thus
                        // nothing to do to "extract" it.
                        continue;
                    };
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    let pos =
                        get_pos(subgraph, subgraph_info, graph_enum_value, type_name.clone())?;
                    let federation_spec_definition = federation_spec_definitions
                        .get(graph_enum_value)
                        .ok_or_else(|| SingleFederationError::InvalidFederationSupergraph {
                            message: "Subgraph unexpectedly does not use federation spec"
                                .to_owned(),
                        })?;
                    if !subgraph_info.contains_key(graph_enum_value) {
                        return Err(
                            SingleFederationError::InvalidFederationSupergraph {
                                message: format!(
                                    "@join__field cannot exist on {type_name}.{field_name} for subgraph {graph_enum_value} without type-level @join__type",
                                ),
                            }.into()
                        );
                    }
                    add_subgraph_field(
                        pos.field(field_name.clone()),
                        field,
                        supergraph_schema,
                        subgraph,
                        federation_spec_definition,
                        false,
                        Some(field_directive_application),
                    )?;
                }
            }
        }
    }

    Ok(())
}

fn extract_union_type_content(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    join_spec_definition: &JoinSpecDefinition,
    info: &[TypeInfo],
) -> Result<(), FederationError> {
    // This was added in join 0.3, so it can genuinely be None.
    let union_member_directive_definition =
        join_spec_definition.union_member_directive_definition(supergraph_schema)?;

    // Note that union members works a bit differently from fields or enum values, and this because
    // we cannot have directive applications on type members. So the `join_unionMember` directive
    // applications are on the type itself, and they mention the member that they target.
    for TypeInfo {
        name: type_name,
        subgraph_info,
    } in info.iter()
    {
        let pos = UnionTypeDefinitionPosition {
            type_name: (*type_name).clone(),
        };
        let type_ = pos.get(supergraph_schema.schema())?;

        let mut union_member_directive_applications = Vec::new();
        if let Some(union_member_directive_definition) = union_member_directive_definition {
            for directive in type_
                .directives
                .get_all(&union_member_directive_definition.name)
            {
                union_member_directive_applications
                    .push(join_spec_definition.union_member_directive_arguments(directive)?);
            }
        }
        if union_member_directive_applications.is_empty() {
            // No @join__unionMember; every member should be added to every subgraph having the
            // union (at least as long as the subgraph has the member itself).
            for graph_enum_value in subgraph_info.keys() {
                let subgraph = get_subgraph(
                    subgraphs,
                    graph_enum_value_name_to_subgraph_name,
                    graph_enum_value,
                )?;
                // Note that object types in the supergraph are guaranteed to be object types in
                // subgraphs.
                let subgraph_members = type_
                    .members
                    .iter()
                    .filter(|member| {
                        subgraph
                            .schema
                            .schema()
                            .types
                            .contains_key((*member).deref())
                    })
                    .collect::<Vec<_>>();
                for member in subgraph_members {
                    pos.insert_member(&mut subgraph.schema, Name::clone(member).to_node(None))?;
                }
            }
        } else {
            for union_member_directive_application in &union_member_directive_applications {
                let subgraph = get_subgraph(
                    subgraphs,
                    graph_enum_value_name_to_subgraph_name,
                    &union_member_directive_application.graph,
                )?;
                if !subgraph_info.contains_key(&union_member_directive_application.graph) {
                    return Err(
                        SingleFederationError::InvalidFederationSupergraph {
                            message: format!(
                                "@join__unionMember cannot exist on {} for subgraph {} without type-level @join__type",
                                type_name,
                                union_member_directive_application.graph,
                            ),
                        }.into()
                    );
                }
                // Note that object types in the supergraph are guaranteed to be object types in
                // subgraphs. We also know that the type must exist in this case (we don't generate
                // broken @join__unionMember).
                pos.insert_member(
                    &mut subgraph.schema,
                    Name::new(union_member_directive_application.member)?.to_node(None),
                )?;
            }
        }
    }

    Ok(())
}

fn extract_enum_type_content(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    join_spec_definition: &JoinSpecDefinition,
    info: &[TypeInfo],
) -> Result<(), FederationError> {
    // This was added in join 0.3, so it can genuinely be None.
    let enum_value_directive_definition =
        join_spec_definition.enum_value_directive_definition(supergraph_schema)?;

    for TypeInfo {
        name: type_name,
        subgraph_info,
    } in info.iter()
    {
        let pos = EnumTypeDefinitionPosition {
            type_name: (*type_name).clone(),
        };
        let type_ = pos.get(supergraph_schema.schema())?;

        for graph_enum_value in subgraph_info.keys() {
            let subgraph = get_subgraph(
                subgraphs,
                graph_enum_value_name_to_subgraph_name,
                graph_enum_value,
            )?;

            CostSpecDefinition::propagate_demand_control_directives_for_enum(
                supergraph_schema,
                &mut subgraph.schema,
                &pos,
            )?;
        }

        for (value_name, value) in type_.values.iter() {
            let value_pos = pos.value(value_name.clone());
            let mut enum_value_directive_applications = Vec::new();
            if let Some(enum_value_directive_definition) = enum_value_directive_definition {
                for directive in value
                    .directives
                    .get_all(&enum_value_directive_definition.name)
                {
                    enum_value_directive_applications
                        .push(join_spec_definition.enum_value_directive_arguments(directive)?);
                }
            }
            if enum_value_directive_applications.is_empty() {
                for graph_enum_value in subgraph_info.keys() {
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    value_pos.insert(
                        &mut subgraph.schema,
                        Node::new(EnumValueDefinition {
                            description: None,
                            value: value_name.clone(),
                            directives: Default::default(),
                        }),
                    )?;
                }
            } else {
                for enum_value_directive_application in &enum_value_directive_applications {
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        &enum_value_directive_application.graph,
                    )?;
                    if !subgraph_info.contains_key(&enum_value_directive_application.graph) {
                        return Err(
                            SingleFederationError::InvalidFederationSupergraph {
                                message: format!(
                                    "@join__enumValue cannot exist on {}.{} for subgraph {} without type-level @join__type",
                                    type_name,
                                    value_name,
                                    enum_value_directive_application.graph,
                                ),
                            }.into()
                        );
                    }
                    value_pos.insert(
                        &mut subgraph.schema,
                        Node::new(EnumValueDefinition {
                            description: None,
                            value: value_name.clone(),
                            directives: Default::default(),
                        }),
                    )?;
                }
            }
        }
    }

    Ok(())
}

fn extract_input_object_type_content(
    supergraph_schema: &FederationSchema,
    subgraphs: &mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    join_spec_definition: &JoinSpecDefinition,
    info: &[TypeInfo],
) -> Result<(), FederationError> {
    let field_directive_definition =
        join_spec_definition.field_directive_definition(supergraph_schema)?;

    for TypeInfo {
        name: type_name,
        subgraph_info,
    } in info.iter()
    {
        let pos = InputObjectTypeDefinitionPosition {
            type_name: (*type_name).clone(),
        };
        let type_ = pos.get(supergraph_schema.schema())?;

        for (input_field_name, input_field) in type_.fields.iter() {
            let input_field_pos = pos.field(input_field_name.clone());
            let mut field_directive_applications = Vec::new();
            for directive in input_field
                .directives
                .get_all(&field_directive_definition.name)
            {
                field_directive_applications
                    .push(join_spec_definition.field_directive_arguments(directive)?);
            }
            if field_directive_applications.is_empty() {
                for graph_enum_value in subgraph_info.keys() {
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    add_subgraph_input_field(
                        input_field_pos.clone(),
                        input_field,
                        supergraph_schema,
                        subgraph,
                        None,
                    )?;
                }
            } else {
                for field_directive_application in &field_directive_applications {
                    let Some(graph_enum_value) = &field_directive_application.graph else {
                        // We use a @join__field with no graph to indicates when a field in the
                        // supergraph does not come directly from any subgraph and there is thus
                        // nothing to do to "extract" it.
                        continue;
                    };
                    let subgraph = get_subgraph(
                        subgraphs,
                        graph_enum_value_name_to_subgraph_name,
                        graph_enum_value,
                    )?;
                    if !subgraph_info.contains_key(graph_enum_value) {
                        return Err(
                            SingleFederationError::InvalidFederationSupergraph {
                                message: format!(
                                    "@join__field cannot exist on {type_name}.{input_field_name} for subgraph {graph_enum_value} without type-level @join__type",
                                ),
                            }.into()
                        );
                    }
                    add_subgraph_input_field(
                        input_field_pos.clone(),
                        input_field,
                        supergraph_schema,
                        subgraph,
                        Some(field_directive_application),
                    )?;
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_subgraph_field(
    object_or_interface_field_definition_position: ObjectOrInterfaceFieldDefinitionPosition,
    field: &FieldDefinition,
    supergraph_schema: &FederationSchema,
    subgraph: &mut FederationSubgraph,
    federation_spec_definition: &'static FederationSpecDefinition,
    is_shareable: bool,
    field_directive_application: Option<&FieldDirectiveArguments>,
) -> Result<(), FederationError> {
    let default_field_directive_application = FieldDirectiveArguments::default();
    let field_directive_application =
        field_directive_application.unwrap_or(&default_field_directive_application);
    let subgraph_field_type = match &field_directive_application.type_ {
        Some(t) => decode_type(t)?,
        None => field.ty.clone(),
    };
    let mut subgraph_field = FieldDefinition {
        description: None,
        name: object_or_interface_field_definition_position
            .field_name()
            .clone(),
        arguments: vec![],
        ty: subgraph_field_type,
        directives: Default::default(),
    };

    for argument in &field.arguments {
        let mut destination_argument = InputValueDefinition {
            description: None,
            name: argument.name.clone(),
            ty: argument.ty.clone(),
            default_value: argument.default_value.clone(),
            directives: Default::default(),
        };

        CostSpecDefinition::propagate_demand_control_directives(
            supergraph_schema,
            &argument.directives,
            &subgraph.schema,
            &mut destination_argument.directives,
        )?;

        subgraph_field
            .arguments
            .push(Node::new(destination_argument))
    }
    if let Some(requires) = &field_directive_application.requires {
        subgraph_field.directives.push(Node::new(
            federation_spec_definition
                .requires_directive(&subgraph.schema, requires.to_string())?,
        ));
    }
    if let Some(provides) = &field_directive_application.provides {
        subgraph_field.directives.push(Node::new(
            federation_spec_definition
                .provides_directive(&subgraph.schema, provides.to_string())?,
        ));
    }
    let external = field_directive_application.external.unwrap_or(false);
    if external {
        subgraph_field.directives.push(Node::new(
            federation_spec_definition.external_directive(&subgraph.schema, None)?,
        ));
    }
    let user_overridden = field_directive_application.user_overridden.unwrap_or(false);
    if user_overridden && field_directive_application.override_label.is_none() {
        subgraph_field.directives.push(Node::new(
            federation_spec_definition
                .external_directive(&subgraph.schema, Some("[overridden]".to_string()))?,
        ));
    }
    if let Some(override_) = &field_directive_application.override_ {
        subgraph_field
            .directives
            .push(Node::new(federation_spec_definition.override_directive(
                &subgraph.schema,
                override_.to_string(),
                &field_directive_application.override_label,
            )?));
    }
    if is_shareable && !external && !user_overridden {
        subgraph_field.directives.push(Node::new(
            federation_spec_definition.shareable_directive(&subgraph.schema)?,
        ));
    }

    CostSpecDefinition::propagate_demand_control_directives(
        supergraph_schema,
        &field.directives,
        &subgraph.schema,
        &mut subgraph_field.directives,
    )?;

    composite::apply_field_metadata(
        &mut subgraph_field,
        field_directive_application,
        &subgraph.schema,
        federation_spec_definition,
    )?;

    if let Some(context_arguments) = &field_directive_application.context_arguments {
        for args in context_arguments {
            let ContextArgument {
                name,
                type_,
                context,
                selection,
            } = args;
            let (_, context_name_in_subgraph) = context.rsplit_once("__").ok_or_else(|| {
                SingleFederationError::InvalidFederationSupergraph {
                    message: format!(r#"Invalid context "{context}" in supergraph schema"#),
                }
            })?;

            let arg = format!("${context_name_in_subgraph} {selection}");
            let from_context_directive =
                federation_spec_definition.from_context_directive(&subgraph.schema, arg)?;
            let directives = std::iter::once(from_context_directive).collect();
            let ty = decode_type(type_)?;
            let node = Node::new(InputValueDefinition {
                name: Name::new(name)?,
                ty: ty.into(),
                directives,
                default_value: None,
                description: None,
            });
            subgraph_field.arguments.push(node);
        }
    }

    match object_or_interface_field_definition_position {
        ObjectOrInterfaceFieldDefinitionPosition::Object(pos) => {
            pos.insert(&mut subgraph.schema, Node::from(subgraph_field))?;
        }
        ObjectOrInterfaceFieldDefinitionPosition::Interface(pos) => {
            pos.insert(&mut subgraph.schema, Node::from(subgraph_field))?;
        }
    };

    Ok(())
}

fn add_subgraph_input_field(
    input_object_field_definition_position: InputObjectFieldDefinitionPosition,
    input_field: &InputValueDefinition,
    supergraph_schema: &FederationSchema,
    subgraph: &mut FederationSubgraph,
    field_directive_application: Option<&FieldDirectiveArguments>,
) -> Result<(), FederationError> {
    let default_field_directive_application = FieldDirectiveArguments::default();
    let field_directive_application =
        field_directive_application.unwrap_or(&default_field_directive_application);
    let subgraph_input_field_type = match &field_directive_application.type_ {
        Some(t) => Node::new(decode_type(t)?),
        None => input_field.ty.clone(),
    };
    let mut subgraph_input_field = InputValueDefinition {
        description: None,
        name: input_object_field_definition_position.field_name.clone(),
        ty: subgraph_input_field_type,
        default_value: input_field.default_value.clone(),
        directives: Default::default(),
    };

    CostSpecDefinition::propagate_demand_control_directives(
        supergraph_schema,
        &input_field.directives,
        &subgraph.schema,
        &mut subgraph_input_field.directives,
    )?;

    input_object_field_definition_position
        .insert(&mut subgraph.schema, Node::from(subgraph_input_field))?;

    Ok(())
}

/// Parse a string encoding a type reference.
fn decode_type(type_: &str) -> Result<Type, FederationError> {
    Ok(Type::parse(type_, "")?)
}

fn get_subgraph<'subgraph>(
    subgraphs: &'subgraph mut FederationSubgraphs,
    graph_enum_value_name_to_subgraph_name: &IndexMap<Name, Arc<str>>,
    graph_enum_value: &Name,
) -> Result<&'subgraph mut FederationSubgraph, FederationError> {
    let subgraph_name = graph_enum_value_name_to_subgraph_name
        .get(graph_enum_value)
        .ok_or_else(|| {
            SingleFederationError::Internal {
                message: format!(
                    "Invalid graph enum_value \"{graph_enum_value}\": does not match an enum value defined in the @join__Graph enum",
                ),
            }
        })?;
    subgraphs.get_mut(subgraph_name).ok_or_else(|| {
        SingleFederationError::Internal {
            message: "All subgraphs should have been created by \"collect_empty_subgraphs()\""
                .to_owned(),
        }
        .into()
    })
}

pub(crate) static EXECUTABLE_DIRECTIVE_LOCATIONS: LazyLock<IndexSet<DirectiveLocation>> =
    LazyLock::new(|| {
        [
            DirectiveLocation::Query,
            DirectiveLocation::Mutation,
            DirectiveLocation::Subscription,
            DirectiveLocation::Field,
            DirectiveLocation::FragmentDefinition,
            DirectiveLocation::FragmentSpread,
            DirectiveLocation::InlineFragment,
            DirectiveLocation::VariableDefinition,
        ]
        .into_iter()
        .collect()
    });

fn remove_unused_types_from_subgraph(schema: &mut FederationSchema) -> Result<(), FederationError> {
    // We now do an additional path on all types because we sometimes added types to subgraphs
    // without being sure that the subgraph had the type in the first place (especially with the
    // join 0.1 spec), and because we later might not have added any fields/members to said type,
    // they may be empty (indicating they clearly didn't belong to the subgraph in the first) and we
    // need to remove them. Note that need to do this _after_ the `add_external_fields()` call above
    // since it may have added (external) fields to some of the types.
    let mut type_definition_positions: Vec<TypeDefinitionPosition> = Vec::new();
    for (type_name, type_) in schema.schema().types.iter() {
        match type_ {
            ExtendedType::Object(type_) if type_.fields.is_empty() => {
                type_definition_positions.push(
                    ObjectTypeDefinitionPosition {
                        type_name: type_name.clone(),
                    }
                    .into(),
                );
            }
            ExtendedType::Interface(type_) if type_.fields.is_empty() => {
                type_definition_positions.push(
                    InterfaceTypeDefinitionPosition {
                        type_name: type_name.clone(),
                    }
                    .into(),
                );
            }
            ExtendedType::Union(type_) if type_.members.is_empty() => {
                type_definition_positions.push(
                    UnionTypeDefinitionPosition {
                        type_name: type_name.clone(),
                    }
                    .into(),
                );
            }
            ExtendedType::InputObject(type_) if type_.fields.is_empty() => {
                type_definition_positions.push(
                    InputObjectTypeDefinitionPosition {
                        type_name: type_name.clone(),
                    }
                    .into(),
                );
            }
            _ => {}
        }
    }

    // Note that we have to use remove_recursive() or this could leave the subgraph invalid. But if
    // the type was not in this subgraph, nothing that depends on it should be either.
    for position in type_definition_positions {
        match position {
            TypeDefinitionPosition::Object(position) => {
                position.remove_recursive(schema)?;
            }
            TypeDefinitionPosition::Interface(position) => {
                position.remove_recursive(schema)?;
            }
            TypeDefinitionPosition::Union(position) => {
                position.remove_recursive(schema)?;
            }
            TypeDefinitionPosition::InputObject(position) => {
                position.remove_recursive(schema)?;
            }
            _ => {
                return Err(SingleFederationError::Internal {
                    message: "Encountered type kind that shouldn't have been removed".to_owned(),
                }
                .into());
            }
        }
    }

    Ok(())
}

pub(crate) const FEDERATION_ANY_TYPE_NAME: Name = name!("_Any");
const FEDERATION_SERVICE_TYPE_NAME: Name = name!("_Service");
const FEDERATION_SDL_FIELD_NAME: Name = name!("sdl");
pub(crate) const FEDERATION_ENTITY_TYPE_NAME: Name = name!("_Entity");
pub(crate) const FEDERATION_SERVICE_FIELD_NAME: Name = name!("_service");
pub(crate) const FEDERATION_ENTITIES_FIELD_NAME: Name = name!("_entities");
pub(crate) const FEDERATION_REPRESENTATIONS_ARGUMENTS_NAME: Name = name!("representations");
pub(crate) const FEDERATION_REPRESENTATIONS_VAR_NAME: Name = name!("representations");

pub(crate) const GRAPHQL_STRING_TYPE_NAME: Name = name!("String");
pub(crate) const GRAPHQL_QUERY_TYPE_NAME: Name = name!("Query");
pub(crate) const GRAPHQL_MUTATION_TYPE_NAME: Name = name!("Mutation");
pub(crate) const GRAPHQL_SUBSCRIPTION_TYPE_NAME: Name = name!("Subscription");

pub(crate) const ANY_TYPE_SPEC: ScalarTypeSpecification = ScalarTypeSpecification {
    name: FEDERATION_ANY_TYPE_NAME,
};

pub(crate) const SERVICE_TYPE_SPEC: ObjectTypeSpecification = ObjectTypeSpecification {
    name: FEDERATION_SERVICE_TYPE_NAME,
    fields: |_schema| {
        // Federation docs describe `_Service { sdl: String! }`, but the JS implementation uses
        // nullable `sdl: String`. This Rust spec matches JS for compatibility; move the field to
        // `Type::NonNullNamed(GRAPHQL_STRING_TYPE_NAME)` when we can align behavior safely.
        [FieldSpecification {
            name: FEDERATION_SDL_FIELD_NAME,
            ty: Type::Named(GRAPHQL_STRING_TYPE_NAME),
            arguments: Default::default(),
        }]
        .into()
    },
};

pub(crate) const EMPTY_QUERY_TYPE_SPEC: ObjectTypeSpecification = ObjectTypeSpecification {
    name: GRAPHQL_QUERY_TYPE_NAME,
    fields: |_schema| Default::default(), // empty Query (fields should be added later)
};

// PORT_NOTE: The JS implementation gets the key directive definition from the schema,
// but we have it as a parameter.
fn collect_entity_members(
    schema: &FederationSchema,
    key_directive_definition: &Node<DirectiveDefinition>,
) -> IndexSet<Node<Name>> {
    schema
        .schema()
        .types
        .iter()
        .filter_map(|(type_name, type_)| {
            let ExtendedType::Object(type_) = type_ else {
                return None;
            };
            if !type_.directives.has(&key_directive_definition.name) {
                return None;
            }
            Some(type_name.to_node(None))
        })
        .collect::<IndexSet<_>>()
}

/// `with_entities`: whether to add `_Entity` and `Query._entities`. A GraphQL Federation source
/// schema resolves entities through `@lookup` fields and has no `_entities`: leaving it out makes
/// any attempt to plan an `_entities` fetch against it fail loudly at planning time instead of as
/// a subgraph error at runtime.
fn add_federation_operations(
    subgraph: &mut FederationSubgraph,
    federation_spec_definition: &'static FederationSpecDefinition,
    with_entities: bool,
) -> Result<(), FederationError> {
    // the `_Any` and `_Service` Type
    ANY_TYPE_SPEC.check_or_add(&mut subgraph.schema, None)?;
    SERVICE_TYPE_SPEC.check_or_add(&mut subgraph.schema, None)?;

    // the `_Entity` Type
    let key_directive_definition =
        federation_spec_definition.key_directive_definition(&subgraph.schema)?;
    let entity_members = collect_entity_members(&subgraph.schema, key_directive_definition);
    let has_entity_type = with_entities && !entity_members.is_empty();
    if has_entity_type {
        UnionTypeSpecification {
            name: FEDERATION_ENTITY_TYPE_NAME,
            members: Box::new(move |_| entity_members.clone()),
        }
        .check_or_add(&mut subgraph.schema, None)?;
    }

    // the `Query` Type
    let query_root_pos = SchemaRootDefinitionPosition {
        root_kind: SchemaRootDefinitionKind::Query,
    };
    if query_root_pos.try_get(subgraph.schema.schema()).is_none() {
        EMPTY_QUERY_TYPE_SPEC.check_or_add(&mut subgraph.schema, None)?;
        query_root_pos.insert(
            &mut subgraph.schema,
            EMPTY_QUERY_TYPE_SPEC.name.to_node(None),
        )?;
    }

    // `Query._entities` (optional)
    let query_root_type_name = Name::clone(query_root_pos.get(subgraph.schema.schema())?);
    let entity_field_pos = ObjectFieldDefinitionPosition {
        type_name: query_root_type_name.clone(),
        field_name: FEDERATION_ENTITIES_FIELD_NAME,
    };
    if has_entity_type {
        entity_field_pos.insert(
            &mut subgraph.schema,
            Node::new(FieldDefinition {
                description: None,
                name: FEDERATION_ENTITIES_FIELD_NAME,
                arguments: vec![Node::new(InputValueDefinition {
                    description: None,
                    name: FEDERATION_REPRESENTATIONS_ARGUMENTS_NAME,
                    ty: Node::new(Type::NonNullList(Box::new(Type::NonNullNamed(
                        FEDERATION_ANY_TYPE_NAME,
                    )))),
                    default_value: None,
                    directives: Default::default(),
                })],
                ty: Type::NonNullList(Box::new(Type::Named(FEDERATION_ENTITY_TYPE_NAME))),
                directives: Default::default(),
            }),
        )?;
    } else {
        entity_field_pos.remove(&mut subgraph.schema)?;
    }

    // `Query._service`
    ObjectFieldDefinitionPosition {
        type_name: query_root_type_name,
        field_name: FEDERATION_SERVICE_FIELD_NAME,
    }
    .insert(
        &mut subgraph.schema,
        Node::new(FieldDefinition {
            description: None,
            name: FEDERATION_SERVICE_FIELD_NAME,
            arguments: Vec::new(),
            ty: Type::NonNullNamed(FEDERATION_SERVICE_TYPE_NAME),
            directives: Default::default(),
        }),
    )?;

    Ok(())
}

/// It makes no sense to have a @requires/@provides on a non-external leaf field, and we usually
/// reject it during schema validation. But this function remove such fields for when:
///  1. We extract subgraphs from a Fed 1 supergraph, where such validations haven't been run.
///  2. Fed 1 subgraphs are upgraded to Fed 2 subgraphs.
///
/// The reason we do this (and generally reject it) is that such @requires/@provides have a negative
/// impact on later query planning, because it sometimes make us try type-exploding some interfaces
/// unnecessarily. Besides, if a usage adds something useless, there is a chance it hasn't fully
/// understood something, and warning about that fact through an error is more helpful.
pub(crate) fn remove_inactive_requires_and_provides_from_subgraph(
    supergraph_schema: &FederationSchema,
    schema: &mut FederationSchema,
    field_set_validation: FieldSetValidation,
) -> Result<(), FederationError> {
    let federation_spec_definition = get_federation_spec_definition_from_subgraph(schema)?;
    let requires_directive_definition_name = federation_spec_definition
        .requires_directive_definition(schema)?
        .name
        .clone();
    let provides_directive_definition_name = federation_spec_definition
        .provides_directive_definition(schema)?
        .name
        .clone();

    let mut object_or_interface_field_definition_positions: Vec<
        ObjectOrInterfaceFieldDefinitionPosition,
    > = vec![];
    for type_pos in schema.get_types() {
        // Ignore introspection types.
        if is_graphql_reserved_name(type_pos.type_name()) {
            continue;
        }

        // Ignore non-object/interface types.
        let Ok(type_pos) = ObjectOrInterfaceTypeDefinitionPosition::try_from(type_pos) else {
            continue;
        };

        match type_pos {
            ObjectOrInterfaceTypeDefinitionPosition::Object(type_pos) => {
                object_or_interface_field_definition_positions.extend(
                    type_pos
                        .get(schema.schema())?
                        .fields
                        .keys()
                        .map(|field_name| type_pos.field(field_name.clone()).into()),
                )
            }
            ObjectOrInterfaceTypeDefinitionPosition::Interface(type_pos) => {
                object_or_interface_field_definition_positions.extend(
                    type_pos
                        .get(schema.schema())?
                        .fields
                        .keys()
                        .map(|field_name| type_pos.field(field_name.clone()).into()),
                )
            }
        };
    }

    for pos in object_or_interface_field_definition_positions {
        remove_inactive_applications(
            supergraph_schema,
            schema,
            federation_spec_definition,
            FieldSetDirectiveKind::Requires,
            &requires_directive_definition_name,
            pos.clone(),
            &field_set_validation,
        )?;
        remove_inactive_applications(
            supergraph_schema,
            schema,
            federation_spec_definition,
            FieldSetDirectiveKind::Provides,
            &provides_directive_definition_name,
            pos,
            &field_set_validation,
        )?;
    }

    Ok(())
}

enum FieldSetDirectiveKind {
    Provides,
    Requires,
}

fn remove_inactive_applications(
    supergraph_schema: &FederationSchema,
    schema: &mut FederationSchema,
    federation_spec_definition: &'static FederationSpecDefinition,
    directive_kind: FieldSetDirectiveKind,
    name_in_schema: &Name,
    object_or_interface_field_definition_position: ObjectOrInterfaceFieldDefinitionPosition,
    field_set_validation: &FieldSetValidation,
) -> Result<(), FederationError> {
    let mut replacement_directives = Vec::new();
    let field = object_or_interface_field_definition_position.get(schema.schema())?;
    for directive in field.directives.get_all(name_in_schema) {
        let (fields, parent_type_pos, target_schema) = match directive_kind {
            FieldSetDirectiveKind::Provides => {
                let fields = federation_spec_definition
                    .provides_directive_arguments(directive)?
                    .fields;
                let Ok(parent_type_pos) = CompositeTypeDefinitionPosition::try_from(
                    schema.get_type(field.ty.inner_named_type())?,
                ) else {
                    // PORT_NOTE: JS composition ignores this error. A proper field set validation
                    //            should be done elsewhere.
                    continue;
                };
                (fields, parent_type_pos, schema.schema())
            }
            FieldSetDirectiveKind::Requires => {
                let fields = federation_spec_definition
                    .requires_directive_arguments(directive)?
                    .fields;
                let parent_type_pos: CompositeTypeDefinitionPosition =
                    object_or_interface_field_definition_position
                        .parent()
                        .clone()
                        .into();
                // @requires needs to be validated against the supergraph schema
                (fields, parent_type_pos, supergraph_schema.schema())
            }
        };
        // TODO: The assume_valid_ref() here is non-ideal, in the sense that the error messages we
        // get back during field set parsing may not be user-friendly. We can't really validate the
        // schema here since the schema may not be fully valid when this function is called within
        // extract_subgraphs_from_supergraph() (it would also incur significant performance loss).
        // At best, we could try to shift this computation to after the subgraph schema validation
        // step, but its unclear at this time whether performing this shift affects correctness (and
        // it takes time to determine that). So for now, we keep this here.
        let valid_schema = Valid::assume_valid_ref(target_schema);
        // TODO: In the JS codebase, this function ends up getting additionally used in the schema
        // upgrader, where parsing the field set may error. In such cases, we end up skipping those
        // directives instead of returning error here, as it pollutes the list of error messages
        // during composition (another site in composition will properly check for field set
        // validity and give better error messaging).
        let (mut fields, mut is_modified) = parse_field_set_without_normalization(
            valid_schema,
            parent_type_pos.type_name().clone(),
            fields,
            true,
            *field_set_validation,
        )?;

        if remove_non_external_leaf_fields(schema, &mut fields)? {
            is_modified = true;
        }
        if is_modified {
            let replacement_directive = if fields.selections.is_empty() {
                None
            } else {
                let fields = FieldSet {
                    sources: Default::default(),
                    selection_set: fields,
                }
                .serialize()
                .no_indent()
                .to_string();

                Some(Node::new(match directive_kind {
                    FieldSetDirectiveKind::Provides => {
                        federation_spec_definition.provides_directive(schema, fields)?
                    }
                    FieldSetDirectiveKind::Requires => {
                        federation_spec_definition.requires_directive(schema, fields)?
                    }
                }))
            };
            replacement_directives.push((directive.clone(), replacement_directive))
        }
    }

    for (old_directive, new_directive) in replacement_directives {
        object_or_interface_field_definition_position.remove_directive(schema, &old_directive);
        if let Some(new_directive) = new_directive {
            object_or_interface_field_definition_position
                .insert_directive(schema, new_directive)?;
        }
    }
    Ok(())
}

/// Removes any non-external leaf fields from the selection set, returning true if the selection
/// set was modified.
fn remove_non_external_leaf_fields(
    schema: &FederationSchema,
    selection_set: &mut executable::SelectionSet,
) -> Result<bool, FederationError> {
    let federation_spec_definition = get_federation_spec_definition_from_subgraph(schema)?;
    let external_directive_definition_name = federation_spec_definition
        .external_directive_definition(schema)?
        .name
        .clone();
    remove_non_external_leaf_fields_internal(
        schema,
        &external_directive_definition_name,
        selection_set,
    )
}

fn remove_non_external_leaf_fields_internal(
    schema: &FederationSchema,
    external_directive_definition_name: &Name,
    selection_set: &mut executable::SelectionSet,
) -> Result<bool, FederationError> {
    let mut is_modified = false;
    let mut errors = MultipleFederationErrors { errors: Vec::new() };
    selection_set.selections.retain_mut(|selection| {
        let child_selection_set = match selection {
            executable::Selection::Field(field) => {
                match is_external_or_has_external_implementations(
                    schema,
                    external_directive_definition_name,
                    &selection_set.ty,
                    field,
                ) {
                    Ok(is_external) => {
                        if is_external {
                            // Either the field or one of its implementors is external, so we keep
                            // the entire selection in that case.
                            return true;
                        }
                    }
                    Err(error) => {
                        errors.push(error);
                        return false;
                    }
                };
                if field_selections(field).is_empty() {
                    // An empty selection set means this is a leaf field. We would have returned
                    // earlier if this were external, so this is a non-external leaf field.
                    is_modified = true;
                    return false;
                }
                field.make_mut().selection_set_mut()
            }
            executable::Selection::InlineFragment(inline_fragment) => {
                &mut inline_fragment.make_mut().selection_set
            }
            executable::Selection::FragmentSpread(_) => {
                errors.push(
                    SingleFederationError::Internal {
                        message: "Unexpectedly found named fragment in FieldSet scalar".to_owned(),
                    }
                    .into(),
                );
                return false;
            }
        };
        // At this point, we either have a non-leaf non-external field, or an inline fragment. In
        // either case, we recurse into its selection set.
        match remove_non_external_leaf_fields_internal(
            schema,
            external_directive_definition_name,
            child_selection_set,
        ) {
            Ok(is_child_modified) => {
                if is_child_modified {
                    is_modified = true;
                }
            }
            Err(error) => {
                errors.push(error);
                return false;
            }
        }
        // If the recursion resulted in the selection set becoming empty, we remove this selection.
        // Note that it shouldn't have started out empty, so if it became empty, is_child_modified
        // would have been true, which means is_modified has already been set appropriately.
        !child_selection_set.selections.is_empty()
    });
    if errors.errors.is_empty() {
        Ok(is_modified)
    } else {
        Err(errors.into())
    }
}

fn is_external_or_has_external_implementations(
    schema: &FederationSchema,
    external_directive_definition_name: &Name,
    parent_type_name: &NamedType,
    selection: &Node<executable::Field>,
) -> Result<bool, FederationError> {
    let type_pos: CompositeTypeDefinitionPosition =
        schema.get_type(parent_type_name)?.try_into()?;
    let field_pos = type_pos.field(selection.name.clone())?;
    let field = field_pos.get(schema.schema())?;
    if field.directives.has(external_directive_definition_name) {
        return Ok(true);
    }
    if let FieldDefinitionPosition::Interface(field_pos) = field_pos {
        for runtime_object_pos in schema.possible_runtime_types(field_pos.parent().into())? {
            let runtime_field_pos = runtime_object_pos.field(field_pos.field_name.clone());
            let runtime_field = runtime_field_pos.get(schema.schema())?;
            if runtime_field
                .directives
                .has(external_directive_definition_name)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

static DEBUG_SUBGRAPHS_ENV_VARIABLE_NAME: &str = "APOLLO_FEDERATION_DEBUG_SUBGRAPHS";

fn maybe_dump_subgraph_schema(subgraph: FederationSubgraph, message: &mut String) {
    // NOTE: The std::fmt::write returns an error, but writing to a string will never return an
    // error, so the result is dropped.
    _ = match std::env::var(DEBUG_SUBGRAPHS_ENV_VARIABLE_NAME).map(|v| v.parse::<bool>()) {
        Ok(Ok(true)) => {
            let time = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
            let filename = format!("extracted-subgraph-{}-{time}.graphql", subgraph.name,);
            let contents = subgraph.schema.schema().to_string();
            match std::fs::write(&filename, contents) {
                Ok(_) => write!(
                    message,
                    "The (invalid) extracted subgraph has been written in: {filename}."
                ),
                Err(e) => write!(
                    message,
                    r#"Was not able to print generated subgraph for "{}" because: {e}"#,
                    subgraph.name
                ),
            }
        }
        _ => write!(
            message,
            "Re-run with environment variable '{DEBUG_SUBGRAPHS_ENV_VARIABLE_NAME}' set to 'true' to extract the invalid subgraph"
        ),
    };
}

#[cfg(test)]
mod tests {
    use apollo_compiler::Schema;
    use apollo_compiler::name;
    use insta::assert_snapshot;

    use crate::ValidFederationSubgraphs;
    use crate::error::FederationError;
    use crate::error::SingleFederationError;
    use crate::schema::FederationSchema;

    // JS PORT NOTE: these tests were ported from
    // https://github.com/apollographql/federation/blob/3e2c845c74407a136b9e0066e44c1ad1467d3013/internals-js/src/__tests__/extractSubgraphsFromSupergraph.test.ts

    #[test]
    fn handles_types_having_no_fields_referenced_by_other_interfaces_in_a_subgraph_correctly() {
        /*
         * JS PORT NOTE: the original test used a Federation 1 supergraph.
         * The following supergraph has been generated from:

        federation_version: =2.6.0
        subgraphs:
            a:
                routing_url: http://a
                schema:
                    sdl: |
                        type Query {
                            q: A
                        }

                        interface A {
                            a: B
                        }

                        type B {
                            b: C @provides(fields: "c")
                        }

                        type C {
                            c: String
                        }
            b:
                routing_url: http://b
                schema:
                    sdl: |
                        type C {
                            c: String
                        }
            c:
                routing_url: http://c
                schema:
                    sdl: |
                        type D {
                            d: String
                        }

         * This tests is almost identical to the 'handles types having no fields referenced by other objects in a subgraph correctly'
         * one, except that the reference to the type being removed is in an interface, to make double-sure this case is
         * handled as well.
         */

        let supergraph = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
              query: Query
            }

            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            interface A
              @join__type(graph: A)
            {
              a: B
            }

            type B
              @join__type(graph: A)
            {
              b: C
            }

            type C
              @join__type(graph: A)
              @join__type(graph: B)
            {
              c: String
            }

            type D
              @join__type(graph: C)
            {
              d: String
            }

            scalar join__FieldSet

            enum join__Graph {
              A @join__graph(name: "a", url: "http://a")
              B @join__graph(name: "b", url: "http://b")
              C @join__graph(name: "c", url: "http://c")
            }

            scalar link__Import

            enum link__Purpose {
              """
              `SECURITY` features provide metadata necessary to securely resolve fields.
              """
              SECURITY

              """
              `EXECUTION` features provide metadata necessary for operation execution.
              """
              EXECUTION
            }

            type Query
              @join__type(graph: A)
              @join__type(graph: B)
              @join__type(graph: C)
            {
              q: A @join__field(graph: A)
            }
        "#;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let ValidFederationSubgraphs { subgraphs } = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap();

        assert_eq!(subgraphs.len(), 3);

        let a = subgraphs.get("a").unwrap();
        // JS PORT NOTE: the original tests used the equivalent of `get_type`,
        // so we have to be careful about using `get_interface` here.
        assert!(a.schema.schema().get_interface("A").is_some());
        assert!(a.schema.schema().get_object("B").is_some());

        let b = subgraphs.get("b").unwrap();
        assert!(b.schema.schema().get_interface("A").is_none());
        assert!(b.schema.schema().get_object("B").is_none());

        let c = subgraphs.get("c").unwrap();
        assert!(c.schema.schema().get_interface("A").is_none());
        assert!(c.schema.schema().get_object("B").is_none());
    }

    #[test]
    fn handles_types_having_no_fields_referenced_by_other_unions_in_a_subgraph_correctly() {
        /*
         * JS PORT NOTE: the original test used a Federation 1 supergraph.
         * The following supergraph has been generated from:

        federation_version: =2.6.0
        subgraphs:
            a:
                routing_url: http://a
                schema:
                    sdl: |
                        type Query {
                            q: A
                        }

                        union A = B | C

                        type B {
                            b: D @provides(fields: "d")
                        }

                        type C {
                            c: D @provides(fields: "d")
                        }

                        type D {
                            d: String
                        }
            b:
                routing_url: http://b
                schema:
                    sdl: |
                        type D {
                            d: String
                        }

         * This tests is similar identical to 'handles types having no fields referenced by other objects in a subgraph correctly'
         * but the reference to the type being removed is a union, one that should be fully removed.
         */

        let supergraph = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
              query: Query
            }

            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            union A
              @join__type(graph: A)
              @join__unionMember(graph: A, member: "B")
              @join__unionMember(graph: A, member: "C")
             = B | C

            type B
              @join__type(graph: A)
            {
              b: D
            }

            type C
              @join__type(graph: A)
            {
              c: D
            }

            type D
              @join__type(graph: A)
              @join__type(graph: B)
            {
              d: String
            }

            scalar join__FieldSet

            enum join__Graph {
              A @join__graph(name: "a", url: "http://a")
              B @join__graph(name: "b", url: "http://b")
            }

            scalar link__Import

            enum link__Purpose {
              """
              `SECURITY` features provide metadata necessary to securely resolve fields.
              """
              SECURITY

              """
              `EXECUTION` features provide metadata necessary for operation execution.
              """
              EXECUTION
            }

            type Query
              @join__type(graph: A)
              @join__type(graph: B)
            {
              q: A @join__field(graph: A)
            }
        "#;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let ValidFederationSubgraphs { subgraphs } = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap();

        assert_eq!(subgraphs.len(), 2);

        let a = subgraphs.get("a").unwrap();
        // JS PORT NOTE: the original tests used the equivalent of `get_type`,
        // so we have to be careful about using `get_union` here.
        assert!(a.schema.schema().get_union("A").is_some());
        assert!(a.schema.schema().get_object("B").is_some());
        assert!(a.schema.schema().get_object("C").is_some());
        assert!(a.schema.schema().get_object("D").is_some());

        let b = subgraphs.get("b").unwrap();
        assert!(b.schema.schema().get_union("A").is_none());
        assert!(b.schema.schema().get_object("B").is_none());
        assert!(b.schema.schema().get_object("C").is_none());
        assert!(b.schema.schema().get_object("D").is_some());
    }

    // JS PORT NOTE: the "handles types having only some of their fields removed in a subgraph correctly"
    // test isn't relevant to Federation 2 supergraphs. Fed 1 supergraphs don't annotate all types with
    // the associated subgraphs, so extraction sometimes required guessing about which types to bring
    // into each subgraph.

    #[test]
    fn handles_unions_types_having_no_members_in_a_subgraph_correctly() {
        /*
         * JS PORT NOTE: the original test used a Federation 1 supergraph.
         * The following supergraph has been generated from:

        federation_version: =2.6.0
        subgraphs:
            a:
                routing_url: http://a
                schema:
                    sdl: |
                        type Query {
                            q: A
                        }

                        union A = B | C

                        type B @key(fields: "b { d }") {
                            b: D
                        }

                        type C @key(fields: "c { d }") {
                            c: D
                        }

                        type D {
                            d: String
                        }
            b:
                routing_url: http://b
                schema:
                    sdl: |
                        type D {
                            d: String
                        }

         * This tests is similar to the other test with unions, but because its members are entries, the
         * members themself with have a join__owner, and that means the removal will hit a different
         * code path (technically, the union A will be "removed" directly by `extractSubgraphsFromSupergraph`
         * instead of being removed indirectly through the removal of its members).
         */

        let supergraph = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
              query: Query
            }

            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            union A
              @join__type(graph: A)
              @join__unionMember(graph: A, member: "B")
              @join__unionMember(graph: A, member: "C")
             = B | C

            type B
              @join__type(graph: A, key: "b { d }")
            {
              b: D
            }

            type C
              @join__type(graph: A, key: "c { d }")
            {
              c: D
            }

            type D
              @join__type(graph: A)
              @join__type(graph: B)
            {
              d: String
            }

            scalar join__FieldSet

            enum join__Graph {
              A @join__graph(name: "a", url: "http://a")
              B @join__graph(name: "b", url: "http://b")
            }

            scalar link__Import

            enum link__Purpose {
              """
              `SECURITY` features provide metadata necessary to securely resolve fields.
              """
              SECURITY

              """
              `EXECUTION` features provide metadata necessary for operation execution.
              """
              EXECUTION
            }

            type Query
              @join__type(graph: A)
              @join__type(graph: B)
            {
              q: A @join__field(graph: A)
            }
        "#;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let ValidFederationSubgraphs { subgraphs } = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap();

        assert_eq!(subgraphs.len(), 2);

        let a = subgraphs.get("a").unwrap();
        // JS PORT NOTE: the original tests used the equivalent of `get_type`,
        // so we have to be careful about using `get_union` here.
        assert!(a.schema.schema().get_union("A").is_some());
        assert!(a.schema.schema().get_object("B").is_some());
        assert!(a.schema.schema().get_object("C").is_some());
        assert!(a.schema.schema().get_object("D").is_some());

        let b = subgraphs.get("b").unwrap();
        assert!(b.schema.schema().get_union("A").is_none());
        assert!(b.schema.schema().get_object("B").is_none());
        assert!(b.schema.schema().get_object("C").is_none());
        assert!(b.schema.schema().get_object("D").is_some());
    }

    #[test]
    fn rejects_supergraphs_using_join_v0_2() {
        let supergraph = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.2", for: EXECUTION)
            {
              query: Query
            }

            directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION
            directive @join__graph(name: String!, url: String!) on ENUM_VALUE
            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE
            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            enum link__Purpose {
              SECURITY
              EXECUTION
            }

            scalar join__FieldSet
            scalar link__Import

            enum join__Graph {
              A @join__graph(name: "a", url: "http://a")
            }

            type Query @join__type(graph: A) {
              field: String @join__field(graph: A)
            }
        "#;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let error = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap_err();
        assert!(
            matches!(
                error,
                FederationError::SingleFederationError(
                    SingleFederationError::UnsupportedFederationVersion { .. }
                )
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(
            error.to_string(),
            "Supergraphs using join spec v0.2 are not supported (minimum supported version is v0.3). Please recompose your supergraph with federation version 2.3 or greater"
        );
    }

    #[test]
    fn preserves_default_values_of_input_object_fields() {
        let supergraph = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
            {
              query: Query
            }

            directive @join__field(graph: join__Graph!, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR
            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION
            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            input Input
              @join__type(graph: SERVICE)
            {
              a: Int! = 1234
            }

            scalar join__FieldSet

            enum join__Graph {
              SERVICE @join__graph(name: "service", url: "")
            }

            scalar link__Import

            enum link__Purpose {
              """
              `SECURITY` features provide metadata necessary to securely resolve fields.
              """
              SECURITY

              """
              `EXECUTION` features provide metadata necessary for operation execution.
              """
              EXECUTION
            }

            type Query
              @join__type(graph: SERVICE)
            {
              field(input: Input!): String
            }
        "#;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let ValidFederationSubgraphs { subgraphs } = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap();

        assert_eq!(subgraphs.len(), 1);
        let subgraph = subgraphs.get("service").unwrap();
        let input_type = subgraph.schema.schema().get_input_object("Input").unwrap();
        let input_field_a = input_type
            .fields
            .iter()
            .find(|(name, _)| name == &&name!("a"))
            .unwrap();
        assert_eq!(
            input_field_a.1.default_value.as_ref().unwrap().to_i32(),
            Some(1234)
        );
    }

    // JS PORT NOTE: the "throw meaningful error for invalid federation directive fieldSet"
    // test checked an error condition that can appear only in a Federation 1 supergraph.

    // JS PORT NOTE: the "throw meaningful error for type erased from supergraph due to extending an entity without a key"
    // test checked an error condition that can appear only in a Federation 1 supergraph.

    #[test]
    fn types_that_are_empty_because_of_overridden_fields_are_erased() {
        let supergraph = r#"
            schema
              @link(url: "https://specs.apollo.dev/link/v1.0")
              @link(url: "https://specs.apollo.dev/join/v0.3", for: EXECUTION)
              @link(url: "https://specs.apollo.dev/tag/v0.3")
            {
              query: Query
            }

            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION | SCHEMA
            input Input
              @join__type(graph: B)
            {
              a: Int! = 1234
            }

            scalar join__FieldSet

            enum join__Graph {
              A @join__graph(name: "a", url: "")
              B @join__graph(name: "b", url: "")
            }

            scalar link__Import

            enum link__Purpose {
              """
              `SECURITY` features provide metadata necessary to securely resolve fields.
              """
              SECURITY

              """
              `EXECUTION` features provide metadata necessary for operation execution.
              """
              EXECUTION
            }

            type Query
              @join__type(graph: A)
            {
              field: String
            }

            type User
              @join__type(graph: A)
              @join__type(graph: B)
            {
              foo: String @join__field(graph: A, override: "b")

              bar: String @join__field(graph: A)

              baz: String @join__field(graph: A)
            }
      "#;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let ValidFederationSubgraphs { subgraphs } = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap();

        let subgraph = subgraphs.get("a").unwrap();
        let user_type = subgraph.schema.schema().get_object("User");
        assert!(user_type.is_some());

        let subgraph = subgraphs.get("b").unwrap();
        let user_type = subgraph.schema.schema().get_object("User");
        assert!(user_type.is_none());
    }

    #[test]
    fn test_join_directives() {
        let supergraph = r###"schema
                @link(url: "https://specs.apollo.dev/link/v1.0")
                @link(url: "https://specs.apollo.dev/join/v0.5", for: EXECUTION)
                @join__directive(graphs: [SUBGRAPH], name: "link", args: {url: "https://specs.apollo.dev/connect/v0.2", import: ["@connect"]})
            {
                query: Query
            }

            directive @join__directive(graphs: [join__Graph!], name: String!, args: join__DirectiveArguments) repeatable on SCHEMA | OBJECT | INTERFACE | FIELD_DEFINITION

            directive @join__enumValue(graph: join__Graph!) repeatable on ENUM_VALUE

            directive @join__field(graph: join__Graph, requires: join__FieldSet, provides: join__FieldSet, type: String, external: Boolean, override: String, usedOverridden: Boolean, overrideLabel: String, contextArguments: [join__ContextArgument!]) repeatable on FIELD_DEFINITION | INPUT_FIELD_DEFINITION

            directive @join__graph(name: String!, url: String!) on ENUM_VALUE

            directive @join__implements(graph: join__Graph!, interface: String!) repeatable on OBJECT | INTERFACE

            directive @join__type(graph: join__Graph!, key: join__FieldSet, extension: Boolean! = false, resolvable: Boolean! = true, isInterfaceObject: Boolean! = false) repeatable on OBJECT | INTERFACE | UNION | ENUM | INPUT_OBJECT | SCALAR

            directive @join__unionMember(graph: join__Graph!, member: String!) repeatable on UNION

            directive @link(url: String, as: String, for: link__Purpose, import: [link__Import]) repeatable on SCHEMA

            input join__ContextArgument {
                name: String!
                type: String!
                context: String!
                selection: join__FieldValue!
            }

            scalar join__DirectiveArguments

            scalar join__FieldSet

            scalar join__FieldValue

            enum join__Graph {
                SUBGRAPH @join__graph(name: "subgraph", url: "none")
                SUBGRAPH2 @join__graph(name: "subgraph2", url: "none")
            }

            scalar link__Import

            enum link__Purpose {
                """
                `SECURITY` features provide metadata necessary to securely resolve fields.
                """
                SECURITY

                """
                `EXECUTION` features provide metadata necessary for operation execution.
                """
                EXECUTION
            }

            type Query
                @join__type(graph: SUBGRAPH)
                @join__type(graph: SUBGRAPH2)
            {
                f: String
                    @join__field(graph: SUBGRAPH)
                    @join__directive(graphs: [SUBGRAPH], name: "connect", args: {http: {GET: "http://localhost/"}, selection: "$"})
                i: I
                    @join__field(graph: SUBGRAPH2)
            }

            type T
                @join__type(graph: SUBGRAPH)
                @join__directive(graphs: [SUBGRAPH], name: "connect", args: {http: {GET: "http://localhost/{$batch.id}"}, selection: "$"})
            {
                id: ID!
                f: String
            }

            interface I
                @join__type(graph: SUBGRAPH2, key: "f")
                @join__type(graph: SUBGRAPH, isInterfaceObject: true)
                @join__directive(graphs: [SUBGRAPH], name: "connect", args: {http: {GET: "http://localhost/{$this.id}"}, selection: "f"})
            {
                f: String
            }

            type A implements I
                @join__type(graph: SUBGRAPH2)
            {
                f: String
            }

            type B implements I
                @join__type(graph: SUBGRAPH2)
            {
                f: String
            }
        "###;

        let schema = Schema::parse(supergraph, "supergraph.graphql").unwrap();
        let ValidFederationSubgraphs { subgraphs } = super::extract_subgraphs_from_supergraph(
            &FederationSchema::new(schema).unwrap(),
            Some(true),
        )
        .unwrap();

        let subgraph = subgraphs.get("subgraph").unwrap();
        assert_snapshot!(subgraph.schema.schema().schema_definition.directives, @r#" @link(url: "https://specs.apollo.dev/link/v1.0") @link(url: "https://specs.apollo.dev/federation/v3.0", import: ["@key", "@requires", "@provides", "@external", "@tag", "@extends", "@shareable", "@inaccessible", "@override", "@composeDirective", "@interfaceObject"]) @link(url: "https://specs.apollo.dev/connect/v0.2", import: ["@connect"])"#);
        assert_snapshot!(subgraph.schema.schema().type_field("Query", "f").unwrap().directives, @r#" @connect(http: {GET: "http://localhost/"}, selection: "$")"#);
        assert_snapshot!(subgraph.schema.schema().get_object("T").unwrap().directives, @r#" @connect(http: {GET: "http://localhost/{$batch.id}"}, selection: "$")"#);
        assert_snapshot!(subgraph.schema.schema().get_object("I").unwrap().directives, @r#" @interfaceObject @connect(http: {GET: "http://localhost/{$this.id}"}, selection: "f")"#);
    }
}
