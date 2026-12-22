use std::sync::LazyLock;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::executable::Field;
use apollo_compiler::executable::FieldSet;
use apollo_compiler::executable::Selection;
use apollo_compiler::executable::SelectionSet;
use apollo_compiler::name;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::FieldDefinition;
use apollo_compiler::validation::DiagnosticList;
use apollo_compiler::validation::Valid;
use indexmap::IndexMap;
use indexmap::IndexSet;
use regex::Regex;

use crate::bail;
use crate::error::CompositionError;
use crate::error::FederationError;
use crate::error::HasLocations;
use crate::error::Locations;
use crate::error::SingleFederationError;
use crate::schema::FederationSchema;
use crate::schema::position::CompositeTypeDefinitionPosition;
use crate::schema::position::FieldArgumentDefinitionPosition;
use crate::schema::position::InterfaceTypeDefinitionPosition;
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
    // really requested from _other_ subgraphs (by definition of @requires really), and validity
    // within the @requires-declaring subgraph does not entail validity for all subgraphs that would
    // have to provide those "requirements". So every @requires is re-validated against the subgraphs
    // resolving its fields and against the supergraph, to guarantee it will always work at runtime.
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
            let requires_arguments = subgraph
                .metadata()
                .federation_spec_definition()
                .requires_directive_arguments(requires_directive)?;
            let requires_directive_locations = requires_directive.locations(subgraph);
            for (message, other_locations) in requires_field_set_errors(
                supergraph_schema,
                &parent_field_pos.type_name,
                requires_arguments.fields,
                subgraphs,
            ) {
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
        }
        validate_from_context_selections(supergraph_schema, subgraph, subgraphs, errors)?;
    }
    Ok(())
}

/// Why a schema rejects the arguments a selection passes to a field.
#[derive(PartialEq, Eq, Hash)]
enum ArgumentProblem {
    UndefinedArgument(String),
    MissingArgument(String),
    /// A diagnostic message from `apollo-compiler` about an argument's value.
    InvalidValue(String),
}

impl ArgumentProblem {
    /// The kind of problem is recovered from the message, since `apollo-compiler` does not expose
    /// its diagnostics as data. A message change there only costs the more specific wording.
    fn from_diagnostic(message: String, field: &Field) -> Option<Self> {
        if let Some(captures) = APOLLO_COMPILER_UNDEFINED_ARGUMENT_PATTERN.captures(&message) {
            return Some(Self::UndefinedArgument(captures[1].to_string()));
        }
        if let Some(captures) = APOLLO_COMPILER_REQUIRED_ARGUMENT_PATTERN.captures(&message) {
            let argument_name = &captures[1];
            // A null for a required argument is also reported as an invalid value, which explains
            // the problem better.
            return field
                .specified_argument_by_name(argument_name)
                .is_none()
                .then(|| Self::MissingArgument(argument_name.to_string()));
        }
        Some(Self::InvalidValue(message))
    }

    fn message(&self, type_name: &Name, field_name: &Name, rejected_by: &str) -> String {
        match self {
            Self::UndefinedArgument(argument_name) => format!(
                "cannot provide a value for argument \"{argument_name}\" of field \"{type_name}.{field_name}\" as argument \"{argument_name}\" is not defined in {rejected_by}",
            ),
            Self::MissingArgument(argument_name) => format!(
                "no value provided for argument \"{argument_name}\" of field \"{type_name}.{field_name}\" but a value is mandatory as \"{argument_name}\" is required in {rejected_by}",
            ),
            Self::InvalidValue(message) => format!(
                "the arguments of field \"{type_name}.{field_name}\" are not valid in {rejected_by}: {message}",
            ),
        }
    }
}

/// The problems with fetching a `@requires` field set, keyed by message, with the locations of the
/// definitions causing each one.
fn requires_field_set_errors(
    supergraph_schema: &FederationSchema,
    parent_type_name: &Name,
    fields: &str,
    subgraphs: &[Subgraph<Validated>],
) -> IndexMap<String, Locations> {
    match parse_in_supergraph(supergraph_schema, parent_type_name, fields) {
        Ok(field_set) => field_set_errors(supergraph_schema, &field_set, subgraphs),
        Err(errors) => errors,
    }
}

/// Same as [`requires_field_set_errors`], for a `@fromContext` selection on a type setting the
/// context.
fn context_selection_errors(
    supergraph_schema: &FederationSchema,
    context_type_name: &Name,
    selection: &str,
    subgraphs: &[Subgraph<Validated>],
) -> Result<IndexMap<String, Locations>, FederationError> {
    let mut field_set = match parse_in_supergraph(supergraph_schema, context_type_name, selection) {
        Ok(field_set) => field_set,
        Err(errors) => return Ok(errors),
    };
    // A selection can have a fragment for each type setting the context. Like the planner, only
    // keep those that can apply to this one, since the others would make the selection invalid.
    let runtime_types = supergraph_schema
        .possible_runtime_types(supergraph_schema.get_type(context_type_name)?.try_into()?)?;
    field_set
        .selection_set
        .selections
        .retain(|selection| match selection {
            Selection::InlineFragment(fragment) => {
                fragment.type_condition.as_ref().is_none_or(|type_name| {
                    runtime_types.contains(&ObjectTypeDefinitionPosition::new(type_name.clone()))
                })
            }
            _ => true,
        });
    Ok(field_set_errors(supergraph_schema, &field_set, subgraphs))
}

/// The planner parses selections against the supergraph, where a field can have a more general
/// type than in the subgraph declaring the selection. That changes which types resolve its
/// subselections, and can make the selection invalid.
fn parse_in_supergraph(
    supergraph_schema: &FederationSchema,
    parent_type_name: &Name,
    selection: &str,
) -> Result<FieldSet, IndexMap<String, Locations>> {
    FieldSet::parse(
        Valid::assume_valid_ref(supergraph_schema.schema()),
        parent_type_name.clone(),
        selection,
        FIELD_SET_PATH,
    )
    .map_err(|error| supergraph_errors(&error.errors))
}

fn field_set_errors(
    supergraph_schema: &FederationSchema,
    field_set: &FieldSet,
    subgraphs: &[Subgraph<Validated>],
) -> IndexMap<String, Locations> {
    let errors = selection_argument_errors(supergraph_schema, field_set, subgraphs);
    if !errors.is_empty() {
        return errors;
    }
    // Merging can also invalidate more than arguments. For example, a fragment's type condition
    // may not overlap the merged type of the field containing it.
    match field_set.validate(Valid::assume_valid_ref(supergraph_schema.schema())) {
        Ok(()) => IndexMap::default(),
        Err(diagnostics) => supergraph_errors(&diagnostics),
    }
}

fn supergraph_errors(diagnostics: &DiagnosticList) -> IndexMap<String, Locations> {
    diagnostics
        .iter()
        .map(|diagnostic| {
            (
                format!("not valid in the supergraph: {}", diagnostic.error),
                Locations::new(),
            )
        })
        .collect()
}

/// Reports `@fromContext` selections that cannot be fetched. They are fetched like a `@requires`
/// field set, so they have to be valid in the same schemas.
fn validate_from_context_selections(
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
        // The planner never fetches the selection when another subgraph resolves the field.
        if let FieldArgumentDefinitionPosition::Object(argument) = &from_context.target
            && is_overridden(
                subgraph,
                subgraphs,
                &argument.type_name,
                &argument.field_name,
            )
        {
            continue;
        }
        let mut selection_errors: IndexMap<String, Locations> = IndexMap::default();
        for context_type in context_types {
            selection_errors.extend(context_selection_errors(
                supergraph_schema,
                context_type,
                &selection,
                subgraphs,
            )?);
        }
        if selection_errors.is_empty() {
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
        for (message, other_locations) in selection_errors {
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

/// The problems with the arguments in a `@requires` or `@fromContext` selection, keyed by message,
/// with the locations of the definitions causing each one. Each literal is sent as is to a
/// subgraph resolving the field, so it has to be valid there and not just in the supergraph.
fn selection_argument_errors(
    supergraph_schema: &FederationSchema,
    field_set: &FieldSet,
    subgraphs: &[Subgraph<Validated>],
) -> IndexMap<String, Locations> {
    let mut fields = Vec::new();
    collect_fields(&field_set.selection_set, &mut fields);
    let mut errors = IndexMap::default();
    for (type_name, field) in fields {
        for (problem, rejections) in
            field_argument_problems(supergraph_schema, subgraphs, type_name, field)
        {
            let message = problem.message(
                type_name,
                &field.name,
                &describe_rejections(&rejections, type_name, &field.name),
            );
            let locations = rejections
                .iter()
                .flat_map(|rejection| rejection.subgraph.node_locations(rejection.definition))
                .collect();
            errors.entry(message).or_insert(locations);
        }
    }
    errors
}

/// A subgraph's definition of a field selected in a `@requires` or `@fromContext` selection.
#[derive(Clone)]
struct FieldCandidate<'a> {
    subgraph: &'a Subgraph<Validated>,
    /// The object type the definition is on. It differs from the type the selection names when
    /// that is abstract, or when an `@interfaceObject` stands in for it.
    type_name: Name,
    definition: &'a Node<FieldDefinition>,
    /// Whether the planner can fetch this definition, and so send the argument values to it.
    resolves: bool,
}

fn field_candidates<'a>(
    supergraph_schema: &FederationSchema,
    subgraphs: &'a [Subgraph<Validated>],
    type_name: &Name,
    field_name: &Name,
) -> Vec<FieldCandidate<'a>> {
    let mut candidates = Vec::new();
    for subgraph in subgraphs {
        for object_type in resolving_object_types(supergraph_schema, subgraph, type_name) {
            let field_pos = object_type.field(field_name.clone());
            let Some(definition) = field_pos.try_get(subgraph.schema().schema()) else {
                continue;
            };
            let resolves = !subgraph
                .metadata()
                .is_field_fully_external(&field_pos.into())
                && !is_overridden(subgraph, subgraphs, &object_type.type_name, field_name);
            candidates.push(FieldCandidate {
                subgraph,
                type_name: object_type.type_name,
                definition,
                resolves,
            });
        }
    }
    candidates
}

/// The problems with the arguments of `field`, with the definitions causing each one. There are
/// no such definitions when only the supergraph rejects the arguments, for example because of an
/// input type from a subgraph that does not define the field.
fn field_argument_problems<'a>(
    supergraph_schema: &FederationSchema,
    subgraphs: &'a [Subgraph<Validated>],
    type_name: &Name,
    field: &Field,
) -> IndexMap<ArgumentProblem, Vec<FieldCandidate<'a>>> {
    let (resolving, unresolving): (Vec<_>, Vec<_>) =
        field_candidates(supergraph_schema, subgraphs, type_name, &field.name)
            .into_iter()
            .partition(|candidate| candidate.resolves);
    let problems = candidate_problems(resolving, field);
    if !problems.is_empty() {
        return problems;
    }
    // Input types are also merged from subgraphs that do not resolve the field, so the supergraph
    // can reject a value that every resolving subgraph accepts. Blame the subgraphs that reject it
    // for the same reason.
    let supergraph = Valid::assume_valid_ref(supergraph_schema.schema());
    let Ok(supergraph_definition) = supergraph.type_field(type_name, &field.name) else {
        return problems;
    };
    let mut blamed = candidate_problems(unresolving, field);
    argument_problems(supergraph, type_name, supergraph_definition, field)
        .into_iter()
        .map(|problem| {
            let candidates = blamed.swap_remove(&problem).unwrap_or_default();
            (problem, candidates)
        })
        .collect()
}

fn candidate_problems<'a>(
    candidates: Vec<FieldCandidate<'a>>,
    field: &Field,
) -> IndexMap<ArgumentProblem, Vec<FieldCandidate<'a>>> {
    let mut problems: IndexMap<_, Vec<_>> = IndexMap::default();
    for candidate in candidates {
        let schema = candidate.subgraph.validated_schema().schema();
        for problem in argument_problems(schema, &candidate.type_name, candidate.definition, field)
        {
            problems.entry(problem).or_default().push(candidate.clone());
        }
    }
    problems
}

/// Validates the arguments of `field` as if it was selected on `type_name` in `schema`.
fn argument_problems(
    schema: &Valid<Schema>,
    type_name: &Name,
    definition: &Node<FieldDefinition>,
    field: &Field,
) -> IndexSet<ArgumentProblem> {
    if field.arguments.is_empty() && definition.arguments.is_empty() {
        return IndexSet::default();
    }
    let mut selected = Field::new(field.name.clone(), definition.clone())
        .with_arguments(field.arguments.iter().cloned());
    // The real subselection is not used, since it may not be valid in this schema. This fails for
    // leaf types, which must not have a subselection.
    if let Ok(typename) = SelectionSet::new(definition.ty.inner_named_type().clone())
        .new_field(schema, name!("__typename"))
    {
        selected = selected.with_selection(typename);
    }
    let mut selection_set = SelectionSet::new(type_name.clone());
    selection_set.push(selected);
    let field_set = FieldSet {
        sources: Default::default(),
        selection_set,
    };
    let Err(diagnostics) = field_set.validate(schema) else {
        return IndexSet::default();
    };
    diagnostics
        .iter()
        .filter_map(|diagnostic| {
            ArgumentProblem::from_diagnostic(diagnostic.error.to_string(), field)
        })
        .collect()
}

/// Names the subgraphs rejecting an argument for an error message. A subgraph can lack the field
/// on the type the selection names and still resolve it through other types, such as the
/// implementations of an interface, so those are named too to explain why it is blamed.
fn describe_rejections(
    rejections: &[FieldCandidate],
    type_name: &Name,
    field_name: &Name,
) -> String {
    let subgraph_names = rejections
        .iter()
        .map(|rejection| rejection.subgraph.name.as_str())
        .collect::<IndexSet<_>>();
    if subgraph_names.is_empty() {
        return "the supergraph".to_string();
    }
    let verb = if subgraph_names.len() == 1 {
        "resolves"
    } else {
        "resolve"
    };
    let subgraphs = human_readable_subgraph_names(subgraph_names.into_iter());
    let resolving_types = rejections
        .iter()
        .filter(|rejection| rejection.resolves && rejection.type_name != *type_name)
        .map(|rejection| &rejection.type_name)
        .collect::<IndexSet<_>>();
    if resolving_types.is_empty() {
        return subgraphs;
    }
    let coordinates = human_readable_list(
        resolving_types
            .iter()
            .map(|object_type| format!("\"{object_type}.{field_name}\"")),
        Default::default(),
    );
    format!("{subgraphs}, which {verb} \"{type_name}.{field_name}\" through {coordinates}")
}

/// The object types in `subgraph` whose fields the query planner fetches for a field of
/// `type_name`. For an interface or union these are its possible types in the supergraph, since
/// the subgraph's interface may not declare the field and its objects may not implement the
/// interface there. For an object type the subgraph does not define, the `@interfaceObject` types
/// of the interfaces it implements stand in for it. These can be interfaces other than
/// `type_name`, and one can stand in for several implementations.
fn resolving_object_types(
    supergraph_schema: &FederationSchema,
    subgraph: &Subgraph<Validated>,
    type_name: &Name,
) -> IndexSet<ObjectTypeDefinitionPosition> {
    let schema = subgraph.schema();
    if let Ok(TypeDefinitionPosition::Object(object_type)) = schema.get_type(type_name) {
        return IndexSet::from_iter([object_type]);
    }
    let Some(composite_type) = supergraph_schema
        .get_type(type_name)
        .ok()
        .and_then(|type_pos| CompositeTypeDefinitionPosition::try_from(type_pos).ok())
    else {
        return IndexSet::default();
    };
    supergraph_schema
        .possible_runtime_types(composite_type)
        .unwrap_or_default()
        .into_iter()
        .flat_map(
            |object_type| match schema.get_type(&object_type.type_name) {
                Ok(TypeDefinitionPosition::Object(_)) => vec![object_type],
                _ => interface_objects_for(supergraph_schema, subgraph, &object_type),
            },
        )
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
        let federation_spec = other.metadata().federation_spec_definition();
        field.directives.get_all(&override_name).any(|directive| {
            federation_spec
                .override_directive_arguments(directive)
                .is_ok_and(|arguments| arguments.from == subgraph.name && arguments.label.is_none())
        })
    })
}

fn collect_fields<'a>(selection_set: &'a SelectionSet, out: &mut Vec<(&'a Name, &'a Field)>) {
    for selection in &selection_set.selections {
        match selection {
            Selection::Field(field) => {
                out.push((&selection_set.ty, field));
                if let Some(selection_set) = &field.selection_set {
                    collect_fields(selection_set, out);
                }
            }
            Selection::InlineFragment(fragment) => {
                collect_fields(&fragment.selection_set, out);
            }
            // Field sets cannot contain named fragments.
            Selection::FragmentSpread(_) => {}
        }
    }
}

const FIELD_SET_PATH: &str = "field_set.graphql";

// This matches the error message for `DiagnosticData::UndefinedArgument` as defined in
// https://github.com/apollographql/apollo-rs/blob/apollo-compiler%401.28.0/crates/apollo-compiler/src/validation/diagnostics.rs#L36
static APOLLO_COMPILER_UNDEFINED_ARGUMENT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^the argument `((?-u:\w)+)` is not supported by `"#).unwrap());

// This matches the error message for `DiagnosticData::RequiredArgument` as defined in
// https://github.com/apollographql/apollo-rs/blob/apollo-compiler%401.28.0/crates/apollo-compiler/src/validation/diagnostics.rs#L88
static APOLLO_COMPILER_REQUIRED_ARGUMENT_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^the required argument `(?-u:\w)+\.(?-u:\w)+\(((?-u:\w)+):\)` is not provided"#)
        .unwrap()
});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ValidFederationSchema;
    use crate::subgraph::test_utils::build_and_expand;

    #[test]
    fn resolves_union_through_its_supergraph_members() {
        let supergraph_schema = Schema::parse_and_validate(
            r#"
            type Query { u: U }
            union U = X | Z
            interface J { id: ID! }
            type X { id: ID! }
            type Z implements J { id: ID! }
            "#,
            "supergraph.graphql",
        )
        .expect("valid supergraph schema");
        let supergraph_schema =
            ValidFederationSchema::new(supergraph_schema).expect("valid federation schema");
        let subgraph = build_and_expand(
            r#"
            extend schema
              @link(url: "https://specs.apollo.dev/federation/v2.3", import: ["@key", "@interfaceObject"])

            type Query { u: U }
            union U = X
            type X { id: ID! }
            type J @interfaceObject @key(fields: "id") { id: ID! }
            "#,
        )
        .assume_upgraded()
        .validate()
        .expect("valid subgraph");

        let type_names = resolving_object_types(&supergraph_schema, &subgraph, &name!("U"))
            .into_iter()
            .map(|object_type| object_type.type_name)
            .collect::<Vec<_>>();
        assert_eq!(type_names, [name!("X"), name!("J")]);
    }
}
