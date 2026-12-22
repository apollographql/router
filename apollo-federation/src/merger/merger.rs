use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;
use std::fmt::Display;
use std::rc::Rc;
use std::sync::LazyLock;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast::Argument;
use apollo_compiler::ast::Directive;
use apollo_compiler::ast::DirectiveDefinition;
use apollo_compiler::ast::DirectiveList;
use apollo_compiler::ast::FieldDefinition;
use apollo_compiler::ast::NamedType;
use apollo_compiler::ast::Type;
use apollo_compiler::ast::Value;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::name;
use apollo_compiler::parser::LineColumn;
use apollo_compiler::schema::ExtendedType;
use itertools::Itertools;
use strum::IntoEnumIterator as _;
use tracing::instrument;
use tracing::trace;

use crate::LinkSpecDefinition;
use crate::api_schema;
use crate::bail;
use crate::composite_schemas::restored::validate_restored_elements;
use crate::composition::CompositionOptions;
use crate::connectors::spec::CONNECT_VERSIONS;
use crate::error::CompositionError;
use crate::error::ErrorCode;
use crate::error::FederationError;
use crate::error::HasLocations;
use crate::error::SubgraphLocation;
use crate::error::suggestion::did_you_mean;
use crate::error::suggestion::suggestion_list;
use crate::internal_error;
use crate::link::Import;
use crate::link::Link;
use crate::link::federation_spec_definition::FEDERATION_OPERATION_TYPES;
use crate::link::federation_spec_definition::FEDERATION_VERSIONS;
use crate::link::inaccessible_spec_definition::IsInaccessibleExt;
use crate::link::join_spec_definition::JOIN_DIRECTIVE_DIRECTIVE_NAME_IN_SPEC;
use crate::link::join_spec_definition::JOIN_FIELD_DIRECTIVE_NAME_IN_SPEC;
use crate::link::join_spec_definition::JOIN_GRAPH_ARGUMENT_NAME;
use crate::link::join_spec_definition::JOIN_VERSIONS;
use crate::link::join_spec_definition::JoinSpecDefinition;
use crate::link::link_spec_definition::LINK_DIRECTIVE_AS_ARGUMENT_NAME;
use crate::link::link_spec_definition::LINK_DIRECTIVE_IMPORT_ARGUMENT_NAME;
use crate::link::link_spec_definition::LINK_DIRECTIVE_NAME_IN_SPEC;
use crate::link::link_spec_definition::LINK_DIRECTIVE_URL_ARGUMENT_NAME;
use crate::link::link_spec_definition::LINK_VERSIONS;
use crate::link::metadata::ImportConflictsByIdentity;
use crate::link::metadata::LinkedElement;
use crate::link::metadata::LinksMetadata;
use crate::link::metadata::SpecConflictInfo;
use crate::link::metadata::UniqueSpecNameInSchema;
use crate::link::spec::Identity;
use crate::link::spec::Url;
use crate::link::spec::Version;
use crate::link::spec_definition::SpecDefinition;
use crate::link::spec_registry::SPEC_REGISTRY;
use crate::merger::compose_directive_manager::ComposeDirectiveManager;
use crate::merger::error_reporter::ErrorReporter;
use crate::merger::hints::HintCode;
use crate::merger::merge_directive::AdditionalDirectiveSources;
use crate::merger::merge_directive::AppliedDirectivesToMerge;
use crate::merger::merge_enum::EnumExample;
use crate::merger::merge_enum::EnumExampleAst;
use crate::merger::merge_enum::EnumTypeUsage;
use crate::merger::merge_field::FieldMergeContext;
use crate::merger::merge_field::JoinFieldBuilder;
use crate::merger::merge_links::SupergraphDirectiveInfo;
use crate::merger::merge_links::SupergraphInfo;
use crate::schema::FederationSchema;
use crate::schema::GRAPHQL_BUILT_IN_DIRECTIVES;
use crate::schema::ValidFederationSchema;
use crate::schema::directive_location::DirectiveLocationExt;
use crate::schema::fed3_upgrader;
use crate::schema::position::DirectiveDefinitionPosition;
use crate::schema::position::DirectiveTargetPosition;
use crate::schema::position::FieldDefinitionPosition;
use crate::schema::position::HasAppliedDirectives;
use crate::schema::position::HasDescription;
use crate::schema::position::HasMutableDirectives;
use crate::schema::position::HasType;
use crate::schema::position::InterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::schema::position::SchemaDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;
use crate::schema::position::TypeDefinitionPosition;
use crate::schema::referencer::DirectiveReferencers;
use crate::schema::same_type;
use crate::schema::type_and_directive_specification::ArgumentMerger;
use crate::schema::type_and_directive_specification::StaticArgumentsTransform;
use crate::schema::validators::access_control::validate_transitive_access_control_requirements_in_the_supergraph;
use crate::schema::validators::merged::validate_merged_schema;
use crate::schema::validators::one_of::validate_one_of_default_values;
use crate::subgraph::typestate::Subgraph;
use crate::subgraph::typestate::Validated;
use crate::supergraph::CompositionHint;
use crate::utils::FallibleOnceCell;
use crate::utils::MultiIndexMap;
use crate::utils::first_max_by_key;
use crate::utils::human_readable::JoinStringsOptions;
use crate::utils::human_readable::human_readable_subgraph_names;
use crate::utils::human_readable::human_readable_types;
use crate::utils::human_readable::join_strings;
use crate::utils::iter_into_single_item;

static NON_MERGED_CORE_FEATURES: LazyLock<[Identity; 4]> = LazyLock::new(|| {
    [
        Identity::federation_identity(),
        Identity::link_identity(),
        Identity::core_identity(),
        Identity::connect_identity(),
    ]
});

// Patterns for parsing @override labels
static LABEL_REGEX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[a-zA-Z][a-zA-Z0-9_\-:./]*$").unwrap());
static PERCENT_REGEX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^percent\((\d{1,2}(\.\d{1,8})?|100)\)$").unwrap());

/// Type alias for Sources mapping - maps subgraph indices to optional values
pub(crate) type Sources<T> = IndexMap<usize, Option<T>>;

#[derive(Debug)]
pub(crate) struct MergeResult {
    pub(crate) supergraph: Option<ValidFederationSchema>,
    pub(crate) errors: Vec<CompositionError>,
    pub(crate) hints: Vec<CompositionHint>,
}

pub(in crate::merger) struct MergedDirectiveInfo {
    pub(in crate::merger) arguments_merger: Option<ArgumentMerger>,
    pub(in crate::merger) static_argument_transform: Option<Rc<StaticArgumentsTransform>>,
}

#[allow(unused)]
pub(crate) struct Merger {
    pub(in crate::merger) subgraphs: Vec<Subgraph<Validated>>,
    pub(in crate::merger) options: CompositionOptions,
    pub(in crate::merger) compose_directive_manager: ComposeDirectiveManager,
    pub(in crate::merger) names: Vec<String>,
    pub(in crate::merger) error_reporter: ErrorReporter,
    pub(in crate::merger) merged: FederationSchema,
    pub(in crate::merger) subgraph_names_to_join_spec_name: IndexMap<String, Name>,
    pub(in crate::merger) merged_federation_directive_names: HashSet<String>,
    /// Directive names the supergraph gets from a spec or from `@composeDirective`. Executable
    /// directive definitions with these names are not merged.
    pub(in crate::merger) reserved_directive_names: HashSet<Name>,
    pub(in crate::merger) merged_federation_directive_in_supergraph_by_directive_name:
        HashMap<Name, MergedDirectiveInfo>,
    pub(in crate::merger) enum_usages: HashMap<String, EnumTypeUsage>,
    pub(in crate::merger) fields_with_from_context: DirectiveReferencers,
    pub(in crate::merger) fields_with_override: DirectiveReferencers,
    pub(in crate::merger) inaccessible_directive_name_in_supergraph: Option<Name>,
    pub(in crate::merger) link_spec_definition: &'static LinkSpecDefinition,
    pub(in crate::merger) join_directive_identities: HashSet<Identity>,
    /// Directives that are composed via `@join__directive` in the supergraph. Populated by
    /// `validate_and_maybe_add_specs` from composition spec `use_join_directive`. Matches JS
    /// `directivesUsingJoinDirective` (federation PR #3274).
    pub(in crate::merger) directives_using_join_directive: HashSet<Name>,
    pub(in crate::merger) join_spec_definition: &'static JoinSpecDefinition,
    pub(in crate::merger) latest_federation_version_used: Version,
    pub(in crate::merger) applied_directives_to_merge: AppliedDirectivesToMerge,
    pub(in crate::merger) access_control_directives_in_supergraph: Vec<(Name, Name)>,
    pub(in crate::merger) access_control_additional_sources:
        FallibleOnceCell<HashMap<String, AdditionalDirectiveSources>>,
    pub(in crate::merger) import_conflicts_by_identity: ImportConflictsByIdentity,
    pub(in crate::merger) compute_unique_spec_name_in_schema: Option<UniqueSpecNameInSchema>,
}

impl Merger {
    pub(crate) fn new(
        subgraphs: Vec<Subgraph<Validated>>,
        options: CompositionOptions,
    ) -> Result<Self, FederationError> {
        let names: Vec<String> = subgraphs.iter().map(|s| s.name.clone()).collect();
        // The hints each subgraph raised on its way to `Validated` are *not* seeded into the error
        // reporter here: `compose` reports them itself, so that they survive a failure between
        // validation and merging. Seeding them here as well reported each one twice.
        let mut error_reporter = ErrorReporter::new(names.clone());
        let latest_federation_version_used =
            Self::get_latest_federation_version_used(&subgraphs, &mut error_reporter).clone();
        let Some(join_spec) =
            JOIN_VERSIONS.get_maximum_allowed_version(&latest_federation_version_used)
        else {
            bail!(
                "No join spec version found for federation version {}",
                latest_federation_version_used
            )
        };
        let Some(link_spec_definition) =
            LINK_VERSIONS.get_maximum_allowed_version(&latest_federation_version_used)
        else {
            bail!(
                "No link spec version found for federation version {}",
                latest_federation_version_used
            )
        };
        let fields_with_from_context = Self::get_fields_with_from_context_directive(&subgraphs);
        let fields_with_override = Self::get_fields_with_override_directive(&subgraphs);
        let merged = FederationSchema::new(Schema::new())?;
        let join_directive_identities = HashSet::from([Identity::connect_identity()]);

        trace!(
            "Preparing to merge supergraph with federation {latest_federation_version_used}, join {}, and link {}",
            join_spec.version(),
            link_spec_definition.version()
        );

        let mut merger = Self {
            subgraphs,
            options,
            names,
            compose_directive_manager: ComposeDirectiveManager::new(),
            error_reporter,
            merged,
            subgraph_names_to_join_spec_name: Default::default(),
            merged_federation_directive_names: HashSet::new(),
            reserved_directive_names: HashSet::new(),
            merged_federation_directive_in_supergraph_by_directive_name: HashMap::new(),
            enum_usages: HashMap::new(),
            fields_with_from_context,
            fields_with_override,
            link_spec_definition,
            join_directive_identities,
            directives_using_join_directive: HashSet::new(),
            inaccessible_directive_name_in_supergraph: None,
            join_spec_definition: join_spec,
            latest_federation_version_used,
            applied_directives_to_merge: Vec::new(),
            access_control_directives_in_supergraph: Vec::new(),
            access_control_additional_sources: FallibleOnceCell::new(),
            import_conflicts_by_identity: Default::default(),
            compute_unique_spec_name_in_schema: None,
        };

        // Now call prepare_supergraph as a member function
        merger.prepare_supergraph()?;

        Ok(merger)
    }

    fn get_latest_federation_version_used<'a>(
        subgraphs: &'a [Subgraph<Validated>],
        error_reporter: &mut ErrorReporter,
    ) -> &'a Version {
        subgraphs
            .iter()
            .map(|subgraph| {
                Self::get_latest_federation_version_used_in_subgraph(subgraph, error_reporter)
            })
            .max()
            .unwrap_or_else(|| FEDERATION_VERSIONS.latest().version())
    }

    fn get_latest_federation_version_used_in_subgraph<'a>(
        subgraph: &'a Subgraph<Validated>,
        error_reporter: &mut ErrorReporter,
    ) -> &'a Version {
        let linked_federation_version = subgraph.metadata().federation_spec_definition().version();

        let linked_features = subgraph.schema().all_features().unwrap_or_default();
        let spec_with_max_implied_version = linked_features
            .iter()
            .max_by_key(|spec| spec.minimum_federation_version());

        if let Some(spec) = spec_with_max_implied_version
            && spec
                .minimum_federation_version()
                .gt(linked_federation_version)
        {
            let locations = subgraph
                .schema()
                .metadata()
                .and_then(|links| {
                    links
                        .all_links()
                        .find(|link| link.url.identity == *spec.identity())
                })
                .map(|link| link.locations(subgraph))
                .unwrap_or_default();
            error_reporter.add_hint(CompositionHint {
                definition: HintCode::ImplicitlyUpgradedFederationVersion.definition(),
                message: format!(
                    "Subgraph {} has been implicitly upgraded from federation v{} to v{}",
                    subgraph.name,
                    linked_federation_version,
                    spec.minimum_federation_version()
                ),
                locations,
            });
            return spec.minimum_federation_version();
        }
        linked_federation_version
    }

    /// Collect fields that have arguments with `@fromContext`.
    ///
    /// `@fromContext` is applied to field **arguments**, so `DirectiveReferencers`
    /// puts them in `object_field_arguments` / `interface_field_arguments`. But
    /// `needs_join_field` checks `object_fields` / `interface_fields`. We map
    /// argument positions to their parent field positions to match the JS behavior:
    ///
    /// ```js,ignore
    ///     // composition-js/src/merging/merge.ts — getFieldsWithFromContextDirective
    ///     const field = application.parent.parent; // argument → field
    /// ```
    fn get_fields_with_from_context_directive(
        subgraphs: &[Subgraph<Validated>],
    ) -> DirectiveReferencers {
        subgraphs
            .iter()
            .fold(Default::default(), |mut acc, subgraph| {
                if let Some(directive_name) = subgraph.from_context_directive_name() {
                    let referencers = subgraph
                        .schema()
                        .referencers()
                        .get_directive(&directive_name);
                    if !referencers.is_empty() {
                        // Map argument positions to their parent field positions,
                        // since needs_join_field checks object_fields/interface_fields.
                        for arg_pos in &referencers.object_field_arguments {
                            acc.object_fields.insert(arg_pos.parent());
                        }
                        for arg_pos in &referencers.interface_field_arguments {
                            acc.interface_fields.insert(arg_pos.parent());
                        }
                    }
                }
                acc
            })
    }

    fn get_fields_with_override_directive(
        subgraphs: &[Subgraph<Validated>],
    ) -> DirectiveReferencers {
        subgraphs
            .iter()
            .fold(Default::default(), |mut acc, subgraph| {
                if let Some(directive_name) = subgraph.override_directive_name() {
                    let referencers = subgraph
                        .schema()
                        .referencers()
                        .get_directive(&directive_name);
                    if !referencers.is_empty() {
                        acc.extend(referencers);
                    }
                }
                acc
            })
    }

    fn prepare_supergraph(&mut self) -> Result<(), FederationError> {
        // Add the @link specification to the merged schema
        self.link_spec_definition
            .add_to_schema(&mut self.merged, None)?;

        // Apply the @join specification to the schema
        self.link_spec_definition.apply_feature_to_schema(
            &mut self.merged,
            self.join_spec_definition,
            None,
            self.join_spec_definition.purpose(),
            None, // imports
            |error| Self::push_non_internal_errors(&mut self.error_reporter, error),
        )?;

        // Validate @links for Apollo specs that compose.
        let directives_merge_info = self.collect_core_directives_to_compose()?;
        let supergraph_info_by_identity =
            self.validate_core_directive_info(directives_merge_info)?;

        // Validate @links for user specs that compose via @composeDirective, and record usages.
        trace!("Validating @composeDirective applications");
        self.compose_directive_manager
            .validate(&self.subgraphs, &mut self.error_reporter)?;

        // Gather information relevant for conflicts for specs being added to the schema.
        let all_composed_core_features =
            self.compose_directive_manager.all_composed_core_features();
        let spec_conflict_infos =
            self.merged
                .metadata()
                .map(LinksMetadata::all_links)
                .into_iter()
                .flatten()
                .map(|link| SpecConflictInfo {
                    spec_name_in_schema: &link.url.identity.name,
                    url: &link.url,
                    imports: Box::new(
                        link.imports
                            .iter()
                            .map(|import| Cow::Borrowed(import.as_ref())),
                    ),
                })
                .chain(supergraph_info_by_identity.values().map(
                    |SupergraphInfo {
                         spec_in_supergraph,
                         directives,
                     }| SpecConflictInfo {
                        spec_name_in_schema: &spec_in_supergraph.url().identity.name,
                        url: spec_in_supergraph.url(),
                        imports: Box::new(directives.iter().map(
                            |SupergraphDirectiveInfo {
                                 name_in_feature,
                                 name_in_supergraph,
                                 ..
                             }| {
                                Cow::Owned(Import {
                                    is_directive: true,
                                    element: name_in_feature.clone(),
                                    alias: Some(name_in_supergraph.clone()),
                                })
                            },
                        )),
                    },
                ))
                .chain(all_composed_core_features.iter().map(|(link, directives)| {
                    SpecConflictInfo {
                        spec_name_in_schema: &link.url.identity.name,
                        url: &link.url,
                        imports: Box::new(directives.iter().map(
                            |(name_in_schema, name_in_spec)| {
                                Cow::Owned(Import {
                                    is_directive: true,
                                    element: name_in_spec.clone(),
                                    alias: Some(name_in_schema.clone()),
                                })
                            },
                        )),
                    }
                }));

        // Gather names of elements that may be added to the schema, but remove federation operation
        // types (which won't be in the schema) and built-ins (which start with double underscores
        // and are guaranteed not to conflict with any unique prefix we find).
        let all_element_names = self
            .merged
            .get_types()
            .map(|pos| pos.type_name().clone())
            .chain(
                self.merged
                    .get_directive_definitions()
                    .map(|pos| pos.directive_name.clone()),
            )
            .chain(self.subgraphs.iter().flat_map(|subgraph| {
                subgraph
                    .schema()
                    .get_types()
                    .map(|pos| pos.type_name().clone())
                    .chain(
                        subgraph
                            .schema()
                            .get_directive_definitions()
                            .map(|pos| pos.directive_name.clone()),
                    )
            }))
            .filter(|name| {
                if FEDERATION_OPERATION_TYPES.contains(name) {
                    return false;
                }
                if name.starts_with("__") {
                    return false;
                }
                true
            });

        let (import_conflicts_by_identity, compute_unique_spec_name_in_schema) =
            LinksMetadata::compute_spec_name_in_schema_conflicts(
                spec_conflict_infos,
                all_element_names,
            );
        self.import_conflicts_by_identity = import_conflicts_by_identity;
        self.compute_unique_spec_name_in_schema = Some(compute_unique_spec_name_in_schema);

        // Now that we've tracked @link conflicts, we can start adding specs to the schema.
        self.maybe_add_specs(&supergraph_info_by_identity)?;

        // Populate the graph enum with subgraph information and store the mapping
        self.subgraph_names_to_join_spec_name = self
            .join_spec_definition
            .populate_graph_enum(&mut self.merged, &self.subgraphs)?;

        Ok(())
    }

    /// Get the join spec name for a subgraph by index (ported from JavaScript joinSpecName())
    pub(crate) fn join_spec_name(&self, subgraph_index: usize) -> Result<&Name, FederationError> {
        let subgraph_name = &self.names[subgraph_index];
        self.subgraph_names_to_join_spec_name
            .get(subgraph_name)
            .ok_or_else(|| {
                internal_error!(
                    "Could not find join spec name for subgraph '{}'",
                    subgraph_name
                )
            })
    }

    /// Get access to the merged schema
    pub(crate) fn schema(&self) -> &FederationSchema {
        &self.merged
    }

    /// Get access to the error reporter
    #[allow(dead_code)]
    pub(crate) fn error_reporter(&self) -> &ErrorReporter {
        &self.error_reporter
    }

    /// Get mutable access to the error reporter
    pub(crate) fn error_reporter_mut(&mut self) -> &mut ErrorReporter {
        &mut self.error_reporter
    }

    /// Get access to the subgraph names
    #[allow(dead_code)]
    pub(crate) fn subgraph_names(&self) -> &[String] {
        &self.names
    }

    /// Get access to the enum usages
    pub(crate) fn enum_usages(&self) -> &HashMap<String, EnumTypeUsage> {
        &self.enum_usages
    }

    /// Get mutable access to the enum usages
    pub(crate) fn enum_usages_mut(&mut self) -> &mut HashMap<String, EnumTypeUsage> {
        &mut self.enum_usages
    }

    /// Check if there are any errors
    #[allow(dead_code)]
    pub(crate) fn has_errors(&self) -> bool {
        self.error_reporter.has_errors()
    }

    /// Check if there are any hints
    #[allow(dead_code)]
    pub(crate) fn has_hints(&self) -> bool {
        self.error_reporter.has_hints()
    }

    /// Get enum usage for a specific enum type
    #[allow(dead_code)]
    pub(crate) fn get_enum_usage(&self, enum_name: &str) -> Option<&EnumTypeUsage> {
        self.enum_usages.get(enum_name)
    }

    /// Merges the preconfigured subgraphs into a supergraph schema. Returns an `Err` if a fatal
    /// error occurs that halts the merge process, otherwise, errors are collected and returned in
    /// `MergeResult::errors`. If the merge is successful, `MergeResult::errors` will be empty, and
    /// a supergraph will be returned along with any hints collected during the merge process.
    pub(crate) fn merge(mut self) -> Result<MergeResult, FederationError> {
        // If compose directive manager detected errors during [Merger] construction, the same
        // errors will likely be re-caught by `self.add_core_features()` (but with less helpful
        // error messages, since they're caught at the schema level). To avoid this double-listing
        // of errors, we return early in that case.
        if self.error_reporter.has_errors() {
            let (errors, hints) = self.error_reporter.into_errors_and_hints();
            return Ok(MergeResult {
                supergraph: None,
                errors,
                hints,
            });
        }

        // Add core features to the merged schema
        trace!("Adding core features to merged schema");
        self.add_core_features()?;

        // If core feature addition detected errors, the schema's `@link`s may be in an incomplete
        // state, which could cause later code to emit internal errors. To avoid this, we return
        // early in that case.
        if self.error_reporter.has_errors() {
            let (errors, hints) = self.error_reporter.into_errors_and_hints();
            return Ok(MergeResult {
                supergraph: None,
                errors,
                hints,
            });
        }

        self.collect_reserved_directive_names();
        self.hint_on_unmerged_directive_name_collisions();

        // Create empty objects for all types and directive definitions
        trace!("Adding shallow types and directives to merged schema");
        self.add_types_shallow()?;
        self.add_directives_shallow()?;

        // Type kind mismatches (e.g. Object vs Interface) leave the merged schema in an
        // inconsistent state that causes later stages to fail with internal errors. Bail
        // early so the user sees the real TYPE_KIND_MISMATCH errors instead.
        if self.error_reporter.has_errors() {
            let (errors, hints) = self.error_reporter.into_errors_and_hints();
            return Ok(MergeResult {
                supergraph: None,
                errors,
                hints,
            });
        }

        let object_types = self.get_merged_object_type_names();
        let interface_types = self.get_merged_interface_type_names();
        let union_types = self.get_merged_union_type_names();
        let enum_types = self.get_merged_enum_type_names();
        let scalar_types = self.get_merged_scalar_type_names();
        let input_object_types = self.get_merged_input_object_type_names();

        // Merge implements relationships for object and interface types
        // We do this first because being able to know if a type is a subtype of another one
        // (which relies on those 2 things) is used when merging fields.
        trace!("Merging implements relationships");
        for object_type in &object_types {
            self.merge_implements(object_type)?;
        }
        for interface_type in &interface_types {
            self.merge_implements(interface_type)?;
        }

        trace!("Validating interface object disjointness");
        self.validate_interface_object_disjointness()?;

        // Merge union types
        trace!("Merging union types");
        for union_type in &union_types {
            self.merge_type(union_type)?;
        }

        // We merge the roots first as it only depend on the type existing, not being fully merged, and when
        // we merge types next, we actually rely on this having been called to detect "root types"
        // (in order to skip the _entities and _service fields on that particular type, and to avoid
        // calling root type a "value type" when hinting).
        trace!("Merging schema definition");
        self.merge_schema_definition()?;

        // Merge non-union and non-enum types
        trace!("Merging scalar types");
        for type_def in &scalar_types {
            self.merge_type(type_def)?;
        }
        trace!("Merging input object types");
        for type_def in &input_object_types {
            self.merge_type(type_def)?;
        }
        trace!("Merging interface types");
        for type_def in &interface_types {
            self.merge_type(type_def)?;
        }
        trace!("Merging object types");
        for type_def in &object_types {
            self.merge_type(type_def)?;
        }

        // Merge directive definitions
        trace!("Merging directive definitions");
        self.merge_directive_definitions()?;

        // Merge enum types last
        trace!("Merging enum types");
        for enum_type in &enum_types {
            self.merge_type(enum_type)?;
        }

        // Validate that we have a query root type
        trace!("Validating query root type");
        self.validate_query_root();

        // Merge all applied directives
        trace!("Merging applied directives");
        self.merge_all_applied_directives()?;

        // Add missing interface object fields to implementations
        trace!("Adding missing interface object fields to implementations");
        self.add_missing_interface_object_fields_to_implementations()?;

        // Remove redundant @join__field directives (after backfilling interface object fields)
        trace!("Removing redundant @join__field directives");
        self.remove_redundant_join_fields()?;

        // Remove invalid @deprecated from implementing fields (after backfilling interface object fields)
        trace!("Removing @deprecated from implementations of non-deprecated interface fields");
        self.remove_invalid_implementation_deprecations();

        // Return result
        let (mut errors, hints) = self.error_reporter.into_errors_and_hints();
        if !errors.is_empty() {
            Ok(MergeResult {
                supergraph: None,
                errors,
                hints,
            })
        } else {
            validate_merged_schema(&self.merged, &self.subgraphs, &mut errors)?;
            validate_one_of_default_values(&self.merged, &self.subgraphs, &mut errors);
            validate_restored_elements(self.merged.schema(), &self.subgraphs, &mut errors)?;
            if !self.access_control_directives_in_supergraph.is_empty() {
                validate_transitive_access_control_requirements_in_the_supergraph(
                    self.join_spec_definition,
                    &self.subgraph_names_to_join_spec_name,
                    &self.merged,
                    &self.subgraphs,
                    &mut errors,
                )?;
            }
            if !errors.is_empty() {
                return Ok(MergeResult {
                    supergraph: None,
                    errors,
                    hints,
                });
            }
            let merged = self.merged;
            match Self::validate_supergraph_schema(merged, &self.subgraphs) {
                Ok(supergraph) => Ok(MergeResult {
                    supergraph: Some(supergraph),
                    errors: Vec::default(),
                    hints,
                }),
                Err(composition_errors) => Ok(MergeResult {
                    supergraph: None,
                    errors: composition_errors,
                    hints,
                }),
            }
        }
    }

    /// Validate the merged supergraph as a GraphQL schema and check if its API schema can be
    /// computed.
    fn validate_supergraph_schema(
        merged: FederationSchema,
        subgraphs: &[Subgraph<Validated>],
    ) -> Result<ValidFederationSchema, Vec<CompositionError>> {
        // TODO: Errors thrown by the `validate` below are likely to be confusing for users,
        // because they refer to a document they don't know about (the merged-but-not-returned
        // supergraph) and don't point back to the subgraphs in any way.
        // Given the subgraphs are valid and given how merging works (it takes the union of what is
        // in the subgraphs), there is only so much that can be invalid in the supergraph at
        // this point. We should make sure we add all such validation to `validate_merged_schema()`
        // with good error messages (that point to subgraphs appropriately), and then simply
        // _assert_ that `Schema.validate()` doesn't throw as a sanity check.
        let supergraph_schema = merged
            .validate_or_return_self()
            .map_err(|(_partial_schema, err)| CompositionError::from_federation_error(err))?;

        // Lastly, we validate that the API schema of the supergraph can be successfully computed,
        // which currently will surface issues around misuses of `@inaccessible` (there should be
        // other errors in theory, but if there are, better to find it now rather than later).
        api_schema::to_api_schema(supergraph_schema.clone(), Default::default()).map_err(
            |err| {
                super::supergraph_coordinate::update_inaccessible_errors_with_link_to_subgraphs(
                    &supergraph_schema,
                    subgraphs,
                    err,
                )
            },
        )?;

        Ok(supergraph_schema)
    }

    /// Push non-internal errors as merge errors, but bubble up the first internal error.
    // PORT_NOTE: This is meant to mimic how assertion errors would bubble through in the JS
    //            codebase, but errors derived from GraphQLError would be captured.
    pub(crate) fn push_non_internal_errors(
        reporter: &mut ErrorReporter,
        error: FederationError,
    ) -> Result<(), FederationError> {
        for error in error.into_errors() {
            if error.code() == ErrorCode::Internal {
                return Err(error.into());
            }
            reporter.add_error(CompositionError::MergeError {
                error,
                locations: Vec::new(),
            });
        }
        Ok(())
    }

    fn add_core_features(&mut self) -> Result<(), FederationError> {
        for (feature, directives) in self
            .compose_directive_manager
            .all_composed_core_features()
            .iter()
        {
            let spec_name_in_schema = if self
                .merged
                .metadata()
                .map(|metadata| {
                    metadata.is_spec_name_in_schema_valid(
                        &feature.url.identity.name,
                        &feature.url.identity,
                        &self.import_conflicts_by_identity,
                    )
                })
                .unwrap_or(false)
            {
                Name::new_unchecked(&feature.url.identity.name)
            } else {
                self.compute_unique_spec_name_in_schema
                    .as_mut()
                    .ok_or_else(|| {
                        internal_error!(
                            "compute_unique_spec_name_in_schema() unexpectedly uninitialized"
                        )
                    })?(&feature.url.identity.name)
            };
            let imports = directives
                .iter()
                .map(|(alias, original)| {
                    if *alias == *original {
                        Import {
                            alias: None,
                            element: original.clone(),
                            is_directive: true,
                        }
                    } else {
                        Import {
                            alias: Some(alias.clone()),
                            element: original.clone(),
                            is_directive: true,
                        }
                    }
                })
                .collect_vec();

            if let Some(feature_definition) = SPEC_REGISTRY.get_definition(&feature.url) {
                self.link_spec_definition.apply_feature_to_schema(
                    &mut self.merged,
                    *feature_definition,
                    Some(spec_name_in_schema).take_if(|spec_name_in_schema| {
                        spec_name_in_schema.as_str() != feature.url.identity.name.as_ref()
                    }),
                    feature_definition.purpose(),
                    if imports.is_empty() {
                        None
                    } else {
                        Some(imports)
                    },
                    |error| Self::push_non_internal_errors(&mut self.error_reporter, error),
                )?;
            } else {
                let mut directive = Directive::new(self.link_spec_definition.name().clone());
                directive.arguments.push(Node::new(Argument {
                    name: LINK_DIRECTIVE_URL_ARGUMENT_NAME,
                    value: Node::new(feature.url.to_string().into()),
                }));
                if spec_name_in_schema.as_str() != feature.url.identity.name.as_ref() {
                    directive.arguments.push(Node::new(Argument {
                        name: LINK_DIRECTIVE_AS_ARGUMENT_NAME,
                        value: Node::new(spec_name_in_schema.as_str().into()),
                    }));
                }
                if !imports.is_empty() {
                    directive.arguments.push(Node::new(Argument {
                        name: LINK_DIRECTIVE_IMPORT_ARGUMENT_NAME,
                        value: Node::new(Value::List(
                            imports
                                .into_iter()
                                .map(|i| Node::new(Value::from(&i)))
                                .collect(),
                        )),
                    }));
                }
                if let Err(error) = SchemaDefinitionPosition
                    .insert_directive(&mut self.merged, Node::new(directive))
                {
                    Self::push_non_internal_errors(&mut self.error_reporter, error)?
                };
            }
        }
        Ok(())
    }

    fn add_types_shallow(&mut self) -> Result<(), FederationError> {
        let mut mismatched_types: IndexSet<Name> = IndexSet::default();
        // A mapping of type name -> [SubgraphA, SubgraphB] where the type uses @interfaceObject
        // in those subgraphs. Keyed by Name (not TypeDefinitionPosition) to match JS behavior
        // where lookups use plain type name strings regardless of kind.
        let mut subgraphs_with_interface_obj = MultiIndexMap::<Name, String>::new();

        for subgraph in &self.subgraphs {
            for pos in subgraph.schema().get_types() {
                if !self.is_merged_type(subgraph, &pos) {
                    continue;
                }

                let mut expects_interface = false;
                if subgraph.is_interface_object_type(&pos) {
                    expects_interface = true;
                    subgraphs_with_interface_obj
                        .insert(pos.type_name().clone(), subgraph.name.clone());
                }
                if let Ok(previous) = self.merged.get_type(pos.type_name()) {
                    if expects_interface
                        && !matches!(previous, TypeDefinitionPosition::Interface(_))
                    {
                        mismatched_types.insert(pos.type_name().clone());
                    }
                    if !expects_interface && previous != pos {
                        mismatched_types.insert(pos.type_name().clone());
                    }
                } else if expects_interface {
                    let itf_pos = InterfaceTypeDefinitionPosition {
                        type_name: pos.type_name().clone(),
                    };
                    itf_pos.pre_insert(&mut self.merged)?;
                    itf_pos.insert_empty(&mut self.merged)?;
                } else {
                    pos.pre_insert(&mut self.merged)?;
                    pos.insert_empty(&mut self.merged)?;
                }
            }
        }

        for type_name in mismatched_types.iter() {
            let subgraphs = subgraphs_with_interface_obj
                .get(type_name)
                .cloned()
                .unwrap_or_default();
            if let Ok(mismatched_type) = self.merged.get_type(type_name) {
                self.report_mismatched_type_definitions(&mismatched_type, &subgraphs);
            }
        }

        // Most invalid use of @interfaceObject are reported as a mismatch above, but one exception is the
        // case where a type is used only with @interfaceObject, but there is no corresponding interface
        // definition in any subgraph.
        for type_name in subgraphs_with_interface_obj.keys() {
            if mismatched_types.contains(type_name) {
                continue;
            }

            let mut found_interface = false;
            let mut subgraphs_with_type = IndexSet::default();
            for subgraph in &self.subgraphs {
                let type_in_subgraph = subgraph.schema().try_get_type(type_name);
                if matches!(type_in_subgraph, Some(TypeDefinitionPosition::Interface(_))) {
                    found_interface = true;
                    break;
                }
                if type_in_subgraph.is_some() {
                    subgraphs_with_type.insert(subgraph.name.clone());
                }
            }

            // Note that there is meaningful way in which the supergraph could work in this situation, expect maybe if
            // the type is unused, because validation composition would complain it cannot find the `__typename` in path
            // leading to that type. But the error here is a bit more "direct"/user friendly than what post-merging
            // validation would return, so we make this a hard error, not just a warning.
            if !found_interface {
                self.error_reporter.add_error(CompositionError::InterfaceObjectUsageError {message: format!(
                    "Type \"{}\" is declared with @interfaceObject in all the subgraphs in which it is defined (it is defined in {} but should be defined as an interface in at least one subgraph)",
                    type_name,
                    human_readable_subgraph_names(subgraphs_with_type.iter())
                ) });
            }
        }
        Ok(())
    }

    fn is_merged_type(
        &self,
        subgraph: &Subgraph<Validated>,
        type_: &TypeDefinitionPosition,
    ) -> bool {
        if type_.is_introspection_type() || FEDERATION_OPERATION_TYPES.contains(type_.type_name()) {
            return false;
        }

        let type_feature = subgraph
            .schema()
            .metadata()
            .and_then(|links| links.source_link_of_type(type_.type_name()));
        let exists_and_is_excluded = type_feature
            .is_some_and(|link| NON_MERGED_CORE_FEATURES.contains(&link.link.url.identity));
        !exists_and_is_excluded
    }

    /// The type a subgraph contributes to the supergraph under this name. A type the subgraph
    /// imports from a spec such as federation is not merged, even when another subgraph defines
    /// its own type with the same name.
    pub(in crate::merger) fn merged_type_in_subgraph(
        &self,
        subgraph: &Subgraph<Validated>,
        type_name: &Name,
    ) -> Option<TypeDefinitionPosition> {
        subgraph
            .schema()
            .try_get_type(type_name)
            .filter(|type_| self.is_merged_type(subgraph, type_))
    }

    fn report_mismatched_type_definitions(
        &mut self,
        mismatched_type: &TypeDefinitionPosition,
        subgraphs_with_interface_object: &[String],
    ) {
        let sources = self
            .subgraphs
            .iter()
            .enumerate()
            .map(|(idx, sg)| {
                (
                    idx,
                    self.merged_type_in_subgraph(sg, mismatched_type.type_name()),
                )
            })
            .collect();
        let type_kind_to_string = |idx: usize, type_def: &TypeDefinitionPosition| {
            let type_kind_description =
                if subgraphs_with_interface_object.contains(&self.subgraphs[idx].name) {
                    "Interface Object Type (Object Type with @interfaceObject)".to_string()
                } else {
                    type_def.kind().replace("Type", " Type")
                };
            Some(type_kind_description)
        };
        self.error_reporter.report_mismatch_error(
            CompositionError::TypeKindMismatch {
                message: format!(
                    "Type \"{}\" has mismatched kind: it is defined as ",
                    mismatched_type.type_name()
                ),
            },
            mismatched_type,
            &sources,
            &self.subgraphs,
            |ty| Some(ty.kind().replace("Type", " Type")),
            |ty, idx| type_kind_to_string(idx, ty),
        );
    }

    fn add_directives_shallow(&mut self) -> Result<(), FederationError> {
        for subgraph in self.subgraphs.iter() {
            for (name, definition) in subgraph.schema().schema().directive_definitions.iter() {
                if self.merged.get_directive_definition(name).is_none()
                    && self.is_merged_directive_definition(&subgraph.name, definition)
                {
                    let pos = DirectiveDefinitionPosition {
                        directive_name: name.clone(),
                    };
                    pos.pre_insert(&mut self.merged)?;
                    // Insert a definition with only the name, mirroring JS `addDirectivesShallow`
                    // (`new DirectiveDefinition(directive.name)`). Arguments, locations,
                    // repeatability, and description are all populated later by the per-directive
                    // merge step (`merge_custom_core_directive` /
                    // `merge_executable_directive_definition`) from the selected source definition.
                    // Copying them here from the first subgraph that happens to define the
                    // directive would leak them into the merged definition (e.g. producing a union
                    // of arguments across subgraphs), diverging from JS.
                    pos.insert(
                        &mut self.merged,
                        Node::new(DirectiveDefinition {
                            description: None,
                            name: name.clone(),
                            arguments: Vec::new(),
                            repeatable: false,
                            locations: IndexSet::default(),
                            directives: Default::default(),
                        }),
                    )?;
                }
            }
        }
        Ok(())
    }

    fn collect_reserved_directive_names(&mut self) {
        let composed = self.compose_directive_manager.composed_directive_names();
        self.reserved_directive_names = self
            .merged
            .get_directive_definitions()
            .map(|pos| pos.directive_name)
            .chain(composed.cloned())
            .filter(|name| !GRAPHQL_BUILT_IN_DIRECTIVES.contains(&name.as_str()))
            .collect();
    }

    /// Hints about directives that composition drops from a subgraph while the supergraph has a
    /// different directive with the same name, since reading the supergraph would suggest they
    /// were merged.
    fn hint_on_unmerged_directive_name_collisions(&mut self) {
        for subgraph in &self.subgraphs {
            for (name, definition) in &subgraph.schema().schema().directive_definitions {
                if !self.reserved_directive_names.contains(name) {
                    continue;
                }
                if let Some(reason) = self.unmerged_directive_reason(subgraph, definition) {
                    self.error_reporter.add_hint(CompositionHint {
                        definition: HintCode::UnmergedElementNameCollision.definition(),
                        message: format!(
                            "Directive \"@{name}\" in subgraph \"{}\" is not merged into the \"@{name}\" directive of the supergraph, because {reason}.",
                            subgraph.name
                        ),
                        locations: subgraph.node_locations(definition),
                    });
                }
            }
        }
    }

    /// Why a subgraph's directive with a reserved name is dropped, or `None` if it is merged or
    /// if there is nothing to drop.
    fn unmerged_directive_reason(
        &self,
        subgraph: &Subgraph<Validated>,
        definition: &DirectiveDefinition,
    ) -> Option<&'static str> {
        let name = &definition.name;
        if self
            .compose_directive_manager
            .should_compose_directive(&subgraph.name, name)
            || self.links_directive_to_spec(subgraph, name)
        {
            return None;
        }
        let is_applied = subgraph
            .schema()
            .referencers()
            .directives
            .get(name)
            .is_some_and(|referencers| !referencers.is_empty());
        let is_composed = self
            .compose_directive_manager
            .directive_exists_in_supergraph(name);
        if self.links_same_spec_as_supergraph(subgraph, name) {
            // The definition is the supergraph's, so only applications can be lost.
            return (is_composed && is_applied)
                .then_some("the subgraph does not compose it with \"@composeDirective\"");
        }
        // Executable directives are never applied in the schema, but clients could expect them.
        let is_executable = definition
            .locations
            .iter()
            .any(|location| location.is_executable_location());
        (is_applied || is_executable)
            .then_some("the subgraph does not import it from the same spec with \"@link\"")
    }

    fn links_same_spec_as_supergraph(
        &self,
        subgraph: &Subgraph<Validated>,
        directive_name: &Name,
    ) -> bool {
        let spec_identity = |schema: &FederationSchema| {
            schema
                .metadata()
                .and_then(|links| links.source_link_of_directive(directive_name))
                .map(|element| element.link.url.identity.clone())
        };
        let in_supergraph = spec_identity(&self.merged);
        in_supergraph.is_some() && in_supergraph == spec_identity(subgraph.schema())
    }

    pub(in crate::merger) fn is_merged_directive(
        &self,
        subgraph_idx: usize,
        directive_name: &Name,
    ) -> bool {
        if self
            .compose_directive_manager
            .should_compose_directive(&self.names[subgraph_idx], directive_name)
        {
            return true;
        }

        if self
            .directives_using_join_directive
            .contains(directive_name)
        {
            // This directive will be added as `@join__directive` by the `add_join_directive_directives`
            // method. So, we skip the normal merging logic.
            return false;
        }

        if self
            .merged_federation_directive_names
            .contains(directive_name.as_str())
        {
            return self.links_directive_to_spec(&self.subgraphs[subgraph_idx], directive_name);
        }

        GRAPHQL_BUILT_IN_DIRECTIVES.contains(&directive_name.as_str())
    }

    /// Federation directive names are collected across all subgraphs, but a subgraph that does
    /// not link a directive may define its own directive under the same name. Only the link says
    /// which one it is. Comparing definitions instead would make the meaning of a subgraph depend
    /// on the other subgraphs it is composed with.
    pub(in crate::merger) fn links_directive_to_spec(
        &self,
        subgraph: &Subgraph<Validated>,
        directive_name: &Name,
    ) -> bool {
        let Some(LinkedElement {
            link,
            name_in_spec: Some(name_in_spec),
        }) = subgraph
            .schema()
            .metadata()
            .and_then(|links| links.source_link_of_directive(directive_name))
        else {
            return false;
        };
        SPEC_REGISTRY
            .get_composition_spec(&link, &name_in_spec)
            .is_some()
    }

    pub(in crate::merger) fn is_merged_directive_definition(
        &self,
        subgraph_name: &str,
        definition: &DirectiveDefinition,
    ) -> bool {
        if self
            .compose_directive_manager
            .should_compose_directive(subgraph_name, &definition.name)
        {
            return true;
        }

        // Merging an executable directive into one that comes from a spec would intersect the
        // spec locations away and remove it.
        !GRAPHQL_BUILT_IN_DIRECTIVES.contains(&definition.name.as_str())
            && !self.reserved_directive_names.contains(&definition.name)
            && definition
                .locations
                .iter()
                .any(|loc| loc.is_executable_location())
    }

    /// Gets the names of all Object types that should be merged. This excludes types that are part
    /// of the link or join specs. Assumes all candidate types have at least been shallow-copied to
    /// the supergraph schema already.
    fn get_merged_object_type_names(&self) -> Vec<Name> {
        self.merged
            .referencers()
            .object_types
            .keys()
            .filter(|n| self.should_merge_type(n))
            .cloned()
            .collect_vec()
    }

    /// Gets the names of all Interface types that should be merged. This excludes types that are
    /// part of the link or join specs. Assumes all candidate types have at least been
    /// shallow-copied to the supergraph schema already.
    fn get_merged_interface_type_names(&self) -> Vec<Name> {
        self.merged
            .referencers()
            .interface_types
            .keys()
            .filter(|n| self.should_merge_type(n))
            .cloned()
            .collect_vec()
    }

    /// Gets the names of all Union types that should be merged. This excludes types that are part
    /// of the link or join specs. Assumes all candidate types have at least been shallow-copied to
    /// the supergraph schema already.
    fn get_merged_union_type_names(&self) -> Vec<Name> {
        self.merged
            .referencers()
            .union_types
            .keys()
            .filter(|n| self.should_merge_type(n))
            .cloned()
            .collect_vec()
    }

    /// Gets the names of all InputObject types that should be merged. This excludes types that are
    /// part of the link or join specs. Assumes all candidate types have at least been shallow-copied
    /// to the supergraph schema already.
    fn get_merged_input_object_type_names(&self) -> Vec<Name> {
        self.merged
            .referencers()
            .input_object_types
            .keys()
            .filter(|n| self.should_merge_type(n))
            .cloned()
            .collect_vec()
    }

    /// Gets the names of all Scalar types that should be merged. This excludes types that are part
    /// of the link or join specs. Assumes all candidate types have at least been shallow-copied to
    /// the supergraph schema already.
    fn get_merged_scalar_type_names(&self) -> Vec<Name> {
        self.merged
            .referencers()
            .scalar_types
            .keys()
            .filter(|n| self.should_merge_type(n))
            .cloned()
            .collect_vec()
    }

    /// Gets the names of all Enum types that should be merged. This excludes types that are part
    /// of the link or join specs. Assumes all candidate types have at least been shallow-copied to
    /// the supergraph schema already.
    fn get_merged_enum_type_names(&self) -> Vec<Name> {
        self.merged
            .referencers()
            .enum_types
            .keys()
            .filter(|n| self.should_merge_type(n))
            .cloned()
            .collect_vec()
    }

    fn should_merge_type(&self, name: &Name) -> bool {
        if self
            .merged
            .schema()
            .types
            .get(name)
            .is_some_and(|ty| ty.is_built_in())
        {
            return false;
        }
        if self
            .link_spec_definition
            .is_spec_type_name(&self.merged, name)
            .is_ok_and(|b| b)
        {
            return false;
        }
        if self
            .join_spec_definition
            .is_spec_type_name(&self.merged, name)
            .is_ok_and(|b| b)
        {
            return false;
        }
        true
    }

    fn merge_implements(&mut self, type_def: &Name) -> Result<(), FederationError> {
        let dest = self.merged.get_type(type_def)?;
        let dest: ObjectOrInterfaceTypeDefinitionPosition = dest.try_into().map_err(|_| {
            internal_error!(
                "Expected type {} to be an Object or Interface type, but it is not",
                type_def
            )
        })?;
        let mut implemented = IndexSet::default();
        for (idx, subgraph) in self.subgraphs.iter().enumerate() {
            let Some(ty) = subgraph.schema().schema().types.get(type_def) else {
                continue;
            };
            let graph_name = self.join_spec_name(idx)?.clone();
            match ty {
                ExtendedType::Object(obj) => {
                    for implemented_itf in obj.implements_interfaces.iter() {
                        implemented.insert(implemented_itf.clone());
                        let join_implements = self.join_spec_definition.implements_directive(
                            &self.merged,
                            graph_name.clone(),
                            implemented_itf,
                        )?;
                        dest.insert_directive(&mut self.merged, Node::new(join_implements))?;
                    }
                }
                ExtendedType::Interface(itf) => {
                    for implemented_itf in itf.implements_interfaces.iter() {
                        implemented.insert(implemented_itf.clone());
                        let join_implements = self.join_spec_definition.implements_directive(
                            &self.merged,
                            graph_name.clone(),
                            implemented_itf,
                        )?;
                        dest.insert_directive(&mut self.merged, Node::new(join_implements))?;
                    }
                }
                _ => continue,
            }
        }
        for implemented_itf in implemented {
            // Strip extension_id so all interfaces land on the base type definition.
            let implemented_itf = Node::new((*implemented_itf).clone());
            dest.insert_implements_interface(&mut self.merged, implemented_itf)?;
        }
        Ok(())
    }

    pub(crate) fn merge_object(
        &mut self,
        obj: ObjectTypeDefinitionPosition,
    ) -> Result<(), FederationError> {
        let is_entity = self.hint_on_inconsistent_entity(&obj)?;
        let is_value_type = !is_entity && !self.merged.is_root_type(&obj.type_name);
        let is_subscription = self.merged.is_subscription_root_type(&obj.type_name);

        let added = self.add_fields_shallow(obj.clone())?;
        let mut subgraph_types =
            IndexMap::with_capacity_and_hasher(self.subgraphs.len(), Default::default());
        for (idx, subgraph) in self.subgraphs.iter().enumerate() {
            let maybe_ty: Option<ObjectOrInterfaceTypeDefinitionPosition> = subgraph
                .schema()
                .try_get_type(&obj.type_name)
                .and_then(|ty| ty.try_into().ok());
            subgraph_types.insert(idx, maybe_ty);
        }

        if added.is_empty() {
            trace!("Object has no fields to merge, removing from schema");
            obj.remove(&mut self.merged)?;
        } else {
            for (field, subgraph_fields) in added {
                if is_value_type {
                    self.hint_on_inconsistent_value_type_field(
                        &subgraph_types,
                        &ObjectOrInterfaceTypeDefinitionPosition::Object(obj.clone()),
                        &field,
                    )?;
                }
                let merge_context = self.validate_override(&subgraph_fields, &field)?;

                if is_subscription {
                    self.validate_subscription_field(&subgraph_fields, &field)?;
                }

                self.merge_field(&subgraph_fields, &field, &merge_context)?;
                self.validate_field_sharing(&subgraph_fields, &field, &merge_context)?;
            }
        }
        Ok(())
    }

    pub(crate) fn validate_override(
        &mut self,
        sources: &Sources<ObjectOrInterfaceFieldDefinitionPosition>,
        dest: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<FieldMergeContext, FederationError> {
        let mut result = FieldMergeContext::new(sources.keys().copied());

        // Check if this field has any @override directives
        // Note: A field might be an interface in the merged schema but an object field in a subgraph
        // (e.g., with @interfaceObject), so we need to check both object and interface fields.
        let field_pos: FieldDefinitionPosition = dest.clone().into();
        let has_override = match &field_pos {
            FieldDefinitionPosition::Object(obj_field) => {
                self.fields_with_override.object_fields.contains(obj_field)
            }
            FieldDefinitionPosition::Interface(itf_field) => {
                // Check both interface fields and object fields (for @interfaceObject case)
                let obj_field = ObjectFieldDefinitionPosition {
                    type_name: itf_field.type_name.clone(),
                    field_name: itf_field.field_name.clone(),
                };
                self.fields_with_override
                    .interface_fields
                    .contains(itf_field)
                    || self.fields_with_override.object_fields.contains(&obj_field)
            }
            FieldDefinitionPosition::Union(_) => false,
        };

        if !has_override {
            return Ok(result);
        }

        // Structure to hold mapped information about each source
        struct MappedValue {
            idx: usize,
            #[allow(dead_code)]
            name: String,
            is_interface_field: bool,
            is_interface_object: bool,
            interface_object_abstracting_fields: Vec<ObjectFieldDefinitionPosition>,
            override_directive: Option<Node<Directive>>,
        }

        // convert sources to a map so we don't have to keep scanning through the array to find a source
        // PORT NOTE: JS created subgraph_map in two iterations - it was iterating over sources to
        // create subgraph index to MappedValue mapping and then using that mapping to create final
        // collections
        let mut subgraphs_with_override: Vec<String> = Vec::new();
        let mut subgraph_map: HashMap<String, MappedValue> = HashMap::new();
        for (idx, source) in sources.iter() {
            let subgraph_name = self.names[*idx].clone();
            match source {
                None => {
                    // While the subgraph may not have the field directly, it could have "stand-in" for that field
                    // through @interfaceObject, and it is those stand-ins that would be effectively overridden.
                    let interface_object_abstracting_fields =
                        self.fields_in_source_if_abstracted_by_interface_object(dest, *idx)?;

                    if !interface_object_abstracting_fields.is_empty() {
                        subgraph_map.insert(
                            subgraph_name.clone(),
                            MappedValue {
                                idx: *idx,
                                name: subgraph_name,
                                is_interface_field: false,
                                is_interface_object: false,
                                interface_object_abstracting_fields,
                                override_directive: None,
                            },
                        );
                    }
                }
                Some(source) => {
                    let subgraph = &self.subgraphs[*idx];
                    let is_interface_field = subgraph
                        .schema()
                        .schema()
                        .get_interface(source.type_name())
                        .is_some();
                    let candidate_intf_object_in_subgraph =
                        TypeDefinitionPosition::Object(ObjectTypeDefinitionPosition {
                            type_name: dest.type_name().clone(),
                        });
                    let is_interface_object =
                        subgraph.is_interface_object_type(&candidate_intf_object_in_subgraph);
                    let override_directive = self.get_override_directive(*idx, source)?;
                    if override_directive.is_some() {
                        subgraphs_with_override.push(subgraph_name.clone());
                    }
                    subgraph_map.insert(
                        subgraph_name.clone(),
                        MappedValue {
                            idx: *idx,
                            name: subgraph_name,
                            is_interface_field,
                            is_interface_object,
                            interface_object_abstracting_fields: Vec::new(),
                            override_directive,
                        },
                    );
                }
            }
        }

        // for each subgraph that has an @override directive, check to see if any errors or hints should be surfaced
        for subgraph_name in subgraphs_with_override.iter() {
            let mapped_value = subgraph_map.get(subgraph_name).unwrap();
            let Some(ref override_directive) = mapped_value.override_directive else {
                continue;
            };

            let idx = mapped_value.idx;

            // Error: @override on interface field
            if mapped_value.is_interface_field {
                self.error_reporter.add_error(CompositionError::OverrideOnInterface {
                    message: format!(
                        "@override cannot be used on field \"{}\" on subgraph \"{}\": @override is not supported on interface type fields.",
                        dest, subgraph_name
                    ),
                });
                continue;
            }

            // Error: @override on @interfaceObject field
            if mapped_value.is_interface_object {
                self.error_reporter.add_error(CompositionError::OverrideCollisionWithAnotherDirective {
                    message: format!(
                        "@override is not yet supported on fields of @interfaceObject types: cannot be used on field \"{}\" on subgraph \"{}\".",
                        dest, subgraph_name
                    ),
                });
                continue;
            }

            // validate the "from" argument
            let source_subgraph_name = self.get_override_from_argument(override_directive)?;
            let default_range =
                LineColumn { line: 0, column: 0 }..LineColumn { line: 0, column: 0 };
            if !self.names.contains(&source_subgraph_name) {
                // error: unknown target
                result.set_override_with_unknown_target(idx);
                let suggestions = suggestion_list(&source_subgraph_name, self.names.clone());
                let extra_msg = did_you_mean(suggestions);
                self.error_reporter.add_hint(CompositionHint {
                    definition: HintCode::FromSubgraphDoesNotExist.definition(),
                    message: format!(
                        "Source subgraph \"{}\" for field \"{}\" on subgraph \"{}\" does not exist.{extra_msg}",
                        source_subgraph_name, dest, subgraph_name
                    ),
                    locations: vec![SubgraphLocation {
                        subgraph: subgraph_name.clone(),
                        range: default_range,
                    }],
                });
            } else if source_subgraph_name == *subgraph_name {
                // error: source and destination are the same
                self.error_reporter.add_error(CompositionError::OverrideFromSelfError {
                    message: format!(
                        "Source and destination subgraphs \"{}\" are the same for overridden field \"{}\"",
                        source_subgraph_name, dest
                    ),
                });
            } else if subgraphs_with_override.contains(&source_subgraph_name) {
                // error: source also has @override
                self.error_reporter.add_error(CompositionError::OverrideSourceHasOverride {
                    message: format!(
                        "Field \"{}\" on subgraph \"{}\" is also marked with directive @override in subgraph \"{}\". Only one @override directive is allowed per field.",
                        dest, subgraph_name, source_subgraph_name
                    ),
                });
            } else if !subgraph_map.contains_key(&source_subgraph_name) {
                // hint: source schema no longer contains the field
                self.error_reporter.add_hint(CompositionHint {
                    definition: HintCode::OverrideDirectiveCanBeRemoved.definition(),
                    message: format!(
                        "Field \"{}\" on subgraph \"{}\" no longer exists in the from subgraph. The @override directive can be removed.",
                        dest, subgraph_name
                    ),
                    locations: vec![SubgraphLocation {
                        subgraph: subgraph_name.clone(),
                        range: default_range.clone(),
                    }],
                });
            } else {
                // Get the source subgraph index
                let from_idx = self
                    .names
                    .iter()
                    .position(|n| n == &source_subgraph_name)
                    .unwrap();
                // For now, we don't supporting overriding a field that is not truly in the source subgraph,
                // but is instead abstracted by one or more @interfaceObject.
                let source_mapped = subgraph_map.get(&source_subgraph_name).unwrap();
                if !source_mapped.interface_object_abstracting_fields.is_empty() {
                    let abstracting_types = human_readable_types(
                        source_mapped
                            .interface_object_abstracting_fields
                            .iter()
                            .map(|f| f.type_name.clone()),
                    );
                    self.error_reporter.add_error(CompositionError::OverrideCollisionWithAnotherDirective {
                        message: format!(
                            "Invalid @override on field \"{dest}\" of subgraph \"{subgraph_name}\": source subgraph \"{source_subgraph_name}\" does not have field \"{dest}\" but abstracts it in {abstracting_types} and overriding abstracted fields is not supported.",
                        ),
                    });
                    continue;
                }

                // check to make sure that there is no conflicting @provides, @requires, or @external directives
                if let Some((conflicting_directive_name, conflicting_subgraph_name)) =
                    self.override_conflicts_with_other_directive(idx, from_idx, dest)?
                {
                    self.error_reporter.add_error(CompositionError::OverrideCollisionWithAnotherDirective {
                        message: format!(
                            "@override cannot be used on field \"{}\" on subgraph \"{}\" since \"{}\" on \"{}\" is marked with directive \"@{}\"",
                            dest, subgraph_name, dest, conflicting_subgraph_name, conflicting_directive_name
                        ),
                    });
                    continue;
                }

                // If we get here, the @override is valid
                // if the field being overridden is used, then we need to add an @external directive
                let override_label = self.get_override_label_argument(override_directive)?;
                let overridden_field_is_referenced = self.subgraphs[from_idx]
                    .metadata()
                    .is_field_used(&dest.clone().into());

                // Check if the from field is already marked @external
                if self.is_field_external(from_idx, &dest.clone().into()) {
                    // The from field is explicitly marked external by the user (which means it is "used"
                    // and cannot be completely removed) so the @override can be removed.
                    self.error_reporter.add_hint(CompositionHint {
                        definition: HintCode::OverrideDirectiveCanBeRemoved.definition(),
                        message: format!(
                            "Field \"{}\" on subgraph \"{}\" is not resolved anymore by the from subgraph (it is marked \"@external\" in \"{}\"). The @override directive can be removed.",
                            dest, subgraph_name, source_subgraph_name
                        ),
                        locations: vec![SubgraphLocation {
                            subgraph: subgraph_name.clone(),
                            range: default_range.clone(),
                        }],
                    });
                } else if overridden_field_is_referenced {
                    result.set_used_overridden(from_idx);
                    if override_label.is_none() {
                        // No label, but field is referenced - add hint
                        self.error_reporter.add_hint(CompositionHint {
                            definition: HintCode::OverriddenFieldCanBeRemoved.definition(),
                            message: format!(
                                "Field \"{}\" on subgraph \"{}\" is overridden. It is still used in some federation directive(s) (@key, @requires, and/or @provides) and/or to satisfy interface constraint(s), but consider marking it @external explicitly or removing it along with its references.",
                                dest, source_subgraph_name
                            ),
                            locations: vec![SubgraphLocation {
                                subgraph: source_subgraph_name.clone(),
                                range: default_range.clone(),
                            }],
                        });
                    }
                } else {
                    result.set_unused_overridden(from_idx);
                    if override_label.is_none() {
                        // No label and field is not referenced - suggest removal
                        self.error_reporter.add_hint(CompositionHint {
                            definition: HintCode::OverriddenFieldCanBeRemoved.definition(),
                            message: format!(
                                "Field \"{}\" on subgraph \"{}\" is overridden. Consider removing it.",
                                dest, source_subgraph_name
                            ),
                            locations: vec![SubgraphLocation {
                                subgraph: source_subgraph_name.clone(),
                                range: default_range.clone(),
                            }],
                        });
                    }
                }

                // Handle override label
                if let Some(override_label) = override_label {
                    let is_valid = if LABEL_REGEX.is_match(&override_label) {
                        true
                    } else if let Some(percent) = PERCENT_REGEX
                        .captures(&override_label)
                        .and_then(|captures| captures.get(1))
                        .and_then(|percent_str| percent_str.as_str().parse::<f64>().ok())
                    {
                        (0.0..=100.0).contains(&percent)
                    } else {
                        false
                    };

                    if is_valid {
                        result.set_override_label(idx, override_label.clone());
                        result.set_override_label(from_idx, override_label.clone());
                    } else {
                        self.error_reporter.add_error(CompositionError::OverrideLabelInvalid {
                            message: format!(
                                "Invalid @override label \"{}\" on field \"{}\" on subgraph \"{}\": labels must start with a letter and after that may contain alphanumerics, underscores, minuses, colons, periods, or slashes. Alternatively, labels may be of the form \"percent(x)\" where x is a float between 0-100 inclusive.",
                                override_label, dest, subgraph_name
                            ),
                        });
                    }

                    // Add migration hint if label is valid
                    if is_valid {
                        let message = if overridden_field_is_referenced {
                            format!(
                                "Field \"{}\" on subgraph \"{}\" is currently being migrated via progressive @override. It is still used in some federation directive(s) (@key, @requires, and/or @provides) and/or to satisfy interface constraint(s). Once the migration is complete, consider marking it @external explicitly or removing it along with its references.",
                                dest, source_subgraph_name
                            )
                        } else {
                            format!(
                                "Field \"{}\" is currently being migrated with progressive @override. Once the migration is complete, remove the field from subgraph \"{}\".",
                                dest, source_subgraph_name
                            )
                        };

                        self.error_reporter.add_hint(CompositionHint {
                            definition: HintCode::OverrideMigrationInProgress.definition(),
                            message,
                            locations: vec![SubgraphLocation {
                                subgraph: source_subgraph_name.clone(),
                                range: default_range.clone(),
                            }],
                        });
                    }
                }
            }
        }

        Ok(result)
    }

    fn get_override_directive(
        &self,
        source_idx: usize,
        field: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Option<Node<Directive>>, FederationError> {
        let subgraph = &self.subgraphs[source_idx];
        let Some(override_directive_name) = subgraph.override_directive_name() else {
            return Ok(None);
        };

        let directives = match field {
            ObjectOrInterfaceFieldDefinitionPosition::Object(obj_field) => {
                obj_field.get_applied_directives(subgraph.schema(), &override_directive_name)
            }
            ObjectOrInterfaceFieldDefinitionPosition::Interface(itf_field) => {
                itf_field.get_applied_directives(subgraph.schema(), &override_directive_name)
            }
        };

        if let Some(directive) = directives.first() {
            return Ok(Some(Node::new(directive.as_ref().clone())));
        }
        Ok(None)
    }

    fn get_override_from_argument(
        &self,
        directive: &Node<Directive>,
    ) -> Result<String, FederationError> {
        for arg in directive.arguments.iter() {
            if arg.name.as_str() == "from"
                && let Value::String(s) = arg.value.as_ref()
            {
                return Ok(s.to_string());
            }
        }
        bail!("@override directive missing 'from' argument")
    }

    fn get_override_label_argument(
        &self,
        directive: &Node<Directive>,
    ) -> Result<Option<String>, FederationError> {
        for arg in directive.arguments.iter() {
            if arg.name.as_str() == "label"
                && let Value::String(s) = arg.value.as_ref()
            {
                return Ok(Some(s.to_string()));
            }
        }
        Ok(None)
    }

    fn override_conflicts_with_other_directive(
        &self,
        overriding_idx: usize,
        from_idx: usize,
        field: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<Option<(String, String)>, FederationError> {
        let from_subgraph = &self.subgraphs[from_idx];
        let from_subgraph_name = &self.names[from_idx];

        // Check for conflict with @requires
        if let Some(requires_name) = from_subgraph.requires_directive_name()
            && field.has_applied_directive(from_subgraph.schema(), &requires_name)
        {
            return Ok(Some((
                requires_name.to_string(),
                from_subgraph_name.clone(),
            )));
        }

        // Check for conflict with @provides
        if let Some(provides_name) = from_subgraph.provides_directive_name()
            && field.has_applied_directive(from_subgraph.schema(), &provides_name)
        {
            return Ok(Some((
                provides_name.to_string(),
                from_subgraph_name.clone(),
            )));
        }

        // Check for conflict with @external
        let overriding_subgraph_name = &self.names[overriding_idx];
        let field_pos: FieldDefinitionPosition = field.clone().into();
        if let Some(external_name) = from_subgraph.external_directive_name()
            && self.is_field_external(overriding_idx, &field_pos)
        {
            return Ok(Some((
                external_name.to_string(),
                overriding_subgraph_name.clone(),
            )));
        }

        Ok(None)
    }

    fn validate_subscription_field<T>(
        &mut self,
        sources: &Sources<T>,
        dest: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<(), FederationError> {
        // no subgraph marks field as @shareable
        let mut fields_with_shareable: Sources<Node<FieldDefinition>> = Default::default();
        for (idx, unit) in sources.iter() {
            if unit.is_some() {
                let subgraph = &self.subgraphs[*idx];
                let shareable_directive_name = &subgraph
                    .metadata()
                    .federation_spec_definition()
                    .shareable_directive_definition(subgraph.schema())?
                    .name;
                if dest.has_applied_directive(subgraph.schema(), shareable_directive_name) {
                    let field = dest.get(subgraph.schema().schema())?;
                    fields_with_shareable.insert(*idx, Some(field.clone()));
                }
            }
        }
        if !fields_with_shareable.is_empty() {
            self.error_reporter
                .add_error(CompositionError::InvalidFieldSharing {
                    message:
                        "Fields on root level subscription object cannot be marked as shareable"
                            .to_string(),
                    locations: self.source_locations(&fields_with_shareable),
                });
        }
        Ok(())
    }

    fn are_all_fields_external(
        &self,
        idx: usize,
        ty: &ObjectOrInterfaceTypeDefinitionPosition,
    ) -> Result<bool, FederationError> {
        let subgraph = &self.subgraphs[idx];
        Ok(ty.fields(subgraph.schema().schema())?.all(|field| {
            subgraph
                .metadata()
                .external_metadata()
                .is_external(&FieldDefinitionPosition::from(field.clone()))
        }))
    }

    /// Whether any subgraph applies @inaccessible to an element at one of `positions` or to its
    /// parent. Applying it in a single subgraph hides the element in the supergraph. Reading the
    /// subgraphs rather than the merged schema keeps the answer correct before the element has
    /// been merged. Every position must exist in its subgraph.
    pub(in crate::merger) fn is_inaccessible_in_any_subgraph<P: IsInaccessibleExt>(
        &self,
        positions: impl IntoIterator<Item = (usize, P)>,
    ) -> Result<bool, FederationError> {
        for (idx, pos) in positions {
            let Some(subgraph) = self.subgraphs.get(idx) else {
                continue;
            };
            let Some(inaccessible) = subgraph.inaccessible_directive_name() else {
                continue;
            };
            if pos.is_inaccessible(subgraph.schema(), &inaccessible)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // Clients cannot select an @inaccessible field, and internal uses such as @requires are
    // checked by satisfiability, so a partially defined one is an intentional rollout rather than
    // something to hint about.
    fn is_value_type_field_inaccessible(
        &self,
        sources: &Sources<ObjectOrInterfaceTypeDefinitionPosition>,
        field: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<bool, FederationError> {
        let defining_types: Vec<(usize, ObjectOrInterfaceTypeDefinitionPosition)> = sources
            .iter()
            .filter_map(|(idx, source)| {
                let source = source.as_ref()?;
                let types = &self.subgraphs[*idx].schema().schema().types;
                types
                    .contains_key(source.type_name())
                    .then(|| (*idx, source.clone()))
            })
            .collect();
        // The type check covers subgraphs that hide the whole type without defining the field.
        let defining_fields = defining_types.iter().filter_map(|(idx, ty)| {
            let field = ty.field(field.field_name().clone());
            field.try_get(self.subgraphs[*idx].schema().schema())?;
            Some((*idx, field))
        });
        Ok(self.is_inaccessible_in_any_subgraph(defining_fields)?
            || self.is_inaccessible_in_any_subgraph(defining_types.iter().cloned())?)
    }

    pub(crate) fn hint_on_inconsistent_value_type_field(
        &mut self,
        sources: &Sources<ObjectOrInterfaceTypeDefinitionPosition>,
        dest: &ObjectOrInterfaceTypeDefinitionPosition,
        field: &ObjectOrInterfaceFieldDefinitionPosition,
    ) -> Result<(), FederationError> {
        let (hint_id, type_description) = match field {
            ObjectOrInterfaceFieldDefinitionPosition::Object(_) => (
                HintCode::InconsistentObjectValueTypeField,
                "non-entity object",
            ),
            ObjectOrInterfaceFieldDefinitionPosition::Interface(_) => {
                (HintCode::InconsistentInterfaceValueTypeField, "interface")
            }
        };
        for (idx, source) in sources.iter() {
            let Some(source) = source else {
                trace!(
                    "Subgraph {} does not provide source for {}",
                    self.names[*idx], dest
                );
                continue;
            };
            let subgraph = &self.subgraphs[*idx];
            if !subgraph
                .schema()
                .schema()
                .types
                .contains_key(dest.type_name())
            {
                trace!(
                    "Subgraph {} does not define type {}",
                    self.names[*idx], source
                );
                continue;
            }
            let field_is_defined = source
                .field(field.field_name().clone())
                .try_get(subgraph.schema().schema())
                .is_some();
            if !field_is_defined
                && !self.are_all_fields_external(*idx, source)?
                && !subgraph.is_interface_object_type(&source.clone().into())
                && !matches!(dest, ObjectOrInterfaceTypeDefinitionPosition::Interface(_)
                    if self.is_field_provided_by_an_interface_object(field.field_name(), dest.type_name()))
                && !self.is_value_type_field_inaccessible(sources, field)?
            {
                self.error_reporter.report_mismatch_hint(
                        hint_id.clone(),
format!("Field \"{field}\" of {} type \"{}\" is defined in some but not all subgraphs that define \"{}\": ",
                            type_description,
                            dest.type_name(),
                            dest.type_name(),
                        ),
                        dest,
                        sources,
                        &self.subgraphs,
                        |_| Some("yes".to_string()),
                        |pos, idx| pos.field(field.field_name().clone())
                            .try_get(self.subgraphs[idx].schema().schema())
                            .map(|_| "yes".to_string())
                            .or(Some("no".to_string())),
                                                |_, subgraphs| format!("\"{field}\" is defined in {}", subgraphs.unwrap_or_default()),
                        |_, subgraphs| format!(" but not in {}", subgraphs),

                        false,
                        false,
                    );
                break;
            }
        }
        Ok(())
    }

    fn hint_on_inconsistent_entity(
        &mut self,
        obj: &ObjectTypeDefinitionPosition,
    ) -> Result<bool, FederationError> {
        let mut source_as_entity = Vec::new();
        let mut source_as_non_entity = Vec::new();

        let mut sources: Sources<_> = Default::default();
        for (idx, subgraph) in self.subgraphs.iter().enumerate() {
            let Some(key_directive_name) = subgraph.key_directive_name() else {
                continue;
            };
            if let Some(node) = obj.try_get(subgraph.schema().schema()) {
                sources.insert(idx, Some(node));
                if obj.has_applied_directive(subgraph.schema(), &key_directive_name) {
                    source_as_entity.push(node);
                } else {
                    source_as_non_entity.push(node);
                }
            }
        }
        if !source_as_entity.is_empty() && !source_as_non_entity.is_empty() {
            self.error_reporter.report_mismatch_hint(
                HintCode::InconsistentEntity,
                format!("Type \"{}\" is declared as an entity (has a @key applied) in some but not all defining subgraphs: ",
                    obj.type_name,
                ),
                obj,
                &sources,
                &self.subgraphs,
                // Categorize whether the source has a @key or not.
                |_| Some("no".to_string()),
                |idx, _| if source_as_entity.contains(idx) { Some("yes".to_string()) } else { Some("no".to_string()) },
                // Note that the first callback is for elements that are "like the supergraph". In this case the supergraph has no @key.
                |_, subgraphs| format!("it has no @key in {}", subgraphs.unwrap_or_default()),
                |_, subgraphs| format!(" but has some @key in {}", subgraphs),
                false,
                false,
            );
        }
        Ok(!source_as_entity.is_empty())
    }

    fn merge_schema_definition(&mut self) -> Result<(), FederationError> {
        let sources: Sources<SchemaDefinitionPosition> = self
            .subgraphs
            .iter()
            .enumerate()
            .map(|(idx, _subgraph)| (idx, Some(SchemaDefinitionPosition {})))
            .collect();
        let dest = SchemaDefinitionPosition {};

        self.merge_description(&sources, &dest)?;
        self.record_applied_directives_to_merge(&sources, &dest)?;

        // Root types are already validated to be consistent across subgraphs. See
        // [crate::schema::validators::::validate_consistent_root_fields].
        for root_kind in SchemaRootDefinitionKind::iter() {
            for (idx, source) in sources.iter() {
                let Some(source) = source else {
                    continue;
                };
                let subgraph = &self.subgraphs[*idx];
                if let Some(root_type) = source.get_root_type(subgraph.schema(), root_kind) {
                    trace!(
                        "Setting supergraph root {} to type named {} (from subgraph {})",
                        root_kind, root_type, subgraph.name
                    );
                    // Strip extension_id so the root type is serialized as part
                    // of the base schema definition, not an extension.
                    let root_name = Node::new((**root_type).clone());
                    dest.set_root_type(&mut self.merged, root_kind, root_name)?;
                    break;
                }
            }
        }
        self.add_join_directive_directives(&sources, &dest)?;
        Ok(())
    }

    fn merge_directive_definitions(&mut self) -> Result<(), FederationError> {
        // We should skip the supergraph specific directives, that is the @link and @join directives.

        // Collect all directive names from both the merged schema and the compose directive manager
        let directive_names: IndexSet<Name> = self
            .merged
            .schema()
            .directive_definitions
            .keys()
            .cloned()
            .collect();

        for directive_name in directive_names {
            if self
                .link_spec_definition
                .is_spec_directive_name(&self.merged, &directive_name)
                .is_ok_and(|b| b)
                || self
                    .join_spec_definition
                    .is_spec_directive_name(&self.merged, &directive_name)
                    .is_ok_and(|b| b)
            {
                continue;
            }
            self.merge_directive_definition(&directive_name)?;
        }
        Ok(())
    }

    fn validate_query_root(&mut self) {
        if self.merged.schema().schema_definition.query.is_none() {
            self.error_reporter_mut()
                .add_error(CompositionError::QueryRootMissing {
                message:
                    "No queries found in any subgraph: a supergraph must have a query root type."
                        .to_string(),
            });
        }
    }

    fn add_missing_interface_object_fields_to_implementations(
        &mut self,
    ) -> Result<(), FederationError> {
        let mut fields_to_insert: IndexMap<ObjectFieldDefinitionPosition, FieldDefinition> =
            IndexMap::default();
        let mut external_fields_to_update: IndexMap<ObjectFieldDefinitionPosition, DirectiveList> =
            IndexMap::default();
        let mut conflicting_field_errors = Vec::new();

        let access_control_directive_names: IndexSet<Name> = self
            .access_control_directives_in_supergraph
            .iter()
            .map(|(_, name)| name.clone())
            .collect();
        // For each merged object types, we check if we're missing a field from one of the implemented interface.
        // If we do, then we look if one of the subgraph provides that field as a (non-external) interface object
        // type, and if that's the case, we add the field to the object.
        for (name, extended_type) in &self.merged.schema().types {
            if let ExtendedType::Object(object) = extended_type {
                for intf in &object.implements_interfaces {
                    if let Some(interface) = self.merged.schema().get_interface(intf) {
                        for (intf_field_name, intf_field) in &interface.fields {
                            let candidate_field = ObjectFieldDefinitionPosition {
                                type_name: name.clone(),
                                field_name: intf_field_name.clone(),
                            };

                            // check if field was already processed
                            if fields_to_insert.contains_key(&candidate_field)
                                || external_fields_to_update.contains_key(&candidate_field)
                            {
                                continue;
                            }

                            if let Some(obj_field) = object.fields.get(intf_field_name) {
                                // An implementation may locally declare a field as `@external` purely to reference it in
                                // a `@requires` clause, in which case it already exists on the object so it won't be
                                // propagated from interface object. But that field's only "real" definition is the abstracting
                                // `@interfaceObject` field, so directives that only apply there (e.g. `@tag`) still need
                                // to be propagated onto it.

                                // we need to check if field is fully @external i.e. it is defined in all subgraphs as @external
                                if !obj_field.directives.is_empty()
                                    && obj_field.directives.iter().all(|d| {
                                        self.join_spec_definition
                                            .field_directive_arguments(d)
                                            .is_ok_and(|args| args.external.is_some_and(|e| e))
                                    })
                                {
                                    // NOTE: This is a sanity check as this field HAS TO be provided by
                                    // @interfaceObject. Otherwise, it would result in invalid graph as
                                    // we wouldn't be able to resolve a field that is external everywhere
                                    // (we already validated it when merging field).
                                    if self.is_field_provided_by_an_interface_object(
                                        intf_field_name,
                                        intf,
                                    ) {
                                        let copied_directives = intf_field
                                            .directives
                                            .iter()
                                            .filter(|d| {
                                                // filter access control directives for now as they will be merged later one
                                                !access_control_directive_names.contains(&d.name)
                                                // filter join__field directives as they don't have to be added
                                                && !self
                                                .join_spec_definition
                                                .is_spec_directive_name(&self.merged, &d.name)
                                                .unwrap_or(false)
                                            })
                                            .cloned()
                                            .collect();
                                        external_fields_to_update
                                            .insert(candidate_field, copied_directives);
                                    }
                                }
                            } else {
                                // Note that we don't blindly add the field yet, that would be incorrect in many cases (and we
                                // have a specific validation that return a user-friendly error in such incorrect cases, see
                                // `postMergeValidations`). We must first check that there is some subgraph that implement
                                // that field as an "interface object", since in that case the field will genuinely be provided
                                // by that subgraph at runtime.
                                if self
                                    .is_field_provided_by_an_interface_object(intf_field_name, intf)
                                {
                                    // The field must not also be provided through @interfaceObject for other
                                    // interfaces of this type (from different subgraphs). Since we only copy the
                                    // definition from the first such interface, the result would depend on the
                                    // order of the `implements` clause, and query planning could pick an
                                    // @interfaceObject whose field definition does not match.
                                    let other_providing_interfaces: Vec<_> = object
                                        .implements_interfaces
                                        .iter()
                                        .filter(|other| {
                                            *other != intf
                                                && self.is_field_provided_by_an_interface_object(
                                                    intf_field_name,
                                                    other,
                                                )
                                        })
                                        .collect();
                                    if !other_providing_interfaces.is_empty() {
                                        let interfaces = std::iter::once(intf)
                                            .chain(other_providing_interfaces)
                                            .map(|itf| format!("\"{itf}\""));
                                        conflicting_field_errors.push(
                                            CompositionError::InterfaceObjectUsageError {
                                                message: format!(
                                                    "Field \"{candidate_field}\" is provided through @interfaceObject by multiple interfaces of \"{name}\": {}. A field of an implementation type can only be provided through a single @interfaceObject type.",
                                                    join_strings(
                                                        interfaces,
                                                        JoinStringsOptions::default()
                                                    ),
                                                ),
                                            },
                                        );
                                    }

                                    // Note it's possible that interface is abstracted away (as an interface object) in multiple
                                    // subgraphs, so we don't bother with the field definition in those subgraphs, but rather
                                    // just copy the merged definition from the interface.
                                    let mut missing_obj_node = (**intf_field).clone();
                                    // PORT NOTE: since we are copying complete field AST directly it will include all args information as well.
                                    // We only have to filter directives on field but we don't need any extra logic to filter arg directives as
                                    //   1) access control directives are not applicable on args
                                    //   2) we currently do not have a `@join__x` directive that is applied on arguments
                                    // If this changes in the future we'll need to explicitly filter them as well.
                                    missing_obj_node.directives.retain(|d| {
                                        // filter access control directives for now as they will be merged later one
                                        !access_control_directive_names.contains(&d.name)
                                            // filter join__field directives as they will be added later on
                                            && !self
                                            .join_spec_definition
                                            .is_spec_directive_name(&self.merged, &d.name)
                                            .unwrap_or(false)
                                    });
                                    // We add a special @join__field for those added field with no `graph` target. This
                                    // clarifies to the later extraction process that this particular field doesn't come
                                    // from any particular subgraph (it comes indirectly from an @interfaceObject type,
                                    // but it's very much indirect so ...).
                                    missing_obj_node
                                        .directives
                                        .push(JoinFieldBuilder::new().build());
                                    fields_to_insert.insert(candidate_field, missing_obj_node);
                                }
                            }
                        }
                    }
                }
            }
        }

        for error in conflicting_field_errors {
            self.error_reporter.add_error(error);
        }

        for (dest, ast_node) in fields_to_insert {
            trace!("Filling in missing interface object field {dest} with {ast_node}",);
            dest.insert(&mut self.merged, Node::new(ast_node))?;
            // Merge access control directives only if there are additional sources
            // (e.g. from @interfaceObject field propagation). Matches JS behavior
            // which checks `additionalSources.length > 0` before merging.
            let dest_position: DirectiveTargetPosition = dest.clone().into();
            let additional_sources = self.access_control_additional_sources()?;
            let ac_directives_to_merge: Vec<_> = self
                .access_control_directives_in_supergraph
                .iter()
                .filter(|(ac_name, _)| {
                    additional_sources.contains_key(&format!("{dest_position}_{ac_name}"))
                })
                .map(|(_, name_in_supergraph)| name_in_supergraph.clone())
                .collect();
            for name in &ac_directives_to_merge {
                self.merge_applied_directive(name, &Default::default(), &dest_position)?;
            }

            // If we had to add a field here, it means that, for this particular implementation, the
            // field is only provided through the @interfaceObject. But because the field wasn't
            // merged, it also means we haven't validated field sharing for that field, and we could
            // have field sharing concerns if the field is provided by multiple @interfaceObject.
            // So we validate field sharing now (it's convenient to wait until now as now that
            // the field is part of the supergraph, we can just call `validate_field_sharing` with
            // all sources `undefined` and it wil still find and check the `@interfaceObject`).
            let sources: Sources<ObjectOrInterfaceFieldDefinitionPosition> = self
                .names
                .iter()
                .enumerate()
                // We don't usually want undefined sources in our Sources maps,
                // but both validate_field_sharing and FieldMergeContext need the
                // undefined sources to be registered in order to do their work.
                .map(|(index, _)| (index, None))
                .collect();
            self.validate_field_sharing(
                &sources,
                &dest.clone().into(),
                &FieldMergeContext::new(sources.keys().copied()),
            )?;
        }

        for (external_field, directives_to_copy) in external_fields_to_update {
            trace!("Propagating @interfaceObject directives onto external field {external_field}");
            let dest_position: DirectiveTargetPosition = external_field.clone().into();
            external_field
                .directives_mut(self.merged.schema_mut())?
                .extend(directives_to_copy);

            let additional_sources = self.access_control_additional_sources()?;
            let ac_directives_to_merge: Vec<_> = self
                .access_control_directives_in_supergraph
                .iter()
                .filter(|(ac_name, _)| {
                    additional_sources.contains_key(&format!("{dest_position}_{ac_name}"))
                })
                .map(|(_, name_in_supergraph)| name_in_supergraph.clone())
                .collect();
            for name in &ac_directives_to_merge {
                self.merge_applied_directive(name, &Default::default(), &dest_position)?;
            }
        }

        Ok(())
    }

    fn is_field_provided_by_an_interface_object(&self, field_name: &Name, itf_name: &Name) -> bool {
        self.subgraphs.iter().any(|subgraph| {
            let obj_pos = ObjectTypeDefinitionPosition {
                type_name: itf_name.clone(),
            };
            let field_pos = obj_pos.field(field_name.clone());

            subgraph.is_interface_object_type(&obj_pos.into())
                && field_pos.try_get(subgraph.schema().schema()).is_some()
                && !subgraph.metadata().is_field_external(&field_pos.into())
        })
    }

    /// Core type merging logic for GraphQL Federation composition.
    ///
    /// Merges type references from multiple subgraphs following Federation variance rules:
    /// - For output positions: uses the most general (supertype) when types are compatible
    /// - For input positions: uses the most specific (subtype) when types are compatible
    /// - Reports errors for incompatible types, hints for compatible but inconsistent types
    /// - Tracks enum usage for validation purposes
    #[instrument(skip(self, sources, dest))]
    pub(crate) fn merge_type_reference<T>(
        &mut self,
        sources: &Sources<T>,
        dest: &T,
        is_input_position: bool,
    ) -> Result<bool, FederationError>
    where
        T: HasLocations + Display + HasType + Debug,
    {
        if sources.is_empty() {
            self.error_reporter_mut()
                .add_error(CompositionError::InternalError {
                    message: format!("No type sources provided for merging {dest}"),
                });
            return Ok(false);
        }

        let mut has_subtypes = false;
        let mut has_incompatible = false;

        let mut ty: Option<Type> = None;
        // Type references form a partially ordered set, and we wish to find the maximum element for
        // output positions and minimum element for input positions, if they exist. We do this in
        // two passes; the first pass tracks a possible candidate, and the second pass verifies the
        // candidate (if it exists) for whichever elements it hasn't been compared against yet.
        //
        // To reduce code duplication, we write a closure here that takes in a type reference and
        // an old candidate, and returns a new candidate if the old one should be replaced. (If the
        // candidates are incompatible, has_incompatible is set instead.)
        let mut check_candidate = |ty: &Option<Type>,
                                   source_idx: &usize,
                                   source: &Option<T>,
                                   has_incompatible: &mut bool|
         -> Result<Option<Type>, FederationError> {
            let Some(source) = source else {
                return Ok(None);
            };
            let subgraph = &self.subgraphs[*source_idx];
            let source_ty = source.get_type(subgraph.schema())?;
            trace!("Subgraph {} has type {}", subgraph.name, source_ty);
            // If the previous candidate did not exist or was incompatible, keep the new one.
            if *has_incompatible {
                *has_incompatible = false;
                return Ok(Some(source_ty.clone()));
            }
            let Some(ty) = ty else {
                return Ok(Some(source_ty.clone()));
            };

            if same_type(ty, source_ty) {
                trace!("Types are identical");
            } else if let Ok(true) = self.is_strict_subtype(ty, source_ty) {
                trace!("Source {source_ty} is a strict subtype of current {ty}");
                has_subtypes = true;
                if is_input_position {
                    // For inputs, update to the more specific subtype
                    return Ok(Some(source_ty.clone()));
                }
            } else if let Ok(true) = self.is_strict_subtype(source_ty, ty) {
                trace!("Current {ty} is a strict subtype of source {source_ty}");
                has_subtypes = true;
                if !is_input_position {
                    // For outputs, update to the more general supertype
                    return Ok(Some(source_ty.clone()));
                }
            } else {
                trace!("Types {ty} and source {source_ty} are incompatible");
                *has_incompatible = true;
            }
            Ok(None)
        };

        let mut ty_idx: Option<usize> = None;
        for (idx, (source_idx, source)) in sources.iter().enumerate() {
            if let Some(new_ty) = check_candidate(&ty, source_idx, source, &mut has_incompatible)? {
                ty_idx = Some(idx);
                ty = Some(new_ty);
            }
        }
        if let Some(ty_idx) = ty_idx {
            // A candidate was found; confirm it is still the maximum/minimum compared to elements
            // that came before it.
            for (source_idx, source) in sources.iter().take(ty_idx) {
                if check_candidate(&ty, source_idx, source, &mut has_incompatible)?.is_some() {
                    has_incompatible = true;
                }
                if has_incompatible {
                    break;
                }
            }
        }

        let Some(ty) = ty else {
            bail!("No type sources provided for merging {dest}");
        };

        trace!("Setting merged type of {dest} to {ty}");
        dest.set_type(&mut self.merged, ty.clone())?;

        let ast_node = dest.enum_example_ast(&self.merged).ok();
        self.track_enum_usage(&ty, dest.to_string(), ast_node, is_input_position);

        if has_incompatible {
            trace!("Type has incompatible sources, reporting mismatch error");
            let error = if T::is_argument() {
                CompositionError::FieldArgumentTypeMismatch {
                    message: format!(
                        "Type of argument \"{dest}\" is incompatible across subgraphs: it has ",
                    ),
                }
            } else {
                CompositionError::FieldTypeMismatch {
                    message: format!(
                        "Type of field \"{dest}\" is incompatible across subgraphs: it has ",
                    ),
                }
            };

            self.error_reporter.report_mismatch_error(
                error,
                &ty,
                sources,
                &self.subgraphs,
                |d| Some(format!("type \"{d}\"")),
                |s, idx| {
                    s.get_type(self.subgraphs[idx].schema())
                        .ok()
                        .map(|t| format!("type \"{t}\""))
                },
            );

            Ok(false)
        } else if has_subtypes {
            trace!("Type has different but compatible sources, reporting mismatch hint");
            let hint_code = if T::is_argument() {
                HintCode::InconsistentButCompatibleArgumentType
            } else {
                HintCode::InconsistentButCompatibleFieldType
            };

            let element_kind = if T::is_argument() {
                "argument"
            } else {
                "field"
            };

            let type_class = if is_input_position {
                "supertype"
            } else {
                "subtype"
            };

            self.error_reporter.report_mismatch_hint(
                hint_code,
                format!(
                    "Type of {element_kind} \"{dest}\" is inconsistent but compatible across subgraphs: ",
                ),
                &ty,
                sources,
                &self.subgraphs,
                |d| Some(d.to_string()),
                |s, idx| {
                    s.get_type(self.subgraphs[idx].schema())
                        .ok()
                        .map(|t| t.to_string())
                },
                |elt, subgraphs| {
                    format!(
                        "will use type \"{elt}\" (from {}) in supergraph but \"{dest}\" has ",
                        subgraphs.unwrap_or_else(|| "undefined".to_string()),
                    )
                },
                |elt, subgraphs| format!("{type_class} \"{elt}\" in {subgraphs}"),
                false,
                false,
            );

            Ok(false)
        } else {
            Ok(true)
        }
    }

    fn track_enum_usage(
        &mut self,
        typ: &Type,
        element_name: String,
        element_ast: Option<EnumExampleAst>,
        is_input_position: bool,
    ) {
        // Get the base type (unwrap nullability and list wrappers)
        let base_type_name = typ.inner_named_type();

        // Check if it's an enum type
        if let Some(&ExtendedType::Enum(_)) = self.schema().schema().types.get(base_type_name) {
            let default_example = || EnumExample {
                coordinate: element_name,
                element_ast: element_ast.clone(),
            };

            // Compute the new usage directly based on existing record and current position.
            // Once an enum reaches `Both`, it stays `Both` regardless of further observations.
            let new_usage = match self.enum_usages().get(base_type_name.as_str()) {
                Some(EnumTypeUsage::Both {
                    input_example,
                    output_example,
                }) => EnumTypeUsage::Both {
                    input_example: input_example.clone(),
                    output_example: output_example.clone(),
                },
                Some(EnumTypeUsage::Input { input_example }) if !is_input_position => {
                    EnumTypeUsage::Both {
                        input_example: input_example.clone(),
                        output_example: default_example(),
                    }
                }
                Some(EnumTypeUsage::Input { input_example }) if is_input_position => {
                    EnumTypeUsage::Input {
                        input_example: input_example.clone(),
                    }
                }
                Some(EnumTypeUsage::Output { output_example }) if is_input_position => {
                    EnumTypeUsage::Both {
                        input_example: default_example(),
                        output_example: output_example.clone(),
                    }
                }
                Some(EnumTypeUsage::Output { output_example }) if !is_input_position => {
                    EnumTypeUsage::Output {
                        output_example: output_example.clone(),
                    }
                }
                _ if is_input_position => EnumTypeUsage::Input {
                    input_example: default_example(),
                },
                _ => EnumTypeUsage::Output {
                    output_example: default_example(),
                },
            };

            // Store updated usage
            self.enum_usages_mut()
                .insert(base_type_name.to_string(), new_usage);
        }
    }

    /// Returns whether the second type is a strict subtype of the first type. This code resembles
    /// [Type::is_assignable_to], except it (1) does not allow strict equality and (2) allows for
    /// the named types to be subtypes.
    pub(in crate::merger) fn is_strict_subtype(
        &self,
        potential_supertype: &Type,
        potential_subtype: &Type,
    ) -> Result<bool, FederationError> {
        // Hardcoded subtyping rules based on the default configuration:
        // - Direct: Interface/union subtyping relationships
        // - NonNullableDowngrade: NonNull T is subtype of T
        // - ListPropagation: [T] is subtype of [U] if T is subtype of U
        // - NonNullablePropagation: NonNull T is subtype of NonNull U if T is subtype of U
        // - ListUpgrade is NOT supported (was excluded by default)

        match (potential_supertype, potential_subtype) {
            // A nullable type cannot be a subtype of a non-nullable type.
            (Type::NonNullNamed(_) | Type::NonNullList(_), Type::Named(_) | Type::List(_)) => {
                Ok(false)
            }
            // A list type cannot be a subtype of a non-list type.
            (Type::Named(_) | Type::NonNullNamed(_), Type::List(_) | Type::NonNullList(_)) => {
                Ok(false)
            }
            // A non-list type cannot be a subtype of a list type (no list upgrades).
            (Type::List(_) | Type::NonNullList(_), Type::Named(_) | Type::NonNullNamed(_)) => {
                Ok(false)
            }
            // A nullable named type can be a subtype of another nullable named type if the inner
            // types are strict subtypes.
            (Type::Named(potential_supertype), Type::Named(potential_subtype)) => {
                self.is_named_type_strict_subtype(potential_supertype, potential_subtype)
            }
            // A non-null named type can be a subtype of another non-null named type if the inner
            // types are strict subtypes.
            (Type::NonNullNamed(potential_supertype), Type::NonNullNamed(potential_subtype)) => {
                self.is_named_type_strict_subtype(potential_supertype, potential_subtype)
            }
            // A nullable list type can be a subtype of another nullable list type if the inner
            // types are strict subtypes.
            (Type::List(potential_supertype), Type::List(potential_subtype)) => {
                self.is_strict_subtype(potential_supertype, potential_subtype)
            }
            // A non-null list type can be a subtype of another non-null list type if the inner
            // types are strict subtypes.
            (Type::NonNullList(potential_supertype), Type::NonNullList(potential_subtype)) => {
                self.is_strict_subtype(potential_supertype, potential_subtype)
            }
            // A non-null named type can be a subtype of a nullable named type if the inner types
            // are subtypes.
            (Type::Named(potential_supertype), Type::NonNullNamed(potential_subtype)) => {
                Ok(potential_supertype == potential_subtype
                    || self.is_named_type_strict_subtype(potential_supertype, potential_subtype)?)
            }
            // A non-null list type can be a subtype of a nullable list type if the inner types are
            // subtypes.
            (Type::List(potential_supertype), Type::NonNullList(potential_subtype)) => {
                Ok(potential_supertype == potential_subtype
                    || self.is_strict_subtype(potential_supertype, potential_subtype)?)
            } // You'll notice we didn't need a "_ => Ok(false)" at the end here. That's because the
              // compiler can prove that the above match arms cover all cases. If you ever change
              // this code, try to keep it that way.
        }
    }

    /// Returns whether the second named type is a strict subtype of the first named type.
    fn is_named_type_strict_subtype(
        &self,
        potential_supertype: &NamedType,
        potential_subtype: &NamedType,
    ) -> Result<bool, FederationError> {
        let Some(subtype_def) = self.schema().schema().types.get(potential_subtype) else {
            bail!("Cannot find type '{}' in schema", potential_subtype);
        };

        let Some(supertype_def) = self.schema().schema().types.get(potential_supertype) else {
            bail!("Cannot find type '{}' in schema", potential_supertype);
        };

        // Direct subtyping relationships (interface/union) are always supported
        match (subtype_def, supertype_def) {
            // Object type implementing an interface
            (ExtendedType::Object(obj), ExtendedType::Interface(_)) => {
                Ok(obj.implements_interfaces.contains(potential_supertype))
            }
            // Interface extending another interface
            (ExtendedType::Interface(sub_intf), ExtendedType::Interface(_)) => {
                Ok(sub_intf.implements_interfaces.contains(potential_supertype))
            }
            // Object type that is a member of a union
            (ExtendedType::Object(_), ExtendedType::Union(union_type)) => {
                Ok(union_type.members.contains(potential_subtype))
            }
            _ => Ok(false),
        }
    }

    pub(in crate::merger) fn merge_description<T>(
        &mut self,
        sources: &Sources<T>,
        dest: &T,
    ) -> Result<(), FederationError>
    where
        T: HasLocations + HasDescription + Display,
    {
        let descriptions: IndexMap<&str, usize> = sources
            .iter()
            .filter_map(|(idx, source)| {
                source
                    .as_ref()
                    .and_then(|s| s.description(self.subgraphs[*idx].schema()))
            })
            // PORT NOTE: JS was keeping empty descriptions but only using them if no other description was provided
            //  (i.e. we would pick any description over multiple empty descriptions)
            .filter(|d| !d.is_empty())
            .fold(Default::default(), |mut acc, desc| {
                *acc.entry(desc).or_default() += 1;
                acc
            });

        if !descriptions.is_empty() {
            if let Some((description, _)) = iter_into_single_item(descriptions.iter()) {
                dest.set_description(&mut self.merged, Some(Node::new_str(description)))?;
            } else {
                // find the description with the highest count
                if let Some((description, _)) =
                    first_max_by_key(descriptions.iter(), |(_, count)| *count)
                {
                    dest.set_description(&mut self.merged, Some(Node::new_str(description)))?;
                }
                // TODO: Currently showing full descriptions in the hint
                // messages, which is probably fine in some cases. However this
                // might get less helpful if the description appears to differ
                // by a very small amount (a space, a single character typo) and
                // even more so the bigger the description is, and we could
                // improve the experience here. For instance, we could print the
                // supergraph description but then show other descriptions as
                // diffs from that (using, say,
                // https://www.npmjs.com/package/diff). And we could even switch
                // between diff/non-diff modes based on the levenshtein
                // distances between the description we found. That said, we
                // should decide if we want to bother here: maybe we can leave
                // it to studio so handle a better experience (as it can more UX
                // wise).
                let name = if T::is_schema_definition() {
                    "The schema definition".to_string()
                } else {
                    format!("Element \"{dest}\"")
                };
                self.error_reporter.report_mismatch_hint(
                    HintCode::InconsistentDescription,
                    format!("{name} has inconsistent descriptions across subgraphs. "),
                    dest,
                    sources,
                    &self.subgraphs,
                    |elem| elem.description(&self.merged).map(|desc| desc.to_string()),
                    |elem, idx| {
                        elem.description(self.subgraphs[idx].schema())
                            .map(|desc| desc.to_string())
                    },
                    |desc, subgraphs| {
                        format!(
                            "The supergraph will use description (from {}):\n{}",
                            subgraphs.unwrap_or_else(|| "undefined".to_string()),
                            Self::description_string(desc, "  ")
                        )
                    },
                    |desc, subgraphs| {
                        format!(
                            "\nIn {}, the description is:\n{}",
                            subgraphs,
                            Self::description_string(desc, "  ")
                        )
                    },
                    false,
                    true,
                );
            }
        }
        Ok(())
    }

    pub(in crate::merger) fn description_string(to_indent: &str, indentation: &str) -> String {
        format!(
            "{indentation}\"\"\"\n{indentation}{}\n{indentation}\"\"\"",
            to_indent.replace('\n', &format!("\n{indentation}"))
        )
    }

    /// This method gets called at various points during the merge to allow subgraph directive
    /// applications to be reflected (unapplied) in the supergraph, using the
    /// @join__directive(graphs, name, args) directive.
    pub(in crate::merger) fn add_join_directive_directives<T>(
        &mut self,
        sources: &Sources<T>,
        dest: &T,
    ) -> Result<(), FederationError>
    where
        // If we implemented a `HasDirectives` trait for this bound, we could call that instead
        // of cloning and converting to `DirectiveTargetPosition`.
        T: Clone + TryInto<DirectiveTargetPosition>,
        FederationError: From<<T as TryInto<DirectiveTargetPosition>>::Error>,
    {
        // Joins are grouped by directive name and arguments. So, a directive with the same
        // arguments in multiple subgraphs is merged with a single `@join__directive` that
        // specifies both graphs. If two applications have different arguments, each application
        // gets its own `@join__directive` specifying the different arugments per graph.
        let mut joins_by_directive_name: IndexMap<
            Name,
            IndexMap<Vec<Node<Argument>>, IndexSet<Name>>,
        > = IndexMap::default();
        // JS PORT NOTE: This was a Set in JS. We are using Vec instead of IndexSet as Hash trait is not dyn compatible
        let mut links_to_persist: Vec<&dyn SpecDefinition> = Default::default();

        for (idx, source) in sources.iter() {
            let Some(source) = source else {
                continue;
            };
            let graph = self.join_spec_name(*idx)?;
            let schema = self.subgraphs[*idx].schema();
            let Some(link_import_identity_url_map) = schema.metadata() else {
                continue;
            };

            let source: DirectiveTargetPosition = source.clone().try_into()?;
            for directive in source.get_all_applied_directives(schema).iter() {
                let source_link =
                    link_import_identity_url_map.source_link_of_directive(&directive.name);
                // `directive_name_for_join_directive`: The directive name to use in the extracted subgraph
                // schema. For Connectors (see `should_use_join_directive_for_url`), this is an import name (the
                // same name imported in the supergraph and the extracted subgraphs). For others, this is
                // the fully qualified directive name in the subgraph schema (re-assigned below).
                let directive_name_for_join_directive = if source_link.as_ref().is_some_and(|e| {
                    e.link.url.identity == Identity::link_identity() && e.name_in_spec.is_some()
                }) {
                    if let Ok(link) = link_import_identity_url_map
                        .link_spec_definition()
                        .link_from_directive(directive, schema.schema())
                        && self.should_use_join_directive_for_url(&link.url)
                    {
                        // Persist link when the spec uses @join__directive and the feature
                        // identity is one of the known join-directive feature definitions.
                        if let Some(definition) = SPEC_REGISTRY.get_definition(&link.url) {
                            links_to_persist.push(*definition);
                        }
                        Some(directive.name.clone())
                    } else {
                        None
                    }
                // See if directives from this feature URL should use the @join__directive.
                } else if source_link
                    .as_ref()
                    .is_some_and(|e| self.should_use_join_directive_for_url(&e.link.url))
                {
                    Some(directive.name.clone())
                // See if this directive is one of the directives that should use the @join__directive.
                } else if self
                    .directives_using_join_directive
                    .contains(&directive.name)
                {
                    if let Some(source_link) = source_link
                        && let Some(name_in_spec) = &source_link.name_in_spec
                    {
                        // Compute the fully qualified directive name in the subgraph schema without using
                        // `import`, so it can be referenced in the extracted subgraph schema via
                        // `@join__directive`.
                        Some(Link::directive_name_in_schema_for_core_arguments(
                            &source_link.link.url,
                            // For Apollo specs, their names are valid GraphQL, so this is fine.
                            &Name::new_unchecked(&source_link.link.url.identity.name),
                            &[],
                            name_in_spec,
                        ))
                    } else {
                        Some(directive.name.clone())
                    }
                } else {
                    None
                };

                if let Some(directive_name_for_join_directive) = directive_name_for_join_directive {
                    let existing_joins = joins_by_directive_name
                        .entry(directive_name_for_join_directive)
                        .or_default();
                    let existing_graphs_with_these_arguments = existing_joins
                        .entry(directive.arguments.clone())
                        .or_default();
                    existing_graphs_with_these_arguments.insert(graph.clone());
                }
            }
        }

        let Some(link_directive_name) = self
            .link_spec_definition
            .directive_name_in_schema(&self.merged, &LINK_DIRECTIVE_NAME_IN_SPEC)
        else {
            bail!(
                "Link directive must exist in the supergraph schema in order to apply join directives"
            );
        };

        // When adding links to the supergraph schema, we have to pick a single version (see
        // `Merger::validate_and_maybe_add_specs` for spec selection). For pre-1.0 specs, like the
        // join spec, we generally take the latest known version because they are not necessarily
        // compatible from version to version. This means upgrading composition version will likely
        // change the output supergraph schema. Here, when we encounter a link directive, we
        // preserve the version the subgraph used in a `@join__directive` so the query planner can
        // extract the subgraph schemas with correct links.
        let latest_or_highest_link_by_identity: IndexMap<Identity, &dyn SpecDefinition> =
            links_to_persist
                .iter()
                .fold(IndexMap::default(), |mut acc, spec_definition| {
                    // auto upgrade connectors spec to latest non_preview
                    //
                    // PORT NOTE: JavaScript logic auto upgrade logic was generic allowing any spec to be auto upgraded,
                    //   keeping it simple for now as auto-upgrade logic is connectors only
                    let latest_spec: &dyn SpecDefinition = if *spec_definition.identity()
                        == Identity::connect_identity()
                        && CONNECT_VERSIONS.latest_non_preview().version()
                            > spec_definition.version()
                    {
                        CONNECT_VERSIONS.latest_non_preview()
                    } else {
                        *spec_definition
                    };

                    acc.entry(latest_spec.identity().clone())
                        .and_modify(|existing| {
                            if existing.version() < latest_spec.version() {
                                *existing = latest_spec
                            }
                        })
                        .or_insert(latest_spec);
                    acc
                });

        let dest: DirectiveTargetPosition = dest.clone().try_into()?;
        for spec in latest_or_highest_link_by_identity.into_values() {
            // we need to manually apply `@link` for the target spec
            // we cannot use `apply_feature_to_schema` as @connect spec defines subgraph specification
            // we use the same link import in the supergraph but we don't bring in any of the types
            let mut arguments = vec![];
            arguments.push(Node::new(Argument {
                name: name!("url"),
                value: Node::new(Value::String(spec.to_string())),
            }));
            if let Some(purpose) = spec.purpose() {
                arguments.push(Node::new(Argument {
                    name: name!("for"),
                    value: Node::new(Value::Enum(Name::new_unchecked(
                        purpose.to_string().as_str(),
                    ))),
                }));
            }
            dest.insert_directive(
                &mut self.merged,
                Directive {
                    name: link_directive_name.clone(),
                    arguments,
                },
            )?;
        }

        if self
            .join_spec_definition
            .directive_name_in_schema(&self.merged, &JOIN_DIRECTIVE_DIRECTIVE_NAME_IN_SPEC)
            .is_none()
        {
            // If we got here and have no definition for `@join__directive`, then we're probably
            // operating on a schema that uses join v0.3 or earlier. We don't want to break those
            // schemas, but we also can't insert the directives.
            return Ok(());
        };

        for (name, args_to_graphs_map) in joins_by_directive_name {
            for (args, graphs) in args_to_graphs_map {
                let join_directive = self.join_spec_definition.directive_directive(
                    &self.merged,
                    &name,
                    graphs,
                    args,
                )?;
                dest.insert_directive(&mut self.merged, join_directive)?;
            }
        }

        Ok(())
    }

    fn should_use_join_directive_for_url(&self, url: &Url) -> bool {
        self.join_directive_identities.contains(&url.identity)
    }

    /// Like Iterator::any, but for Sources<T> maps - checks if any source satisfies the predicate
    pub(in crate::merger) fn some_sources<T, F>(sources: &Sources<T>, mut predicate: F) -> bool
    where
        F: FnMut(&Option<T>, usize) -> bool,
    {
        sources.iter().any(|(idx, source)| predicate(source, *idx))
    }

    pub(crate) fn source_locations<T>(&self, sources: &Sources<Node<T>>) -> Vec<SubgraphLocation> {
        let mut result = Vec::new();
        for (subgraph_id, node) in sources {
            let Some(node) = node else {
                continue; // Skip if the node is None
            };
            let Some(subgraph) = self.subgraphs.get(*subgraph_id) else {
                // Skip if the subgraph is not found
                // Note: This is unexpected in production, but it happens in unit tests.
                continue;
            };
            let locations = subgraph
                .schema()
                .node_locations(node)
                .map(|loc| SubgraphLocation {
                    subgraph: subgraph.name.clone(),
                    range: loc,
                });
            result.extend(locations);
        }
        result
    }

    /// Remove redundant @join__field directives after the merge phase.
    /// A @join__field directive is considered redundant if:
    /// 1. The field has a @join__field for each graph in the schema
    /// 2. Each @join__field has only the `graph` argument (no other arguments like requires, provides, etc.)
    pub(crate) fn remove_redundant_join_fields(&mut self) -> Result<(), FederationError> {
        let Some(join_field_directive_name) = self
            .join_spec_definition
            .directive_name_in_schema(&self.merged, &JOIN_FIELD_DIRECTIVE_NAME_IN_SPEC)
        else {
            return Ok(());
        };

        let graph_enum = self
            .join_spec_definition
            .graph_enum_definition(&self.merged)?;
        let graph_enum_values: Vec<Name> = graph_enum.values.keys().cloned().collect();

        let referencers = self.merged.referencers();
        let field_positions = referencers.get_directive(&join_field_directive_name);
        let positions_to_process: Vec<DirectiveTargetPosition> = field_positions.iter().collect();

        for pos in positions_to_process {
            match &pos {
                DirectiveTargetPosition::ObjectField(field) => self
                    .remove_redundant_join_fields_from_position(
                        field,
                        &join_field_directive_name,
                        &graph_enum_values,
                    )?,
                DirectiveTargetPosition::InterfaceField(field) => self
                    .remove_redundant_join_fields_from_position(
                        field,
                        &join_field_directive_name,
                        &graph_enum_values,
                    )?,
                DirectiveTargetPosition::InputObjectField(field) => self
                    .remove_redundant_join_fields_from_position(
                        field,
                        &join_field_directive_name,
                        &graph_enum_values,
                    )?,
                _ => bail!("Found @join__field application at unexpected location: {pos}"),
            }
        }

        Ok(())
    }

    fn remove_redundant_join_fields_from_position<T>(
        &mut self,
        field_pos: &T,
        join_field_directive_name: &Name,
        graph_enum_values: &[Name],
    ) -> Result<(), FederationError>
    where
        T: HasMutableDirectives,
    {
        let directives = field_pos.directives_mut(self.merged.schema_mut())?;

        let mut join_field_graph_values: HashSet<Name> = HashSet::new();
        let mut has_non_graph_argument = false;

        for join_field_directive in directives.get_all(join_field_directive_name) {
            if let Some(Value::Enum(graph_name)) = join_field_directive
                .specified_argument_by_name(&JOIN_GRAPH_ARGUMENT_NAME)
                .map(|v| v.as_ref())
            {
                join_field_graph_values.insert(graph_name.clone());
            }
            if join_field_directive
                .arguments
                .iter()
                .any(|arg| arg.name != JOIN_GRAPH_ARGUMENT_NAME)
            {
                has_non_graph_argument = true;
            }
        }

        if !has_non_graph_argument
            && graph_enum_values
                .iter()
                .all(|g| join_field_graph_values.contains(g))
        {
            directives.retain(|d| &d.name != join_field_directive_name);
        }

        Ok(())
    }

    /// Enforces the 2025 spec rule that an implementing field may only be deprecated when every
    /// interface field it implements is deprecated. Each subgraph can satisfy the rule on its own
    /// while the merged schema does not, for example when the interface field is declared in a
    /// different subgraph.
    fn remove_invalid_implementation_deprecations(&mut self) {
        let stripped =
            fed3_upgrader::strip_invalid_implementation_deprecations(self.merged.schema_mut());
        for stripped in stripped {
            let locations = self.deprecated_locations(&stripped.type_name, &stripped.field_name);
            self.error_reporter.add_hint(stripped.into_hint(locations));
        }
    }

    /// Where `type_name.field_name` is deprecated in a subgraph schema.
    fn deprecated_locations(&self, type_name: &Name, field_name: &Name) -> Vec<SubgraphLocation> {
        self.subgraphs
            .iter()
            .filter_map(|subgraph| {
                let schema = subgraph.schema().schema();
                let directive = schema
                    .type_field(type_name, field_name)
                    .ok()?
                    .directives
                    .get("deprecated")?;
                Some(SubgraphLocation {
                    subgraph: subgraph.name.clone(),
                    range: directive.line_column_range(&schema.sources)?,
                })
            })
            .collect()
    }
}

/// Map over sources, applying a function to each element
/// TODO: Consider moving this into a trait or Sources
pub(in crate::merger) fn map_sources<T, U, F>(sources: &Sources<T>, f: F) -> Sources<U>
where
    F: Fn(&Option<T>) -> Option<U>,
{
    sources
        .iter()
        .map(|(idx, source)| (*idx, f(source)))
        .collect()
}

pub(in crate::merger) fn map_sources_with_index<T, U, F>(
    sources: Sources<T>,
    mut f: F,
) -> Sources<U>
where
    F: FnMut(usize, Option<T>) -> Option<U>,
{
    let mut mapped_sources: Sources<U> =
        IndexMap::with_capacity_and_hasher(sources.len(), Default::default());
    for (idx, source) in sources.into_iter() {
        mapped_sources.insert(idx, f(idx, source));
    }
    mapped_sources
}
