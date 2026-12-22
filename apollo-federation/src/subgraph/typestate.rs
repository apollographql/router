use std::collections::HashSet;
use std::sync::Arc;

use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::Schema;
use apollo_compiler::ast;
use apollo_compiler::ast::OperationType;
use apollo_compiler::ast::Value;
use apollo_compiler::collections::IndexMap;
use apollo_compiler::collections::IndexSet;
use apollo_compiler::parser::LineColumn;
use apollo_compiler::schema::Directive;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::schema::Type;
use tracing::trace;

use crate::LinkSpecDefinition;
use crate::ValidFederationSchema;
use crate::bail;
use crate::compat::coerce_and_validate_schema_values;
use crate::composite_schemas::internal::NormalizedSourceSchema;
use crate::composition::CompositionFailure;
use crate::connectors::blueprint::ConnectorsBlueprint;
use crate::connectors::spec::upgrade_connect_link_if_needed;
use crate::ensure;
use crate::error::FederationError;
use crate::error::Locations;
use crate::error::MultipleFederationErrors;
use crate::error::SingleFederationError;
use crate::error::SubgraphLocation;
use crate::internal_error;
use crate::link::federation_spec_definition::FEDERATION_EXTENDS_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_EXTERNAL_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_FIELDS_ARGUMENT_NAME;
use crate::link::federation_spec_definition::FEDERATION_FIELDSET_TYPE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_FROM_CONTEXT_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_KEY_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_OVERRIDE_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_PROVIDES_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_REQUIRES_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FEDERATION_TAG_DIRECTIVE_NAME_IN_SPEC;
use crate::link::federation_spec_definition::FederationSpecDefinition;
use crate::link::inaccessible_spec_definition::INACCESSIBLE_DIRECTIVE_NAME_IN_SPEC;
use crate::link::link_spec_definition::LINK_DIRECTIVE_IMPORT_ARGUMENT_NAME;
use crate::link::link_spec_definition::LINK_DIRECTIVE_NAME_IN_SPEC;
use crate::link::link_spec_definition::LINK_DIRECTIVE_URL_ARGUMENT_NAME;
use crate::link::spec::Identity;
use crate::link::spec::Version;
use crate::link::spec_definition::SpecDefinition;
use crate::link::spec_registry::APOLLO_SPEC_DOMAIN;
use crate::query_graph::build_query_graph::FEDERATED_GRAPH_ROOT_SOURCE;
use crate::schema::FederationSchema;
use crate::schema::blueprint::FederationBlueprint;
use crate::schema::compute_subgraph_metadata;
use crate::schema::fed3_upgrader;
use crate::schema::position::ObjectFieldDefinitionPosition;
use crate::schema::position::ObjectOrInterfaceTypeDefinitionPosition;
use crate::schema::position::ObjectTypeDefinitionPosition;
use crate::schema::position::SchemaRootDefinitionKind;
use crate::schema::position::SchemaRootDefinitionPosition;
use crate::schema::position::TypeDefinitionPosition;
use crate::schema::subgraph_metadata::SubgraphMetadata;
use crate::schema::type_and_directive_specification::FieldSpecification;
use crate::schema::type_and_directive_specification::ResolvedArgumentSpecification;
use crate::schema::type_and_directive_specification::TypeAndDirectiveSpecification;
use crate::schema::type_and_directive_specification::UnionTypeSpecification;
use crate::schema::validators::access_control::coerce_access_control_arguments;
use crate::subgraph::SingleSubgraphError;
use crate::subgraph::SubgraphError;
use crate::supergraph::ANY_TYPE_SPEC;
use crate::supergraph::CompositionHint;
use crate::supergraph::EMPTY_QUERY_TYPE_SPEC;
use crate::supergraph::FEDERATION_ANY_TYPE_NAME;
use crate::supergraph::FEDERATION_ENTITIES_FIELD_NAME;
use crate::supergraph::FEDERATION_ENTITY_TYPE_NAME;
use crate::supergraph::FEDERATION_REPRESENTATIONS_ARGUMENTS_NAME;
use crate::supergraph::FEDERATION_SERVICE_FIELD_NAME;
use crate::supergraph::GRAPHQL_MUTATION_TYPE_NAME;
use crate::supergraph::GRAPHQL_QUERY_TYPE_NAME;
use crate::supergraph::GRAPHQL_SUBSCRIPTION_TYPE_NAME;
use crate::supergraph::SERVICE_TYPE_SPEC;

#[derive(Clone, Debug)]
pub struct Initial {
    schema: Schema,
    orphan_extension_types: HashSet<Name>,
}

#[derive(Clone, Debug)]
pub struct Expanded {
    schema: FederationSchema,
    orphan_extension_types: HashSet<Name>,
    metadata: SubgraphMetadata,
}

#[derive(Clone, Debug)]
pub struct Upgraded {
    schema: FederationSchema,
    orphan_extension_types: HashSet<Name>,
    metadata: SubgraphMetadata,
}

#[derive(Clone, Debug)]
pub struct Validated {
    schema: ValidFederationSchema,
    orphan_extension_types: HashSet<Name>,
    metadata: SubgraphMetadata,
    /// Warnings raised while validating this subgraph.
    ///
    /// Only warnings live here: errors abort the transition into this state, and are carried by the
    /// [`CompositionFailure`] instead. Connectors validation and the coercion of access control
    /// arguments are the producers today.
    hints: Vec<CompositionHint>,
    /// For a subgraph applying the GraphQL Federation directives, once
    /// [`Subgraph::normalize_source_schema`] ran: what it removed from `schema`.
    source_schema: Option<Arc<NormalizedSourceSchema>>,
}

impl Expanded {
    pub(crate) fn orphan_extension_types(&self) -> &HashSet<Name> {
        &self.orphan_extension_types
    }
}

impl Upgraded {
    pub(crate) fn federation_schema_mut(&mut self) -> &mut FederationSchema {
        &mut self.schema
    }

    pub(crate) fn update_orphan_extension_types(&mut self, orphan_extension_types: HashSet<Name>) {
        self.orphan_extension_types = orphan_extension_types;
    }
}

pub(crate) trait HasMetadata {
    fn metadata(&self) -> &SubgraphMetadata;
    fn schema(&self) -> &FederationSchema;
}

impl HasMetadata for Expanded {
    fn metadata(&self) -> &SubgraphMetadata {
        &self.metadata
    }

    fn schema(&self) -> &FederationSchema {
        &self.schema
    }
}

impl HasMetadata for Upgraded {
    fn metadata(&self) -> &SubgraphMetadata {
        &self.metadata
    }

    fn schema(&self) -> &FederationSchema {
        &self.schema
    }
}

impl HasMetadata for Validated {
    fn metadata(&self) -> &SubgraphMetadata {
        &self.metadata
    }

    fn schema(&self) -> &FederationSchema {
        &self.schema
    }
}

/// A subgraph represents a schema and its associated metadata. Subgraphs are updated through the
/// composition pipeline, such as when links are expanded or when fed 1 subgraphs are upgraded to fed 2.
/// We aim to encode these state transitions using the [typestate pattern](https://cliffle.com/blog/rust-typestate).
///
/// ```text
///                   (upgrade/
///      (expand)     normalize)   (validate)
/// Initial ──► Expanded ──► Upgraded ──► Validated
///                │       ▲          │     ▲
///                │       └──────────┘     │
///                │        (normalize)     │
///                └────────────────────────┘
///       (no-op transition if not upgraded nor normalized)
///  ```
///
/// Subgraph states and their invariants:
/// - `Initial`: The initial state, containing original schema. This provides no guarantees about the schema,
///   other than that it can be parsed.
/// - `Expanded`: The schema's links have been expanded to include missing directive definitions and subgraph
///   metadata has been computed. The schema may be fed1 or fed2, and is *not* yet validated —
///   expansion is a transformation, and every validation happens on the way to `Validated`.
///   - Transformations that must precede *every* validation are applied in place while here, rather
///     than on a transition out of the state: see [`Subgraph::<Expanded>::apply_fed3_upgrade`].
/// - `Upgraded`: The schema has been upgraded to Federation v2 format or root type normalized.
///   Like `Expanded`, it is not yet validated.
///   - Fed v1 input schemas are always upgraded to fed v2 and may be root type normalized.
///   - Fed v2 input schemas may only be root type normalized.
///   - Fed v2 schemas that do not need root type normalization skip this state.
/// - `Validated`: The schema has been validated according to Federation rules. Iterators over directives are
///   infallible at this stage.
///
/// Both states before `Validated` hold a plain [`FederationSchema`]; only `Validated` carries the
/// [`ValidFederationSchema`] the rest of composition needs, and GraphQL validation runs exactly once,
/// on the transition into it.
#[derive(Clone, Debug)]
pub struct Subgraph<S> {
    pub name: String,
    pub url: String,
    pub state: S,
}

fn check_subgraph_name(name: &str) -> Result<(), SubgraphError> {
    // We use this name as the "source" of root nodes in our federated query graph.
    if name == FEDERATED_GRAPH_ROOT_SOURCE {
        Err(SubgraphError::new_without_locations(
            name.to_string(),
            SingleFederationError::InvalidSubgraphName {
                message: format!("Invalid name {name} for a subgraph: this name is reserved"),
            },
        ))
    } else {
        Ok(())
    }
}

impl Subgraph<Initial> {
    pub fn new(
        name: &str,
        url: &str,
        schema: Schema,
        orphan_extension_types: HashSet<Name>,
    ) -> Result<Subgraph<Initial>, SubgraphError> {
        check_subgraph_name(name)?;
        Ok(Subgraph {
            name: name.to_string(),
            url: url.to_string(),
            state: Initial {
                schema,
                orphan_extension_types,
            },
        })
    }

    pub fn parse(
        name: &str,
        url: &str,
        schema_str: &str,
    ) -> Result<Subgraph<Initial>, SubgraphError> {
        let schema_builder = Schema::builder()
            .adopt_orphan_extensions()
            .ignore_builtin_redefinitions()
            .parse(schema_str, name);
        let orphan_extension_types = schema_builder
            .iter_orphan_extension_types()
            .cloned()
            .collect();
        let mut schema = schema_builder
            .build()
            .map_err(|e| SubgraphError::from_diagnostic_list(name, e.errors))?;

        // Simulate graphql-js behavior accepting duplicate argument definitions.
        parser_backward_compatibility::remove_duplicate_arguments(&mut schema);

        // NOTE: We try to coerce and validate here, but because the schema may be missing some
        // definitions for types/directives, validation won't necessarily succeed, and coercion may
        // skip some string-to-enum-value coercions (because the enum type is missing). The JS logic
        // avoids this issue because the representation itself doesn't distinguish between enum
        // values and strings, but it's unavoidable in Rust here because we try to instead keep the
        // distinction in the representation and autocorrect when we determine from the type there's
        // a distinction (meaning the type has to be available). You could technically try to make
        // any code until the schema is expanded be able to accept both enum values and strings
        // interchangeably, but this is too much work for a backward compatibility edge case, and
        // at some point we're going to remove this anyway. So ultimately, we may error if e.g. the
        // user had strings for enums in their @link without a definition, though this is a backward
        // incompatibility with JS logic that we're willing to accept. Also, keep in mind link
        // expansion will do this coerce-and-validate again after the schema is expanded.
        let _ = coerce_and_validate_schema_values(&mut schema);

        Self::new(name, url, schema, orphan_extension_types)
    }

    /// Given a schema that is assumed to _not_ be a fed2 schema (it does not have a `@link` to the federation spec),
    /// converts the schema to a fed2 schema by adding `@link` to federation v2.16, the last 2.x
    /// version.
    ///
    /// - It is assumed to have no `@link` to the federation spec.
    /// - Returns an equivalent subgraph with a `@link` added to federation v2.16.
    /// - Based on the `include_all_imports` param, we either import ALL directive definitions OR just up to fed v2.4
    /// - This is mainly for testing and not optimized.
    ///
    /// Use [`Self::into_fed3_test_subgraph`] to link federation v3.
    // PORT_NOTE: Corresponds to `asFed2SubgraphDocument` function in JS, but simplified.
    pub fn into_fed2_test_subgraph(self, include_all_imports: bool) -> Result<Self, SubgraphError> {
        let federation_spec = FederationSpecDefinition::for_version(&Version {
            major: 2,
            minor: 16,
        })
        .expect("federation v2.16 is a known version");
        self.into_test_subgraph(federation_spec, include_all_imports)
    }

    /// Same as [`Self::into_fed2_test_subgraph`], but adds a `@link` to the latest federation spec
    /// (v3.x), so v3-only directives are imported too when `include_all_imports` is set.
    pub fn into_fed3_test_subgraph(self, include_all_imports: bool) -> Result<Self, SubgraphError> {
        self.into_test_subgraph(FederationSpecDefinition::latest(), include_all_imports)
    }

    fn into_test_subgraph(
        self,
        federation_spec: &FederationSpecDefinition,
        include_all_imports: bool,
    ) -> Result<Self, SubgraphError> {
        let mut schema = self.state.schema;
        // we cannot use FederationSpecDefinition::add_elements_to_schema as we don't have FederationSchema yet
        let imports: Vec<Node<Value>> = if include_all_imports {
            federation_spec
                .directive_specs()
                .iter()
                .map(|d| format!("@{}", d.name()).into())
                .collect()
        } else {
            FederationSpecDefinition::auto_expanded_federation_spec()
                .directive_specs()
                .iter()
                .map(|d| format!("@{}", d.name()).into())
                .collect()
        };

        schema
            .schema_definition
            .make_mut()
            .directives
            .push(Node::new(Directive {
                name: Identity::LINK_NAME,
                arguments: vec![
                    Node::new(ast::Argument {
                        name: LINK_DIRECTIVE_URL_ARGUMENT_NAME,
                        value: federation_spec.url().to_string().into(),
                    }),
                    Node::new(ast::Argument {
                        name: LINK_DIRECTIVE_IMPORT_ARGUMENT_NAME,
                        value: Node::new(Value::List(imports)),
                    }),
                ],
            }));

        Self::new(
            &self.name,
            &self.url,
            schema,
            self.state.orphan_extension_types,
        )
    }

    pub fn assume_expanded(self) -> Result<Subgraph<Expanded>, SubgraphError> {
        let mut schema = FederationSchema::new(self.state.schema)
            .map_err(|e| SubgraphError::new_without_locations(self.name.clone(), e))?;
        // `Expanded` carries subgraph metadata, which `FederationSchema::new` does not populate.
        FederationBlueprint::on_constructed(&mut schema)
            .map_err(|e| SubgraphError::new_without_locations(self.name.clone(), e))?;
        let orphan_extension_types = self.state.orphan_extension_types;
        let metadata = schema
            .subgraph_metadata()
            .ok_or(internal_error!(
                "Unable to detect federation version used in subgraph '{}'",
                self.name
            ))
            .map_err(|e| SubgraphError::new_without_locations(self.name.clone(), e))?
            .clone();

        Ok(Subgraph {
            name: self.name,
            url: self.url,
            state: Expanded {
                schema,
                orphan_extension_types,
                metadata,
            },
        })
    }

    /// Expands the schema with all imported federation and spec definitions.
    ///
    /// This is a pure transformation: it injects missing definitions, collects link metadata and
    /// computes subgraph metadata, but runs no validations. Everything is validated on the way to
    /// [`Validated`] — see [`Subgraph::<Expanded>::validate`].
    // PORT_NOTE: The JS `buildSubgraph()` validates as part of expanding. We keep the two separate
    // so that validations which need the expanded schema, but should report before GraphQL errors,
    // have somewhere to run.
    pub fn expand_links(self) -> Result<Subgraph<Expanded>, SubgraphError> {
        trace!("expand_links: expand subgraph `{}`", self.name);
        let subgraph_name = self.name.clone();
        self.expand_links_internal()
            .map_err(|e| SubgraphError::new_without_locations(subgraph_name, e))
    }

    fn expand_links_internal(self) -> Result<Subgraph<Expanded>, FederationError> {
        let mut schema = self.state.schema;
        // A GraphQL Federation source schema carries no `@link`; stamp the implicit federation
        // link before expansion, or it would be expanded as a Fed 1 schema.
        if crate::composite_schemas::detection::is_composite_source_schema(&schema) {
            crate::composite_schemas::detection::stamp_federation_link(&mut schema);
        }
        let schema = expand_schema(schema)?;
        let orphan_extension_types = self.state.orphan_extension_types;
        let Some(metadata) = schema.subgraph_metadata().cloned() else {
            bail!(
                "Unable to detect federation version used in subgraph '{}'",
                self.name
            )
        };

        Ok(Subgraph {
            name: self.name,
            url: self.url,
            state: Expanded {
                schema,
                orphan_extension_types,
                metadata,
            },
        })
    }
}

mod parser_backward_compatibility {
    use apollo_compiler::Schema;
    use apollo_compiler::collections::IndexMap;
    use apollo_compiler::schema::ExtendedType;

    use super::*;

    /// Remove duplicate argument definitions in the schema
    /// * If same argument is defined multiple times, keep the last one.
    /// * Note: This was the legacy graphql-js behavior before 2025 GraphQL spec revision
    ///   invalidated duplicate arguments.
    pub(super) fn remove_duplicate_arguments(schema: &mut Schema) {
        for (_, type_def) in &mut schema.types {
            match type_def {
                ExtendedType::Object(obj) => {
                    let obj_mut = obj.make_mut();
                    remove_duplicate_arguments_in_fields(&mut obj_mut.fields);
                }
                ExtendedType::Interface(interface) => {
                    let interface_mut = interface.make_mut();
                    remove_duplicate_arguments_in_fields(&mut interface_mut.fields);
                }
                _ => {}
            }
        }
    }

    fn remove_duplicate_arguments_in_fields(
        fields: &mut IndexMap<Name, Node<ast::FieldDefinition>>,
    ) {
        for (_, field) in fields {
            let unique_arguments = deduped_arguments(field.arguments.iter().cloned());
            if unique_arguments.len() != field.arguments.len() {
                let field_mut = field.make_mut();
                field_mut.arguments = unique_arguments;
            }
        }
    }

    /// If same argument is defined multiple times, keep the last one.
    fn deduped_arguments(
        arguments: impl Iterator<Item = Node<ast::InputValueDefinition>>,
    ) -> Vec<Node<ast::InputValueDefinition>> {
        let mut last_defs = IndexMap::default();
        for arg in arguments {
            _ = last_defs.insert(arg.name.clone(), arg);
        }
        last_defs.into_values().collect()
    }
}

impl Subgraph<Expanded> {
    /// Transitions from Expanded to Upgraded.
    ///
    /// PORT NOTE: This logic was part of the SchemaUpgrader constructor.
    pub(crate) fn into_fed_2_subgraph(self) -> Result<Subgraph<Upgraded>, FederationError> {
        // Validate before upgrading. The upgrade injects the fed2 definitions, so afterwards we can
        // no longer tell that a fed2-only directive — `@override`, say — was undefined in the
        // author's fed1 schema. This is the fed1-rules pass; the fed2-rules pass happens on the way
        // to `Validated`.
        let (schema, hints) = validate_subgraph_schema(&self.name, self.state.schema)?;
        // The `Upgraded` state has nowhere to keep hints, and the fed2-rules pass can't raise these
        // again, since what they're about is rewritten by this pass. Nothing raises a hint for a
        // fed1 schema today: the hints are for the arguments of access control directives, which
        // are fed2-only. If that changes, the hints need carrying to `Validated` instead of this.
        if !hints.is_empty() {
            bail!(
                "Validating fed1 subgraph \"{}\" before its upgrade unexpectedly raised hints: {}",
                self.name,
                hints
                    .iter()
                    .map(|hint| hint.code())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let mut schema: FederationSchema = schema.into();
        let field_set_scalar_name =
            schema.federation_type_name_in_schema(FEDERATION_FIELDSET_TYPE_NAME_IN_SPEC)?;
        if let Some(field_set_scalar) = schema.try_get_type(&field_set_scalar_name) {
            // rename _FieldSet scalar to federation__FieldSet
            field_set_scalar.rename(
                &mut schema,
                Name::new_unchecked(
                    format!("federation__{FEDERATION_FIELDSET_TYPE_NAME_IN_SPEC}").as_str(),
                ),
            )?;
        }
        schema_as_fed2_subgraph(&mut schema, false)?;
        // recalculate subgraph metadata as we upgraded the graphs to fed v2
        let Some(metadata) = compute_subgraph_metadata(&schema)? else {
            bail!("Unable to detect federation version used in subgraph when recomputing metadata")
        };
        Ok(Subgraph {
            name: self.name,
            url: self.url,
            state: Upgraded {
                schema,
                metadata,
                orphan_extension_types: self.state.orphan_extension_types,
            },
        })
    }

    /// Returns true if the given type name is an orphan type extension in this subgraph.
    /// - Orphan type implies that there is one or more extensions for the type, but no base
    ///   definition.
    pub(crate) fn is_orphan_extension_type(&self, type_name: &Name) -> bool {
        self.state.orphan_extension_types.contains(type_name)
    }

    /// Upgrades the schema for compatibility with the GraphQL September 2025 spec,
    /// returning a hint for every transformation applied.
    ///
    /// Runs on `Expanded`, ahead of every validation: the constructs it rewrites are invalid under
    /// the 2025 spec, so a subgraph must not reach a validation before this has run.
    ///
    /// The hints are returned rather than stored in the subgraph state because every transition
    /// after this one is fallible, and their `?`s would drop hints carried along in the state. It is
    /// the caller's job to gather them somewhere that failure cannot discard — see
    /// [`crate::schema::schema_upgrader::upgrade_subgraphs_if_necessary`].
    pub fn apply_fed3_upgrade(&mut self) -> Vec<CompositionHint> {
        fed3_upgrader::apply_fed3_upgrade(self.state.schema.schema_mut(), &self.name)
    }

    /// Normalizes root types if necessary.
    pub fn normalize_root_types(self) -> Result<Self, SubgraphError> {
        let name = self.name.clone();
        self.normalize_root_types_inner()
            .map_err(|e| SubgraphError::new_without_locations(name, e))
    }

    fn normalize_root_types_inner(self) -> Result<Self, FederationError> {
        let mut operation_types_to_rename = IndexMap::default();
        for (op_type, op_name) in self
            .schema()
            .schema()
            .schema_definition
            .iter_root_operations()
        {
            let default_name = default_operation_name(&op_type);
            if **op_name != default_name {
                operation_types_to_rename.insert(Name::clone(op_name), default_name.clone());
                if self.schema().try_get_type(&default_name).is_some() {
                    return Err(SingleFederationError::root_already_used(
                        op_type,
                        default_name,
                        Name::clone(op_name),
                    )
                    .into());
                }
            }
        }
        if operation_types_to_rename.is_empty() {
            return Ok(self);
        }
        let Subgraph {
            name,
            url,
            state:
                Expanded {
                    schema,
                    orphan_extension_types,
                    metadata: _,
                },
        } = self;
        let mut schema = schema;
        for (current_name, new_name) in &operation_types_to_rename {
            schema
                .get_type(current_name)?
                .rename(&mut schema, new_name.clone())?;
        }
        // No re-validation here: `Expanded` is unvalidated by contract, and the single validation
        // on the way to `Validated` covers the renamed schema. The metadata does have to be
        // recomputed though — the copy from expansion still refers to the pre-rename type names.
        let Some(metadata) = compute_subgraph_metadata(&schema)? else {
            bail!(
                "Unable to detect federation version used in subgraph '{}'",
                name
            )
        };
        Ok(Subgraph {
            name,
            url,
            state: Expanded {
                schema,
                orphan_extension_types,
                metadata,
            },
        })
    }

    /// Transitions from Expanded to Upgraded by upgrading the subgraph's federation spec `@link` to
    /// the given federation version.
    pub(crate) fn into_federation_version(
        self,
        version: &Version,
    ) -> Result<Subgraph<Upgraded>, FederationError> {
        let mut subgraph = self.assume_upgraded();
        subgraph.upgrade_federation_version(version)?;
        Ok(subgraph)
    }

    /// Transitions from Expanded to Upgraded skipping the actual upgrade process.
    pub fn assume_upgraded(self) -> Subgraph<Upgraded> {
        Subgraph {
            name: self.name,
            url: self.url,
            state: Upgraded {
                schema: self.state.schema,
                metadata: self.state.metadata,
                orphan_extension_types: self.state.orphan_extension_types,
            },
        }
    }

    /// Validates the expanded schema: first the connectors (`@source`/`@connect`) directives, then
    /// GraphQL and Federation rules.
    ///
    /// Connectors validation runs on the expanded-but-not-yet-validated schema: expansion has put
    /// the connect and federation definitions in place, and GraphQL validation has not happened yet,
    /// so a subgraph that is both connector-invalid and GraphQL-invalid still reports its connector
    /// diagnostics. See `ConnectorsBlueprint::on_validation`.
    ///
    /// This is the only place GraphQL validation happens for a subgraph that needs no fed1 upgrade
    /// and no root type normalization; [`Subgraph::<Upgraded>::validate`] is its counterpart for
    /// those that do.
    pub fn validate(self) -> Result<Subgraph<Validated>, CompositionFailure> {
        tracing::debug!("Subgraph<Expanded>: validate `{}`", self.name);
        reject_supergraph_spec_links(&self.name, &self.state.schema)?;
        // Connectors first: it is defined against the expanded-but-unvalidated schema, and its
        // diagnostics are more actionable than the GraphQL ones for a subgraph author.
        let mut hints = ConnectorsBlueprint::on_validation(&self)?;
        let (schema, validation_hints) = validate_subgraph_schema(&self.name, self.state.schema)
            .map_err(|err| SubgraphError::new_without_locations(self.name.clone(), err))?;
        hints.extend(
            crate::composite_schemas::validation::validate_source_schema(&schema)
                .map_err(|err| SubgraphError::new_without_locations(self.name.clone(), err))?,
        );
        hints.extend(validation_hints);

        Ok(Subgraph {
            name: self.name,
            url: self.url,
            state: Validated {
                schema,
                orphan_extension_types: self.state.orphan_extension_types,
                metadata: self.state.metadata,
                hints,
                source_schema: None,
            },
        })
    }
}

/// Subgraphs may only link the federation, link and connect specs. Other Apollo specs are
/// supergraph specs, and their directives are imported through the federation spec instead.
/// Linking them directly skips the handling those imports get, such as access control
/// propagation and federation version gating.
fn reject_supergraph_spec_links(
    subgraph_name: &str,
    schema: &FederationSchema,
) -> Result<(), SubgraphError> {
    let Some(links) = schema.metadata() else {
        return Ok(());
    };
    let allowed = [
        Identity::link_identity(),
        Identity::federation_identity(),
        Identity::connect_identity(),
    ];
    let errors: Vec<_> = links
        .all_links()
        .filter(|link| {
            link.url.identity.domain == APOLLO_SPEC_DOMAIN && !allowed.contains(&link.url.identity)
        })
        .map(|link| SingleSubgraphError {
            error: SingleFederationError::SupergraphSpecLinkedInSubgraph {
                message: format!(
                    "The \"{}\" spec cannot be linked in a subgraph. Subgraphs should only link \
                     the federation, link and connect specs, and import supported directives \
                     through the federation spec.",
                    link.url
                ),
            },
            locations: link.line_column_range.clone().into_iter().collect(),
        })
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(SubgraphError {
            subgraph: subgraph_name.to_owned(),
            errors,
        })
    }
}

/// Validates a subgraph's schema, returning it with the hints that raised.
///
/// The arguments of access control directives are coerced into lists of lists as part of this, and
/// the hints are for the values that weren't written that way. That's done before GraphQL
/// validation (which rejects what coercion couldn't handle) because the schema can't be mutated
/// after it, and before the federation validations because they expect the coerced values.
///
/// Shared by Subgraph<Expanded> and Subgraph<Upgraded>
fn validate_subgraph_schema(
    subgraph_name: &str,
    schema: FederationSchema,
) -> Result<(ValidFederationSchema, Vec<CompositionHint>), FederationError> {
    validate_subgraph_schema_ignoring(subgraph_name, schema, |_| false)
}

/// [`validate_subgraph_schema`], except for the federation validation errors `ignored` matches.
fn validate_subgraph_schema_ignoring(
    subgraph_name: &str,
    mut schema: FederationSchema,
    ignored: impl Fn(&SingleFederationError) -> bool,
) -> Result<(ValidFederationSchema, Vec<CompositionHint>), FederationError> {
    let hints = coerce_access_control_arguments(subgraph_name, &mut schema)?;
    let schema = schema.validate_or_return_self().map_err(|(schema, err)| {
        // Specialize GraphQL validation errors.
        let iter = err.into_errors().into_iter().map(|err| match err {
            SingleFederationError::InvalidGraphQL { message } => {
                FederationBlueprint::on_invalid_graphql_error(&schema, message)
            }
            _ => err,
        });
        MultipleFederationErrors::from_iter(iter)
    })?;

    if let Err(error) = FederationBlueprint::on_validation(&schema) {
        let errors: Vec<SingleFederationError> = error
            .into_errors()
            .into_iter()
            .filter(|error| !ignored(error))
            .collect();
        if !errors.is_empty() {
            return Err(MultipleFederationErrors::from_iter(errors).into());
        }
    }
    Ok((schema, hints))
}

/// Validates a schema from which `@internal` elements were removed. The diagnostics keep their
/// source locations, which `validate_subgraph_schema` reduces to message text. A failure here
/// means source-schema validation accepted a schema whose removal is invalid, so the location
/// points the author at the declaration involved.
fn validate_without_internal_elements(
    subgraph_name: &str,
    schema: Schema,
) -> Result<Schema, SubgraphError> {
    schema
        .validate()
        .map(|valid| valid.into_inner())
        .map_err(|invalid| SubgraphError::from_diagnostic_list(subgraph_name, invalid.errors))
}

/// Shared by Subgraph<Expanded> and Subgraph<Upgraded>
fn normalize_root_types_in_subgraph_schema(
    schema: &mut FederationSchema,
    metadata: &mut SubgraphMetadata,
) -> Result<bool, FederationError> {
    let mut operation_types_to_rename = IndexMap::default();
    for (op_type, op_name) in schema.schema().schema_definition.iter_root_operations() {
        let default_name = default_operation_name(&op_type);
        if **op_name != default_name {
            operation_types_to_rename.insert(Name::clone(op_name), default_name.clone());
            if schema.try_get_type(&default_name).is_some() {
                return Err(SingleFederationError::root_already_used(
                    op_type,
                    default_name,
                    Name::clone(op_name),
                )
                .into());
            }
        }
    }
    let changed = !operation_types_to_rename.is_empty();
    for (current_name, new_name) in &operation_types_to_rename {
        schema
            .get_type(current_name)?
            .rename(schema, new_name.clone())?;
        // Update metadata to reflect the type rename
        metadata.update_type_references(current_name, new_name);
    }
    Ok(changed)
}

impl Subgraph<Upgraded> {
    pub fn validate(self) -> Result<Subgraph<Validated>, CompositionFailure> {
        tracing::debug!("Subgraph<Upgraded>: validate `{}`", self.name);
        reject_supergraph_spec_links(&self.name, &self.state.schema)?;
        // See the note in `Subgraph::<Expanded>::validate`. A connectors subgraph is necessarily
        // fed2, so it only reaches this state when it is upgraded to fed3; running here keeps the
        // two paths into `Validated` equivalent.
        let mut hints = ConnectorsBlueprint::on_validation(&self)?;
        let (schema, validation_hints) = validate_subgraph_schema(&self.name, self.state.schema)
            .map_err(|err| SubgraphError::new_without_locations(self.name.clone(), err))?;
        hints.extend(
            crate::composite_schemas::validation::validate_source_schema(&schema)
                .map_err(|err| SubgraphError::new_without_locations(self.name.clone(), err))?,
        );
        hints.extend(validation_hints);
        let Some(metadata) = schema.subgraph_metadata().cloned() else {
            return Err(SubgraphError::new_without_locations(
                self.name.clone(),
                internal_error!(
                    "Unable to detect federation version used in subgraph '{}'",
                    self.name
                ),
            )
            .into());
        };

        Ok(Subgraph {
            name: self.name,
            url: self.url,
            state: Validated {
                schema,
                orphan_extension_types: self.state.orphan_extension_types,
                metadata,
                hints,
                source_schema: None,
            },
        })
    }

    /// Upgrades the subgraph's federation spec `@link` to the given federation version.
    pub(crate) fn upgrade_federation_version(
        &mut self,
        version: &Version,
    ) -> Result<(), FederationError> {
        self.state.metadata = upgrade_federation_version(&mut self.state.schema, version)?;
        Ok(())
    }

    pub fn normalize_root_types(&mut self) -> Result<(), SubgraphError> {
        normalize_root_types_in_subgraph_schema(&mut self.state.schema, &mut self.state.metadata)
            .map_err(|e| SubgraphError::new_without_locations(self.name.clone(), e))?;
        Ok(())
    }
}

fn upgrade_federation_version(
    schema: &mut FederationSchema,
    version: &Version,
) -> Result<SubgraphMetadata, FederationError> {
    schema.upgrade_federation_link(version)?;
    schema
        .subgraph_metadata()
        .cloned()
        .ok_or_else(|| internal_error!("Unable to detect federation version used in subgraph"))
}

fn default_operation_name(op_type: &OperationType) -> Name {
    match op_type {
        OperationType::Query => GRAPHQL_QUERY_TYPE_NAME,
        OperationType::Mutation => GRAPHQL_MUTATION_TYPE_NAME,
        OperationType::Subscription => GRAPHQL_SUBSCRIPTION_TYPE_NAME,
    }
}

impl Subgraph<Validated> {
    /// Warnings raised while validating this subgraph, to be reported as composition hints.
    pub fn hints(&self) -> &[CompositionHint] {
        &self.state.hints
    }

    /// Adds hints raised on this subgraph before it was validated, keeping them ahead of the ones
    /// validation raised so that hints stay in the order they were produced.
    pub(crate) fn prepend_hints(&mut self, mut hints: Vec<CompositionHint>) {
        if hints.is_empty() {
            return;
        }
        hints.append(&mut self.state.hints);
        self.state.hints = hints;
    }

    pub fn validated_schema(&self) -> &ValidFederationSchema {
        &self.state.schema
    }

    /// The GraphQL Federation directive names and removed elements of a normalized source schema.
    pub(crate) fn source_schema(&self) -> Option<&NormalizedSourceSchema> {
        self.state.source_schema.as_deref()
    }

    /// Returns true if the given type name is an orphan type extension in this subgraph.
    /// - Orphan type implies that there is one or more extensions for the type, but no base
    ///   definition.
    pub(crate) fn is_orphan_extension_type(&self, type_name: &Name) -> bool {
        self.state.orphan_extension_types.contains(type_name)
    }

    pub fn take_hints(&mut self) -> Vec<CompositionHint> {
        std::mem::take(&mut self.state.hints)
    }

    /// Rewrite a subgraph applying the GraphQL Federation directives into the shape the merger
    /// expects: derive `@key` resolvability from lookups (see
    /// [`crate::composite_schemas::normalize`]), then remove `@internal` elements and `@require`
    /// arguments, which are not merged (see [`crate::composite_schemas::internal`]). Unchanged
    /// when the subgraph applies no GraphQL Federation directive. Lookups at the `overridden`
    /// coordinates, which another subgraph takes without a label, recall no keys.
    pub(crate) fn normalize_source_schema(
        mut self,
        overridden: Option<&IndexSet<String>>,
    ) -> Result<Self, SubgraphError> {
        let metadata = &self.state.metadata;
        if !metadata.uses_composite_directives() || self.state.source_schema.is_some() {
            return Ok(self);
        }
        let Some(names) = crate::composite_schemas::CompositeNames::new(
            &self.state.schema,
            metadata.federation_spec_definition(),
        ) else {
            return Ok(self);
        };
        let to_error = |err| SubgraphError::new_without_locations(self.name.clone(), err);
        let mut schema = self.state.schema.schema().clone().into_inner();
        let mut keys_changed = false;
        let is_source_schema = metadata.is_composite_schema();
        if is_source_schema {
            keys_changed = crate::composite_schemas::normalize::normalize_keys(
                &self.state.schema,
                &mut schema,
                &names,
                overridden,
            )
            .map_err(to_error)?;
        }
        let removed =
            crate::composite_schemas::internal::remove_internal_elements(&mut schema, &names);
        if keys_changed || removed.is_some() {
            let schema = validate_without_internal_elements(&self.name, schema)?;
            let schema = FederationSchema::new(schema).map_err(to_error)?;
            // Coercion hints were already reported when the subgraph was first validated. The
            // unmodified schema passed the same validation, and removing internal elements only
            // removes uses of `@external` fields, such as the `@provides` of an internal lookup.
            // Those fields are still external in the merged schema, and extraction restores what
            // uses them.
            let (schema, _) = validate_subgraph_schema_ignoring(&self.name, schema, |error| {
                matches!(error, SingleFederationError::ExternalUnused { .. })
            })
            .map_err(to_error)?;
            let Some(mut metadata) = schema.subgraph_metadata().cloned() else {
                return Err(to_error(internal_error!(
                    "Subgraph metadata is missing after normalizing the source schema"
                )));
            };
            // Extraction restores the `@provides` of internal lookups, so the merger must see
            // the fields they provide as resolved here.
            metadata.add_provided_fields(&self.state.metadata);
            self.state.schema = schema;
            self.state.metadata = metadata;
        }
        self.state.source_schema = Some(Arc::new(NormalizedSourceSchema {
            names,
            removed: removed.unwrap_or_default(),
            is_source_schema,
        }));
        Ok(self)
    }
}

#[allow(private_bounds)]
impl<S: HasMetadata> Subgraph<S> {
    pub(crate) fn metadata(&self) -> &SubgraphMetadata {
        self.state.metadata()
    }

    pub fn schema(&self) -> &FederationSchema {
        self.state.schema()
    }

    /// Returns the schema as a string. Mainly for testing purposes.
    pub fn schema_string(&self) -> String {
        self.schema().schema().to_string()
    }

    pub(crate) fn extends_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_EXTENDS_DIRECTIVE_NAME_IN_SPEC)
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) fn from_context_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(
                self.schema(),
                &FEDERATION_FROM_CONTEXT_DIRECTIVE_NAME_IN_SPEC,
            )
    }

    pub(crate) fn inaccessible_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &INACCESSIBLE_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn key_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_KEY_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn override_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_OVERRIDE_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn provides_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_PROVIDES_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn requires_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_REQUIRES_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn external_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_EXTERNAL_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn tag_directive_name(&self) -> Option<Name> {
        self.metadata()
            .federation_spec_definition()
            .directive_name_in_schema(self.schema(), &FEDERATION_TAG_DIRECTIVE_NAME_IN_SPEC)
    }

    pub(crate) fn is_interface_object_type(&self, type_: &TypeDefinitionPosition) -> bool {
        if let TypeDefinitionPosition::Object(obj) = type_ {
            return self.metadata().is_interface_object_type(&obj.type_name);
        }
        false
    }

    pub(crate) fn node_locations<T>(&self, node: &Node<T>) -> Locations {
        let locations: Locations = self
            .schema()
            .node_locations(node)
            .map(|range| SubgraphLocation {
                subgraph: self.name.clone(),
                range,
            })
            .collect();
        if locations.is_empty() {
            let default_range =
                LineColumn { line: 0, column: 0 }..LineColumn { line: 0, column: 0 };
            vec![SubgraphLocation {
                subgraph: self.name.clone(),
                range: default_range,
            }]
        } else {
            locations
        }
    }
}

/// Turns a schema without a federation spec link into a federation 2 subgraph schema.
/// - The schema must not have a federation spec. But, it may have a link spec.
/// - This is used for fed1-to-fed2 schema upgrading.
/// - Also, it is used by `new_empty_federation_2_subgraph_schema`.
// PORT_NOTE: This corresponds to the `setSchemaAsFed2Subgraph` function in JS.
//            The inner Schema is not exposed as mutable at the moment. So, this function consumes
//            the input and returns the updated inner Schema.
pub(crate) fn schema_as_fed2_subgraph(
    schema: &mut FederationSchema,
    use_latest: bool,
) -> Result<(), FederationError> {
    let (link_name_in_schema, metadata) = if let Some(metadata) = schema.metadata() {
        let link_spec = metadata.link_spec_definition();
        // We don't accept pre-1.0 @core: this avoid having to care about what the name
        // of the argument below is, and why would be bother?
        ensure!(
            link_spec
                .url()
                .version
                .satisfies(LinkSpecDefinition::latest().version()),
            "Fed2 schema must use @link with version >= 1.0, but schema uses {spec_url}",
            spec_url = link_spec.url()
        );
        (metadata.link_itself().spec_name_in_schema(), metadata)
    } else {
        let link_spec = LinkSpecDefinition::latest();
        let link_name_in_schema = add_link_spec_to_schema(schema, link_spec)?;
        schema.collect_links_metadata()?;
        let Some(metadata) = schema.metadata() else {
            bail!("Schema should now be a core schema")
        };
        (link_name_in_schema, metadata)
    };

    let fed_spec = if use_latest {
        FederationSpecDefinition::latest()
    } else {
        FederationSpecDefinition::auto_expanded_federation_spec()
    };
    ensure!(
        metadata.for_identity(fed_spec.identity()).is_none(),
        "Schema already set as a federation subgraph"
    );

    // Insert `@link(url: "http://specs.apollo.dev/federation/vX.Y", import: ...)`.
    // - auto import certain directives.
    // Note that there is a mismatch between url and directives that are imported. This is because
    // we want to maintain backward compatibility for those who have already upgraded and we had
    // been upgrading the url to latest, but we never automatically import directives that exist
    // past 2.4
    let imports: Vec<_> = FederationSpecDefinition::auto_expanded_federation_spec()
        .directive_specs()
        .iter()
        .map(|d| format!("@{}", d.name()).into())
        .collect();

    // PORT_NOTE: We are adding the fed spec link to the schema definition unconditionally, not
    //            considering extensions. This seems consistent with the JS version. But, it's
    //            not consistent with the `add_to_schema`'s behavior. We may change to use the
    //            `schema_definition.origin_extension_id()` method in the future.
    let inner_schema = schema.schema_mut();
    inner_schema
        .schema_definition
        .make_mut()
        .directives
        .push(Node::new(Directive {
            name: link_name_in_schema,
            arguments: vec![
                Node::new(ast::Argument {
                    name: LINK_DIRECTIVE_URL_ARGUMENT_NAME,
                    value: fed_spec.url().to_string().into(),
                }),
                Node::new(ast::Argument {
                    name: LINK_DIRECTIVE_IMPORT_ARGUMENT_NAME,
                    value: Node::new(Value::List(imports)),
                }),
            ],
        }));
    // TODO: we are collecting metadata twice
    schema.collect_links_metadata()?;
    FederationBlueprint::complete_subgraph_schema(schema)?;
    Ok(())
}

/// Returns a suitable alias for a named directive.
/// - Returns Some with an unused directive name.
/// - Returns None, if aliasing is unnecessary.
// PORT_NOTE: This corresponds to the `findUnusedNamedForLinkDirective` function in JS.
fn find_unused_name_for_directive(
    schema: &FederationSchema,
    directive_name: &Name,
) -> Result<Option<Name>, FederationError> {
    if schema.get_directive_definition(directive_name).is_none() {
        return Ok(None);
    }

    // The schema already defines a directive named `@link` so we need to use an alias. To keep it
    // simple, we add a number in the end (so we try `@link1`, and if that's taken `@link2`, ...)
    for i in 1..=1000 {
        let candidate = Name::try_from(format!("{directive_name}{i}"))?;
        if schema.get_directive_definition(&candidate).is_none() {
            return Ok(Some(candidate));
        }
    }
    // We couldn't find one that is not used.
    Err(internal_error!(
        "Unable to find a name for the link directive",
    ))
}

// PORT_NOTE: This corresponds to the Schema's constructor in JS.
fn new_federation_subgraph_schema(
    inner_schema: Schema,
) -> Result<FederationSchema, FederationError> {
    let mut schema = FederationSchema::new_uninitialized(inner_schema)?;

    // First, copy types over from the underlying schema AST to make sure we have built-ins that directives may reference
    trace!("new_federation_subgraph_schema: collect_shallow_references");
    schema.collect_shallow_references();

    Ok(schema)
}

// PORT_NOTE: This corresponds to the `newEmptyFederation2Schema` function in JS.
pub(crate) fn new_empty_federation_2_subgraph_schema(
    validate_default_values: bool,
) -> Result<FederationSchema, FederationError> {
    let mut inner_schema = Schema::new();
    inner_schema.validate_default_values = validate_default_values;
    let mut schema = new_federation_subgraph_schema(inner_schema)?;
    schema_as_fed2_subgraph(&mut schema, true)?;
    Ok(schema)
}

/// Coerce unquoted `fields` argument on `@key` from enum to string value.
/// `FieldSet` is a custom scalar, and fed1 schemas were allowed to use `@key(fields: id)`
/// (unquoted) which is parsed as an enum value. We keep this for backward compatibility.
fn coerce_key_fieldset_enum_values(schema: &mut Schema) {
    if !schema
        .directive_definitions
        .contains_key(&FEDERATION_KEY_DIRECTIVE_NAME_IN_SPEC)
    {
        return;
    }

    schema
        .types
        .values_mut()
        .filter_map(|ty| match ty {
            ExtendedType::Object(obj) => Some(&mut obj.make_mut().directives),
            ExtendedType::Interface(itf) => Some(&mut itf.make_mut().directives),
            _ => None,
        })
        .flat_map(|directives| directives.iter_mut())
        .filter(|d| d.name == FEDERATION_KEY_DIRECTIVE_NAME_IN_SPEC)
        .flat_map(|d| &mut d.make_mut().arguments)
        .filter(|arg| arg.name == FEDERATION_FIELDS_ARGUMENT_NAME)
        .for_each(|arg| {
            if let Value::Enum(name) = arg.make_mut().value.make_mut() {
                *arg.make_mut().value.make_mut() = Value::String(name.to_string());
            }
        });
}

/// Expands schema with all imported federation definitions.
pub(crate) fn expand_schema(schema: Schema) -> Result<FederationSchema, FederationError> {
    let mut schema: FederationSchema = new_federation_subgraph_schema(schema)?;

    // if `@link` is applied on schema make sure we have a directive definition
    trace!("expand_schema: on missing directive definitions");
    if let Some(directive) = schema
        .schema()
        .schema_definition
        .directives
        .iter()
        .find(|d| d.name == LINK_DIRECTIVE_NAME_IN_SPEC)
        .cloned()
    {
        // only try to add it if there is no directive definition for it
        if schema.get_directive_definition(&directive.name).is_none() {
            FederationBlueprint::on_missing_directive_definition(&mut schema, &directive)?;
        }
    }

    // Normalize spec versions that are accepted on input but not used past this point, so that the
    // metadata collected below and the definitions injected after it are the upgraded ones.
    trace!("expand_schema: upgrade_connect_link_if_needed");
    upgrade_connect_link_if_needed(schema.schema_mut());

    // Now that we have the definition for `@link`, the bootstrap directive detection should work.
    trace!("new_federation_subgraph_schema: collect_links_metadata");
    schema.collect_links_metadata()?;

    // Now we fill in the missing definitions
    trace!("expand_links: on_directive_definition_and_schema_parsed");
    FederationBlueprint::on_directive_definition_and_schema_parsed(&mut schema)?;

    // `FieldSet` is a custom scalar, and fed1 allowed `@key(fields: id)` (unquoted).
    // Coerce these enum values to strings for backward compatibility.
    if !schema.is_fed_2() {
        coerce_key_fieldset_enum_values(schema.schema_mut());
    }

    // Since we backfilled definitions, we can collect deep references.
    // Ignore the error case, which means the schema has invalid references. It will be
    // reported later in the validation phase.
    trace!("expand_links: collect_deep_references");
    _ = schema.collect_deep_references();

    // TODO: Remove this and use metadata from this Subgraph instead of FederationSchema
    trace!("expand_links: on_constructed");
    FederationBlueprint::on_constructed(&mut schema)?;

    // PORT_NOTE: JS version calls `addFederationOperations` in the `validate` method.
    //            It seems to make sense for it to be a part of expansion stage. We can create
    //            a separate stage for it between `Expanded` and `Validated` if we need a stage
    //            that is expanded, but federation operations are not added.
    trace!(
        is_fed_1_subgraph = schema.is_fed_1_subgraph(),
        is_fed_2_link = schema.is_fed_2(),
        "expand_links: add_federation_operations"
    );
    schema.add_federation_operations()?;

    schema.add_implicit_root_operations()?;
    Ok(schema)
}

/// Add `@link` (or `@core` if fed1) to the `schema` definition.
/// - Potentially, alias the directive name to avoid conflicts.
/// - Returns the determined link directive name in schema.
fn add_link_spec_to_schema(
    schema: &mut FederationSchema,
    link_spec: &'static LinkSpecDefinition,
) -> Result<Name, FederationError> {
    let link_spec_name = link_spec.name();
    let alias = find_unused_name_for_directive(schema, link_spec_name)?;
    let link_name_in_schema = alias.clone().unwrap_or_else(|| link_spec_name.clone());
    link_spec.add_to_schema(schema, alias)?;
    Ok(link_name_in_schema)
}

pub(crate) fn has_federation_spec_link(schema: &Schema) -> bool {
    schema
        .schema_definition
        .directives
        .iter()
        .any(|d| is_fed_spec_link_directive(schema, d))
}

fn is_fed_spec_link_directive(schema: &Schema, directive: &Directive) -> bool {
    if directive.name != LINK_DIRECTIVE_NAME_IN_SPEC {
        return false;
    }
    let Ok(url_arg) = directive.argument_by_name(&LINK_DIRECTIVE_URL_ARGUMENT_NAME, schema) else {
        return false;
    };
    url_arg
        .as_str()
        .is_some_and(|url| url.starts_with(&Identity::federation_identity().to_string()))
}

impl FederationSchema {
    fn add_federation_operations(&mut self) -> Result<(), FederationError> {
        // Add federation operation types
        // PORT_NOTE: The JS version ignores errors from these check-or-add calls.
        //            (https://github.com/apollographql/federation/blob/e17173bf9e7b3fdee42a9ee0ac4bd269de67e374/internals-js/src/federation.ts#L2505)
        //            Many corpus subgraphs have `_Entity` definitions that do not exactly match
        //            the one computed by composition. Reporting error here will break them.
        // A GraphQL Federation source schema resolves entities through its `@lookup` fields, not
        // through `_entities`, so it gets neither `_entities` nor the `_Entity` and `_Any` types.
        let is_source_schema = self
            .subgraph_metadata()
            .is_some_and(|metadata| metadata.is_composite_schema());
        if !is_source_schema {
            _ = ANY_TYPE_SPEC.check_or_add(self, None);
        }
        _ = SERVICE_TYPE_SPEC.check_or_add(self, None);
        if !is_source_schema {
            _ = self.entity_type_spec()?.check_or_add(self, None);
        }

        // Add the root `Query` Type (if not already present) and get the actual name in the schema.
        let query_root_pos = SchemaRootDefinitionPosition {
            root_kind: SchemaRootDefinitionKind::Query,
        };
        let query_root_type_name = if query_root_pos.try_get(self.schema()).is_none() {
            // If not present, add the default Query type with empty fields.
            EMPTY_QUERY_TYPE_SPEC.check_or_add(self, None)?;
            query_root_pos.insert(self, EMPTY_QUERY_TYPE_SPEC.name.to_node(None))?;
            EMPTY_QUERY_TYPE_SPEC.name
        } else {
            Name::clone(query_root_pos.get(self.schema())?)
        };

        let is_fed_1_subgraph = self.is_fed_1_subgraph();

        let entity_field_pos = ObjectFieldDefinitionPosition {
            type_name: query_root_type_name.clone(),
            field_name: FEDERATION_ENTITIES_FIELD_NAME,
        };
        let service_field_pos = ObjectFieldDefinitionPosition {
            type_name: query_root_type_name.clone(),
            field_name: FEDERATION_SERVICE_FIELD_NAME,
        };

        // PORT_NOTE: Fed 1 — JS drops user-defined `Query._service` / `Query._entities` while
        //            building types (`buildNamedTypeInner` in buildSchema.ts; Rust:
        //            `FederationBlueprint::ignore_parsed_field`). `addFederationOperations` then
        //            inserts the canonical fields. Match that by removing any existing definitions
        //            before the check-and-add step below.
        if is_fed_1_subgraph {
            entity_field_pos.remove(self)?;
            service_field_pos.remove(self)?;
        }

        // Add or remove `Query._entities` (if applicable)
        if let Some(_entity_type) = self.entity_type()? {
            if entity_field_pos.try_get(self.schema()).is_none() {
                entity_field_pos.insert(self, Node::new(self.entities_field_spec()?.into()))?;
            }
            // PORT_NOTE: JS version checks if the entity field definition's type is null when the
            //            definition is found, but the `type` field is not nullable in Rust.
        } else {
            // Remove the `_entities` field if it is present
            // PORT_NOTE: It's unclear why this is necessary. Maybe it's to avoid schema confusion?
            entity_field_pos.remove(self)?;
        }

        // Add `Query._service` (if not already present)
        if service_field_pos.try_get(self.schema()).is_none() {
            service_field_pos.insert(self, Node::new(self.service_field_spec()?.into()))?;
        }

        Ok(())
    }

    // Constructs the `_Entity` type spec for the subgraph schema.
    // PORT_NOTE: Corresponds to the `entityTypeSpec` constant definition.
    fn entity_type_spec(&self) -> Result<UnionTypeSpecification, FederationError> {
        // Please note that `_Entity` cannot use "interface entities" since interface types cannot
        // be in unions. It is ok in practice because _Entity is only use as return type for
        // `_entities`, and even when interfaces are involve, the result of an `_entities` call
        // will always be an object type anyway, and since we force all implementations of an
        // interface entity to be entity themselves in a subgraph, we're fine.
        let mut entity_members = IndexSet::default();
        for key_directive_app in self.key_directive_applications()?.into_iter() {
            let key_directive_app = key_directive_app?;
            let target = key_directive_app.target();
            if let ObjectOrInterfaceTypeDefinitionPosition::Object(obj_ty) = target {
                entity_members.insert(obj_ty.type_name.clone().to_node(None));
            }
        }

        Ok(UnionTypeSpecification {
            name: FEDERATION_ENTITY_TYPE_NAME,
            members: Box::new(move |_| entity_members.clone()),
        })
    }

    fn representations_arguments_field_spec() -> ResolvedArgumentSpecification {
        ResolvedArgumentSpecification {
            name: FEDERATION_REPRESENTATIONS_ARGUMENTS_NAME,
            ty: Type::NonNullList(Box::new(Type::NonNullNamed(FEDERATION_ANY_TYPE_NAME))),
            default_value: None,
        }
    }

    fn entities_field_spec(&self) -> Result<FieldSpecification, FederationError> {
        let Some(entity_type) = self.entity_type()? else {
            bail!("The federation entity type is expected to be defined, but not found")
        };
        Ok(FieldSpecification {
            name: FEDERATION_ENTITIES_FIELD_NAME,
            ty: Type::NonNullList(Box::new(Type::Named(entity_type.type_name))),
            arguments: vec![Self::representations_arguments_field_spec()],
        })
    }

    fn service_field_spec(&self) -> Result<FieldSpecification, FederationError> {
        Ok(FieldSpecification {
            name: FEDERATION_SERVICE_FIELD_NAME,
            ty: Type::NonNullNamed(self.service_type()?.type_name),
            arguments: vec![],
        })
    }

    // PORT_NOTE: JS incorrectly adds mutation and subscription root operation even if schema
    //   definition does not specify it. We are keeping this behavior to avoid breaking some
    //   (invalid) customer schemas.
    fn add_implicit_root_operations(&mut self) -> Result<(), FederationError> {
        for (root_kind, default_name) in [
            (
                SchemaRootDefinitionKind::Mutation,
                GRAPHQL_MUTATION_TYPE_NAME,
            ),
            (
                SchemaRootDefinitionKind::Subscription,
                GRAPHQL_SUBSCRIPTION_TYPE_NAME,
            ),
        ] {
            let root_pos = SchemaRootDefinitionPosition { root_kind };
            let object_pos = ObjectTypeDefinitionPosition {
                type_name: default_name,
            };
            if root_pos.try_get(self.schema()).is_none()
                && object_pos.try_get(self.schema()).is_some()
                && self
                    .referencers()
                    .object_types
                    .get(&object_pos.type_name)
                    .is_some_and(|r| r.len() == 0)
            {
                root_pos.insert(self, object_pos.type_name.into())?;
            };
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use apollo_compiler::ast::OperationType;
    use apollo_compiler::name;
    use test_log::test;

    use super::*;
    use crate::subgraph::test_utils::build_and_validate;
    use crate::subgraph::test_utils::build_for_errors;

    #[test]
    fn invalid_schema_after_removing_internal_elements_reports_locations() {
        let schema = Schema::parse(
            r#"
                interface Lookups { productBySku: Int }
                type Query implements Lookups { productById: Int }
            "#,
            "a",
        )
        .expect("builds");
        let error = validate_without_internal_elements("a", schema)
            .expect_err("`Query` does not implement `Lookups`");
        assert_eq!(error.subgraph, "a");
        assert!(
            error.errors.iter().all(|e| !e.locations.is_empty()),
            "{error:?}"
        );
    }

    #[test]
    fn detects_federation_1_subgraphs_correctly() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        assert!(!subgraph.state.metadata.is_fed_2_schema());
    }

    #[test]
    fn detects_federation_2_subgraphs_correctly() {
        let schema = Subgraph::parse(
            "S",
            "",
            r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.0")

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        assert!(schema.state.metadata.is_fed_2_schema());
    }

    #[test]
    fn avoid_mistaking_wrong_apollo_spec_link_as_federation_spec() {
        // This used to panic from the `expand_links()` call.
        let schema = Subgraph::parse(
            "S",
            "",
            r#"
                extend schema @link(url: "https://specs.apollo.dev/NotFederation/v2.0")

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        // this schema will include @link directive but will be considered a Fed v1 schema.
        assert!(!schema.metadata().is_fed_2_schema());
    }

    #[test]
    fn injects_missing_directive_definitions_fed_1_0() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        let mut defined_directive_names = subgraph
            .state
            .schema
            .schema()
            .directive_definitions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        defined_directive_names.sort();

        assert_eq!(
            defined_directive_names,
            vec![
                name!("deprecated"),
                name!("extends"),
                name!("external"),
                name!("include"),
                name!("key"),
                name!("oneOf"),
                name!("provides"),
                name!("requires"),
                name!("skip"),
                name!("specifiedBy"),
                name!("tag"),
            ]
        );
    }

    #[test]
    fn injects_missing_directive_definitions_fed_2_0() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.0")

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        let mut defined_directive_names = subgraph
            .schema()
            .schema()
            .directive_definitions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        defined_directive_names.sort();

        assert_eq!(
            defined_directive_names,
            vec![
                name!("deprecated"),
                name!("federation__extends"),
                name!("federation__external"),
                name!("federation__inaccessible"),
                name!("federation__key"),
                name!("federation__override"),
                name!("federation__provides"),
                name!("federation__requires"),
                name!("federation__shareable"),
                name!("federation__tag"),
                name!("include"),
                name!("link"),
                name!("oneOf"),
                name!("skip"),
                name!("specifiedBy"),
            ]
        );
    }

    #[test]
    fn injects_missing_directive_definitions_fed_2_1() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.1")

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        let mut defined_directive_names = subgraph
            .schema()
            .schema()
            .directive_definitions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        defined_directive_names.sort();

        assert_eq!(
            defined_directive_names,
            vec![
                name!("deprecated"),
                name!("federation__composeDirective"),
                name!("federation__extends"),
                name!("federation__external"),
                name!("federation__inaccessible"),
                name!("federation__key"),
                name!("federation__override"),
                name!("federation__provides"),
                name!("federation__requires"),
                name!("federation__shareable"),
                name!("federation__tag"),
                name!("include"),
                name!("link"),
                name!("oneOf"),
                name!("skip"),
                name!("specifiedBy"),
            ]
        );
    }

    #[test]
    fn injects_missing_directive_definitions_fed_2_12() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.12")

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        let mut defined_directive_names = subgraph
            .schema()
            .schema()
            .directive_definitions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        defined_directive_names.sort();

        assert_eq!(
            defined_directive_names,
            vec![
                name!("deprecated"),
                name!("federation__authenticated"),
                name!("federation__cacheTag"),
                name!("federation__composeDirective"),
                name!("federation__context"),
                name!("federation__cost"),
                name!("federation__extends"),
                name!("federation__external"),
                name!("federation__fromContext"),
                name!("federation__inaccessible"),
                name!("federation__interfaceObject"),
                name!("federation__key"),
                name!("federation__listSize"),
                name!("federation__override"),
                name!("federation__policy"),
                name!("federation__provides"),
                name!("federation__requires"),
                name!("federation__requiresScopes"),
                name!("federation__shareable"),
                name!("federation__tag"),
                name!("include"),
                name!("link"),
                name!("oneOf"),
                name!("skip"),
                name!("specifiedBy")
            ]
        );
    }

    #[test]
    fn injects_missing_directive_definitions_connect_v0_1() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                extend schema @link(url: "https://specs.apollo.dev/federation/v2.10") @link(url: "https://specs.apollo.dev/connect/v0.1")

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        let mut defined_directive_names = subgraph
            .schema()
            .schema()
            .directive_definitions
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        defined_directive_names.sort();

        assert_eq!(
            defined_directive_names,
            vec![
                name!("connect"),
                name!("connect__source"),
                name!("deprecated"),
                name!("federation__authenticated"),
                name!("federation__composeDirective"),
                name!("federation__context"),
                name!("federation__cost"),
                name!("federation__extends"),
                name!("federation__external"),
                name!("federation__fromContext"),
                name!("federation__inaccessible"),
                name!("federation__interfaceObject"),
                name!("federation__key"),
                name!("federation__listSize"),
                name!("federation__override"),
                name!("federation__policy"),
                name!("federation__provides"),
                name!("federation__requires"),
                name!("federation__requiresScopes"),
                name!("federation__shareable"),
                name!("federation__tag"),
                name!("include"),
                name!("link"),
                name!("oneOf"),
                name!("skip"),
                name!("specifiedBy"),
            ]
        );

        let mut defined_type_names = subgraph
            .schema()
            .schema()
            .types
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        defined_type_names.sort();

        // Note: `Float` and `ID` are unused here. They are pruned by GraphQL validation, which now
        // runs in `validate()` rather than in `expand_links()`, so they are still present at this
        // point.
        assert_eq!(
            defined_type_names,
            vec![
                name!("Boolean"),
                name!("Float"),
                name!("ID"),
                name!("Int"),
                name!("Query"),
                name!("String"),
                name!("_Any"),
                name!("_Service"),
                name!("__Directive"),
                name!("__DirectiveLocation"),
                name!("__EnumValue"),
                name!("__Field"),
                name!("__InputValue"),
                name!("__Schema"),
                name!("__Type"),
                name!("__TypeKind"),
                name!("connect__ConnectBatch"),
                name!("connect__ConnectHTTP"),
                name!("connect__ConnectorErrors"),
                name!("connect__HTTPHeaderMapping"),
                name!("connect__JSONSelection"),
                name!("connect__SourceHTTP"),
                name!("connect__URLTemplate"),
                name!("federation__ContextFieldValue"),
                name!("federation__FieldSet"),
                name!("federation__Policy"),
                name!("federation__Scope"),
                name!("link__Import"),
                name!("link__Purpose"),
            ]
        );
    }

    #[test]
    fn replaces_known_bad_definitions_from_fed1() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
                directive @key(fields: String) repeatable on OBJECT | INTERFACE
                directive @provides(fields: _FieldSet) repeatable on FIELD_DEFINITION
                directive @requires(fields: FieldSet) repeatable on FIELD_DEFINITION

                scalar _FieldSet
                scalar FieldSet

                type Query {
                    s: String
                }"#,
        )
        .expect("valid schema")
        .expand_links()
        .expect("expands subgraph");

        let key_definition = subgraph
            .schema()
            .schema()
            .directive_definitions
            .get(&name!("key"))
            .unwrap();
        assert_eq!(key_definition.arguments.len(), 2);
        assert_eq!(
            key_definition
                .argument_by_name(&name!("fields"))
                .unwrap()
                .ty
                .inner_named_type(),
            "_FieldSet"
        );
        assert!(
            key_definition
                .argument_by_name(&name!("resolvable"))
                .is_some()
        );

        let provides_definition = subgraph
            .schema()
            .schema()
            .directive_definitions
            .get(&name!("provides"))
            .unwrap();
        assert_eq!(provides_definition.arguments.len(), 1);
        assert_eq!(
            provides_definition
                .argument_by_name(&name!("fields"))
                .unwrap()
                .ty
                .inner_named_type(),
            "_FieldSet"
        );

        let requires_definition = subgraph
            .schema()
            .schema()
            .directive_definitions
            .get(&name!("requires"))
            .unwrap();
        assert_eq!(requires_definition.arguments.len(), 1);
        assert_eq!(
            requires_definition
                .argument_by_name(&name!("fields"))
                .unwrap()
                .ty
                .inner_named_type(),
            "_FieldSet"
        );
    }

    #[test]
    fn rejects_non_root_use_of_default_query_name() {
        let errors = build_for_errors(
            r#"
            schema {
                query: MyQuery
            }

            type MyQuery {
                f: Int
            }

            type Query {
                g: Int
            }
            "#,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].1,
            r#"[S] The schema has a type named "Query" but it is not set as the query root type ("MyQuery" is instead): this is not supported by federation. If a root type does not use its default name, there should be no other type with that default name."#
        );
    }

    #[test]
    fn rejects_non_root_use_of_default_mutation_name() {
        let errors = build_for_errors(
            r#"
            schema {
                mutation: MyMutation
            }

            type MyMutation {
                f: Int
            }

            type Mutation {
                g: Int
            }
            "#,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].1,
            r#"[S] The schema has a type named "Mutation" but it is not set as the mutation root type ("MyMutation" is instead): this is not supported by federation. If a root type does not use its default name, there should be no other type with that default name."#,
        );
    }

    #[test]
    fn rejects_non_root_use_of_default_subscription_name() {
        let errors = build_for_errors(
            r#"
            schema {
                subscription: MySubscription
            }

            type MySubscription {
                f: Int
            }

            type Subscription {
                g: Int
            }
            "#,
        );

        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].1,
            r#"[S] The schema has a type named "Subscription" but it is not set as the subscription root type ("MySubscription" is instead): this is not supported by federation. If a root type does not use its default name, there should be no other type with that default name."#,
        );
    }

    #[test]
    fn renames_root_operations_to_default_names() {
        let subgraph = build_and_validate(
            r#"
            schema {
                query: MyQuery
                mutation: MyMutation
                subscription: MySubscription
            }

            type MyQuery {
                f: Int
            }

            type MyMutation {
                g: Int
            }

            type MySubscription {
                h: Int
            }
            "#,
        );

        assert_eq!(
            subgraph
                .state
                .schema
                .schema()
                .root_operation(OperationType::Query),
            Some(name!("Query")).as_ref()
        );
        assert_eq!(
            subgraph
                .state
                .schema
                .schema()
                .root_operation(OperationType::Mutation),
            Some(name!("Mutation")).as_ref()
        );
        assert_eq!(
            subgraph
                .state
                .schema
                .schema()
                .root_operation(OperationType::Subscription),
            Some(name!("Subscription")).as_ref()
        );
    }

    #[test]
    fn does_not_rename_root_operations_when_disabled() {
        let subgraph = Subgraph::parse(
            "S",
            "",
            r#"
            schema {
                query: MyQuery
                mutation: MyMutation
                subscription: MySubscription
            }

            type MyQuery {
                f: Int
            }

            type MyMutation {
                g: Int
            }

            type MySubscription {
                h: Int
            }
            "#,
        )
        .expect("parses schema")
        .expand_links()
        .expect("expands links")
        .assume_upgraded()
        .validate()
        .expect("is valid");

        assert_eq!(
            subgraph
                .state
                .schema
                .schema()
                .root_operation(OperationType::Query),
            Some(name!("MyQuery")).as_ref()
        );
        assert_eq!(
            subgraph
                .state
                .schema
                .schema()
                .root_operation(OperationType::Mutation),
            Some(name!("MyMutation")).as_ref()
        );
        assert_eq!(
            subgraph
                .state
                .schema
                .schema()
                .root_operation(OperationType::Subscription),
            Some(name!("MySubscription")).as_ref()
        );
    }

    #[test]
    fn allows_duplicate_imports_within_same_link() {
        // This test used to panic.
        let schema_doc = r#"
          extend schema @link(url: "https://specs.apollo.dev/federation/v2.5", import: ["@key" "@key"])
          type Query { test: Int! }
        "#;
        Subgraph::parse("subgraph", "subgraph.graphql", schema_doc)
            .expect("parses schema")
            .expand_links()
            .expect("expands links");
    }

    #[test]
    fn ignores_unexpected_custom_entity_type_spec() {
        // This test used to panic.
        // The `_Entity` type is not expected to be defined, but defined.
        let schema_doc = r#"
            type X {
                data: Int!
            }
            union _Entity = X
        "#;
        Subgraph::parse("subgraph", "subgraph.graphql", schema_doc)
            .expect("parses schema")
            .expand_links()
            .expect("expands links");
    }

    #[test]
    fn ignores_custom_entity_type_spec_even_when_incorrectly_defined() {
        // This test used to panic.
        // When `_Entity` type is expected to be defined, but defined incorrectly.
        let schema_doc = r#"
            type X {
                data: Int!
            }

            type Y @key(fields: "id") {
                id: ID!
            }

            union _Entity = X

            type Query {
                test: X
            }
        "#;
        Subgraph::parse("subgraph", "subgraph.graphql", schema_doc)
            .expect("parses schema")
            .expand_links()
            .expect("expands links");
    }

    #[test]
    fn accept_duplicate_argument_definitions() {
        // Check if we simulate graphql-js behavior of accepting duplicate argument definitions.
        let schema_doc = r#"
            type Query {
                test_root_field(
                    arg1: Boolean

                    "some description"
                    arg1: Boolean # duplicate
                ): Int
            }
        "#;
        // This test used to fail to validate.
        Subgraph::parse("subgraph", "subgraph.graphql", schema_doc)
            .expect("parses schema")
            .expand_links()
            .expect("expands links")
            .assume_upgraded()
            .validate()
            .expect("validate subgraph");
    }

    #[test]
    fn validation_error_on_reserved_input_field_name() {
        let schema_doc = r#"
            input P {
                data: String,
                __typename: String
            }

            type Query {
                start(arg: P): Int
            }
        "#;
        let errors = Subgraph::parse("S", "S.graphql", schema_doc)
            .expect("parses schema")
            .expand_links()
            .expect("expands")
            .validate()
            .expect_err("fail to validate")
            .errors
            .iter()
            .map(|error| {
                (
                    error.code().definition().code().to_string(),
                    error.to_string(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].1,
            "[S] Error: an input object field cannot be named `__typename` as names starting with two underscores are reserved\n   ╭─[ S:4:17 ]\n   │\n 4 │                 __typename: String\n   │                 ─────┬────  \n   │                      ╰────── Pick a different name here\n───╯\n"
        );
    }

    #[test]
    fn add_unused_implicit_mutation_type() {
        let sdl = r#"
            schema {
              query: Query
            }

            type Query {
              fetch(id: ID!): String
            }

            type Mutation {
              mutate(id: ID!): ID
            }
        "#;
        let subgraph = Subgraph::parse("s1", "http://s1/graphql", sdl)
            .expect("parses schema")
            .expand_links()
            .expect("valid schema");

        insta::assert_snapshot!(
            subgraph.schema_string(), @"
        directive @key(fields: _FieldSet!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE

        directive @requires(fields: _FieldSet!) on FIELD_DEFINITION

        directive @provides(fields: _FieldSet!) on FIELD_DEFINITION

        directive @external(reason: String) on OBJECT | FIELD_DEFINITION

        directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION

        directive @extends on OBJECT | INTERFACE

        type Query {
          fetch(id: ID!): String
          _service: _Service!
        }

        type Mutation {
          mutate(id: ID!): ID
        }

        scalar _FieldSet

        scalar _Any

        type _Service {
          sdl: String
        }
        ");
    }

    #[test]
    fn doesnt_add_used_non_root_mutation_type() {
        let sdl = r#"
            schema {
              query: Query
            }

            type Query {
              mutation(id: ID!): Mutation
            }

            type Mutation {
              id: ID!
              name: String
            }
        "#;
        let subgraph = Subgraph::parse("s1", "http://s1/graphql", sdl)
            .expect("parses schema")
            .expand_links()
            .expect("valid schema");

        insta::assert_snapshot!(
            subgraph.schema_string(), @"
        schema {
          query: Query
        }

        directive @key(fields: _FieldSet!, resolvable: Boolean = true) repeatable on OBJECT | INTERFACE

        directive @requires(fields: _FieldSet!) on FIELD_DEFINITION

        directive @provides(fields: _FieldSet!) on FIELD_DEFINITION

        directive @external(reason: String) on OBJECT | FIELD_DEFINITION

        directive @tag(name: String!) repeatable on FIELD_DEFINITION | OBJECT | INTERFACE | UNION | ARGUMENT_DEFINITION | SCALAR | ENUM | ENUM_VALUE | INPUT_OBJECT | INPUT_FIELD_DEFINITION

        directive @extends on OBJECT | INTERFACE

        type Query {
          mutation(id: ID!): Mutation
          _service: _Service!
        }

        type Mutation {
          id: ID!
          name: String
        }

        scalar _FieldSet

        scalar _Any

        type _Service {
          sdl: String
        }
        ");
    }

    #[test]
    fn doesnt_add_non_object_mutation_as_root_operation() {
        let sdl = r#"
            schema {
              query: Query
            }

            type Query {
              hello(id: ID!): Mutation
            }

            scalar Mutation
        "#;
        let subgraph = Subgraph::parse("s1", "http://s1/graphql", sdl)
            .expect("parses schema")
            .expand_links()
            .expect("valid schema");

        assert!(subgraph.schema().schema().schema_definition.query.is_some());
        assert!(
            subgraph
                .schema()
                .schema()
                .schema_definition
                .mutation
                .is_none()
        );
        assert!(subgraph.schema().schema().get_scalar("Mutation").is_some());
    }

    /// When a schema has both an explicit `schema { ... }` definition and an
    /// `extend schema @link(...) { ... }` extension, the link-to-link `@link` directive
    /// should be added to the definition (not the extension), because a definition exists.
    /// This tests the `origin_extension_id()` fix.
    #[test]
    fn link_to_link_goes_on_definition_when_both_definition_and_extension_exist() {
        let subgraph = build_and_validate(
            r#"
            schema {
                mutation: Mutation
            }

            extend schema @link(url: "https://specs.apollo.dev/federation/v2.12") {
                subscription: Subscription
            }

            type Mutation {
                update(id: ID!, value: String!): String
            }

            type Subscription {
                news: String!
            }
            "#,
        );

        // Take only the first few lines (schema definition + extension blocks)
        // to verify the @link placement without snapshotting all the directives.
        let schema_str = subgraph.schema_string();
        let first_lines: String = schema_str.lines().take(9).collect::<Vec<_>>().join("\n");
        // The link-to-link @link should be on the schema definition (first block),
        // NOT on the extension block. Before the fix, origin_extension_id() would return
        // Extension whenever any extensions existed, causing the @link to end up on
        // the extend schema block instead of the definition.
        insta::assert_snapshot!(first_lines, @r#"
        schema @link(url: "https://specs.apollo.dev/link/v1.0") {
          query: Query
          mutation: Mutation
        }

        extend schema @link(url: "https://specs.apollo.dev/federation/v2.12") {
          subscription: Subscription
        }
        "#);
    }
}
