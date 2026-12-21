use apollo_compiler::Name;
use apollo_compiler::Node;
use apollo_compiler::ast::DirectiveDefinition;
use apollo_compiler::collections::IndexMap;
use itertools::Itertools;
use tracing::trace;

use crate::bail;
use crate::error::CompositionError;
use crate::error::FederationError;
use crate::error::SingleFederationError;
use crate::internal_error;
use crate::link::Import;
use crate::link::Link;
use crate::link::authenticated_spec_definition::AUTHENTICATED_DIRECTIVE_NAME_IN_SPEC;
use crate::link::inaccessible_spec_definition::INACCESSIBLE_DIRECTIVE_NAME_IN_SPEC;
use crate::link::metadata::LinkedElement;
use crate::link::policy_spec_definition::POLICY_DIRECTIVE_NAME_IN_SPEC;
use crate::link::requires_scopes_spec_definition::REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC;
use crate::link::spec::Identity;
use crate::link::spec::Url;
use crate::link::spec_definition::SpecDefinition;
use crate::link::spec_registry::SPEC_REGISTRY;
use crate::merger::hints::HintCode;
use crate::merger::merge::MergedDirectiveInfo;
use crate::merger::merge::Merger;
use crate::schema::directive_location::DirectiveLocationExt;
use crate::schema::type_and_directive_specification::DirectiveCompositionSpecification;
use crate::schema::type_and_directive_specification::ResolvedArgumentSpecification;
use crate::schema::type_and_directive_specification::ensure_same_directive_structure;
use crate::supergraph::CompositionHint;

/// Federation directives whose applications restrict access, so dropping one changes what the
/// supergraph exposes.
const ACCESS_CONTROL_DIRECTIVE_NAMES_IN_SPEC: [Name; 4] = [
    INACCESSIBLE_DIRECTIVE_NAME_IN_SPEC,
    AUTHENTICATED_DIRECTIVE_NAME_IN_SPEC,
    REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC,
    POLICY_DIRECTIVE_NAME_IN_SPEC,
];

pub(crate) struct CoreDirectiveInSubgraphs {
    url: Url,
    name: Name,
    definitions_per_subgraph: IndexMap<String, DirectiveDefinition>,
    composition_spec: DirectiveCompositionSpecification,
}

impl std::fmt::Debug for CoreDirectiveInSubgraphs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreDirectiveInSubgraphs")
            .field("url", &self.url)
            .field("name", &self.name)
            .field("definitions_per_subgraph", &self.definitions_per_subgraph)
            .finish()
    }
}

pub(crate) type SupergraphInfoByIdentity = IndexMap<Identity, SupergraphInfo>;

pub(crate) struct SupergraphInfo {
    pub(crate) spec_in_supergraph: &'static dyn SpecDefinition,
    pub(crate) directives: Vec<SupergraphDirectiveInfo>,
}

pub(crate) struct SupergraphDirectiveInfo {
    pub(crate) name_in_feature: Name,
    pub(crate) name_in_supergraph: Name,
    pub(crate) composition_spec: DirectiveCompositionSpecification,
}

impl Merger {
    pub(crate) fn collect_core_directives_to_compose(
        &self,
    ) -> Result<Vec<CoreDirectiveInSubgraphs>, FederationError> {
        trace!("Collecting core directives used in subgraphs");
        // Groups directives by their feature and major version (we use negative numbers for
        // pre-1.0 version numbers on the minor, since all minors are incompatible).
        let mut directives_per_feature_and_version: IndexMap<
            String,
            IndexMap<i32, CoreDirectiveInSubgraphs>,
        > = IndexMap::default();

        for subgraph in &self.subgraphs {
            let Some(features) = subgraph.schema().metadata() else {
                bail!("Subgraphs should be core schemas")
            };

            for (directive, referencers) in &subgraph.schema().referencers().directives {
                let Some(LinkedElement {
                    link: source,
                    name_in_spec,
                }) = features.source_link_of_directive(directive)
                else {
                    continue;
                };
                let Some(name_in_spec) = name_in_spec else {
                    continue;
                };
                if referencers.is_empty() {
                    continue;
                }
                let Some(composition_spec) =
                    SPEC_REGISTRY.get_composition_spec(&source, &name_in_spec)
                else {
                    trace!(
                        "Directive @{directive} from {} has no registered composition spec, skipping",
                        source.url
                    );
                    continue;
                };
                let Some(definition) = subgraph
                    .schema()
                    .schema()
                    .directive_definitions
                    .get(directive)
                else {
                    bail!(
                        "Missing directive definition for @{directive} in {}",
                        source
                    )
                };

                let fqn = format!("{}-{}", name_in_spec, source.url.identity);
                let for_feature = directives_per_feature_and_version.entry(fqn).or_default();

                let major = if source.url.version.major > 0 {
                    source.url.version.major as i32
                } else {
                    -(source.url.version.minor as i32)
                };

                if let Some(for_version) = for_feature.get_mut(&major) {
                    if source.url.version > for_version.url.version {
                        for_version.url = source.url.clone();
                    }
                    for_version
                        .definitions_per_subgraph
                        .insert(subgraph.name.clone(), (**definition).clone());
                } else {
                    let mut definitions_per_subgraph = IndexMap::default();
                    definitions_per_subgraph.insert(subgraph.name.clone(), (**definition).clone());
                    let for_version = CoreDirectiveInSubgraphs {
                        url: source.url.clone(),
                        name: name_in_spec.clone(),
                        definitions_per_subgraph,
                        composition_spec,
                    };
                    for_feature.insert(major, for_version);
                }
            }
        }

        Ok(directives_per_feature_and_version
            .into_iter()
            .flat_map(|(_, values)| values.into_values())
            .collect())
    }

    pub(crate) fn validate_core_directive_info(
        &mut self,
        directives_merge_info: Vec<CoreDirectiveInSubgraphs>,
    ) -> Result<SupergraphInfoByIdentity, FederationError> {
        let mut supergraph_info_by_identity: IndexMap<Identity, SupergraphInfo> =
            Default::default();

        trace!("Determining supergraph names for directives used in subgraphs");
        for subgraph_core_directive in directives_merge_info {
            let mut name_in_supergraph: Option<&Name> = None;
            for subgraph in &self.subgraphs {
                let Some(directive) = subgraph_core_directive
                    .definitions_per_subgraph
                    .get(&subgraph.name)
                else {
                    continue;
                };

                if name_in_supergraph.is_none() {
                    name_in_supergraph = Some(&directive.name);
                } else if name_in_supergraph.is_some_and(|n| *n != directive.name) {
                    let definition_sources = self
                        .subgraphs
                        .iter()
                        .enumerate()
                        .map(|(idx, s)| {
                            (
                                idx,
                                subgraph_core_directive
                                    .definitions_per_subgraph
                                    .get(&s.name),
                            )
                        })
                        .collect();
                    self.error_reporter.report_mismatch_error(
                        CompositionError::LinkImportNameMismatch {
                            message: format!("The \"@{}\" directive (from {}) is imported with mismatched name between subgraphs: it is imported as ", directive.name, subgraph_core_directive.url),
                        },
                        &directive,
                        &definition_sources,
                        &self.subgraphs,
                        |def| Some(format!("\"@{}\"", def.name)),
                        |def, _| Some(format!("\"@{}\"", def.name)),
                    );
                    return Ok(supergraph_info_by_identity);
                }
            }

            // If we get here with `name_in_supergraph` unset, it means there is no usage for the
            // directive at all, and we don't bother adding the spec to the supergraph.
            let Some(name_in_supergraph) = name_in_supergraph else {
                trace!(
                    "Directive @{} is not used in any subgraph, skipping",
                    subgraph_core_directive.name
                );
                continue;
            };
            let Some(spec_in_supergraph) =
                (subgraph_core_directive
                    .composition_spec
                    .supergraph_specification)(&self.latest_federation_version_used)
            else {
                trace!(
                    "Directive @{name_in_supergraph} has no registered composition spec, skipping"
                );
                continue;
            };

            let supergraph_info = supergraph_info_by_identity
                .entry(spec_in_supergraph.identity().clone())
                .or_insert(SupergraphInfo {
                    spec_in_supergraph,
                    directives: Default::default(),
                });

            if supergraph_info.spec_in_supergraph.url() != spec_in_supergraph.url() {
                bail!(
                    "Spec {} directives disagree on version for supergraph",
                    spec_in_supergraph.url()
                )
            }

            if !supergraph_info
                .directives
                .iter()
                .any(|d| d.name_in_feature == subgraph_core_directive.name)
            {
                supergraph_info.directives.push(SupergraphDirectiveInfo {
                    name_in_feature: subgraph_core_directive.name.clone(),
                    name_in_supergraph: name_in_supergraph.clone(),
                    composition_spec: subgraph_core_directive.composition_spec.clone(),
                });
            }

            if subgraph_core_directive.composition_spec.use_join_directive {
                self.directives_using_join_directive
                    .insert(name_in_supergraph.clone());
            }
        }

        Ok(supergraph_info_by_identity)
    }

    pub(crate) fn maybe_add_specs(
        &mut self,
        supergraph_info_by_identity: &SupergraphInfoByIdentity,
    ) -> Result<(), FederationError> {
        for SupergraphInfo {
            spec_in_supergraph,
            directives,
        } in supergraph_info_by_identity.values()
        {
            let spec_name_in_schema = if self
                .merged
                .metadata()
                .map(|metadata| {
                    metadata.is_spec_name_in_schema_valid(
                        &spec_in_supergraph.identity().name,
                        spec_in_supergraph.identity(),
                        &self.import_conflicts_by_identity,
                    )
                })
                .unwrap_or(false)
            {
                Name::new_unchecked(&spec_in_supergraph.identity().name)
            } else {
                self.compute_unique_spec_name_in_schema
                    .as_mut()
                    .ok_or_else(|| {
                        internal_error!(
                            "compute_unique_spec_name_in_schema() unexpectedly uninitialized"
                        )
                    })?(&spec_in_supergraph.identity().name)
            };
            let mut imports = Vec::new();
            for supergraph_core_directive in directives {
                // Directives composed via @join__directive are not imported in the supergraph schema.
                if supergraph_core_directive
                    .composition_spec
                    .use_join_directive
                {
                    continue;
                }
                let default_name_in_supergraph = Link::directive_name_in_schema_for_core_arguments(
                    spec_in_supergraph.url(),
                    &spec_name_in_schema,
                    &[],
                    &supergraph_core_directive.name_in_feature,
                );
                if supergraph_core_directive.name_in_supergraph != default_name_in_supergraph {
                    let alias = if supergraph_core_directive.name_in_feature
                        == supergraph_core_directive.name_in_supergraph
                    {
                        None
                    } else {
                        Some(supergraph_core_directive.name_in_supergraph.clone())
                    };
                    imports.push(Import {
                        element: supergraph_core_directive.name_in_feature.clone(),
                        is_directive: true,
                        alias,
                    });
                }
            }

            self.link_spec_definition.apply_feature_to_schema(
                &mut self.merged,
                *spec_in_supergraph,
                Some(spec_name_in_schema).take_if(|spec_name_in_schema| {
                    spec_name_in_schema.as_str() != spec_in_supergraph.identity().name.as_ref()
                }),
                spec_in_supergraph.purpose(),
                Some(imports),
                |error| Self::push_non_internal_errors(&mut self.error_reporter, error),
            )?;

            let Some(links_metadata) = self.merged.metadata() else {
                bail!("Missing links metadata in supergraph schema");
            };
            // A spec whose `@link` could not be added has already been reported as an error, for
            // example when it imports a directive under a name another spec already uses.
            let Some(feature) = links_metadata.for_identity(&spec_in_supergraph.url().identity)
            else {
                continue;
            };
            for supergraph_core_directive in directives {
                let arguments_merger = if let Some(merger_factory) = supergraph_core_directive
                    .composition_spec
                    .argument_merger
                    .as_ref()
                {
                    Some(merger_factory(&self.merged, Some(&feature))?)
                } else {
                    None
                };
                self.merged_federation_directive_names
                    .insert(supergraph_core_directive.name_in_supergraph.to_string());
                self.merged_federation_directive_in_supergraph_by_directive_name
                    .insert(
                        supergraph_core_directive.name_in_supergraph.clone(),
                        MergedDirectiveInfo {
                            arguments_merger,
                            static_argument_transform: supergraph_core_directive
                                .composition_spec
                                .static_argument_transform
                                .clone(),
                        },
                    );
                // If we encounter the @inaccessible directive, we need to record its definition so
                // certain merge validations that care about @inaccessible can act accordingly.
                if *spec_in_supergraph.identity() == Identity::inaccessible_identity()
                    && supergraph_core_directive.name_in_feature == Identity::INACCESSIBLE_NAME
                {
                    self.inaccessible_directive_name_in_supergraph =
                        Some(supergraph_core_directive.name_in_supergraph.clone());
                }

                if *spec_in_supergraph.identity() == Identity::authenticated_identity()
                    && supergraph_core_directive.name_in_feature == Identity::AUTHENTICATED_NAME
                {
                    self.access_control_directives_in_supergraph.push((
                        AUTHENTICATED_DIRECTIVE_NAME_IN_SPEC,
                        supergraph_core_directive.name_in_supergraph.clone(),
                    ));
                }
                if *spec_in_supergraph.identity() == Identity::requires_scopes_identity()
                    && supergraph_core_directive.name_in_feature == Identity::REQUIRES_SCOPES_NAME
                {
                    self.access_control_directives_in_supergraph.push((
                        REQUIRES_SCOPES_DIRECTIVE_NAME_IN_SPEC,
                        supergraph_core_directive.name_in_supergraph.clone(),
                    ));
                }
                if *spec_in_supergraph.identity() == Identity::policy_identity()
                    && supergraph_core_directive.name_in_feature == Identity::POLICY_NAME
                {
                    self.access_control_directives_in_supergraph.push((
                        POLICY_DIRECTIVE_NAME_IN_SPEC,
                        supergraph_core_directive.name_in_supergraph.clone(),
                    ));
                }
            }
        }
        trace!(
            "The following federation directives will be merged if applications are found: {}",
            self.merged_federation_directive_names.iter().join(", ")
        );

        Ok(())
    }

    /// Composition has always merged applications of a federation directive by name, even from a
    /// subgraph that defines its own directive with that name instead of importing it. That keeps
    /// working when the subgraph's definition matches the one federation would give it. Otherwise
    /// its arguments may not have the types composition expects, so the definition and its
    /// applications are dropped with a hint.
    pub(crate) fn collect_matching_unlinked_federation_directives(
        &mut self,
        supergraph_info_by_identity: &SupergraphInfoByIdentity,
    ) {
        for (spec_identity, supergraph_info) in supergraph_info_by_identity {
            for directive_info in &supergraph_info.directives {
                if directive_info.composition_spec.use_join_directive {
                    continue;
                }
                let name = &directive_info.name_in_supergraph;
                for (idx, subgraph) in self.subgraphs.iter().enumerate() {
                    let schema = subgraph.schema();
                    let Some(definition) = schema.schema().directive_definitions.get(name) else {
                        continue;
                    };
                    let is_applied = schema
                        .referencers()
                        .directives
                        .get(name)
                        .is_some_and(|referencers| !referencers.is_empty());
                    // An executable definition is never applied in the schema, but it is still
                    // dropped, since the supergraph keeps the federation definition.
                    let is_executable = definition
                        .locations
                        .iter()
                        .any(|location| location.is_executable_location());
                    if !(is_applied || is_executable)
                        || self.links_directive_to_spec(subgraph, name)
                        || self
                            .compose_directive_manager
                            .should_compose_directive(&subgraph.name, name)
                    {
                        continue;
                    }
                    let mismatch = self.unlinked_definition_mismatch(
                        idx,
                        spec_identity,
                        &directive_info.name_in_feature,
                        definition,
                    );
                    let Some(mismatch) = mismatch else {
                        self.matching_unlinked_federation_directives
                            .insert((idx, name.clone()));
                        continue;
                    };
                    // Dropping applications of an access control directive would quietly expose
                    // or unprotect what the subgraph meant to restrict, so that is an error. A
                    // directive imported from another spec is a different directive, and conflicts
                    // with a federation one are reported by `@composeDirective` validation.
                    let is_imported = schema
                        .metadata()
                        .and_then(|links| links.source_link_of_directive(name))
                        .is_some();
                    if is_applied
                        && !is_imported
                        && ACCESS_CONTROL_DIRECTIVE_NAMES_IN_SPEC
                            .contains(&directive_info.name_in_feature)
                    {
                        self.error_reporter.add_error(CompositionError::SubgraphError {
                            subgraph: subgraph.name.clone(),
                            error: SingleFederationError::DirectiveDefinitionInvalid {
                                message: format!(
                                    "Directive \"@{name}\" is defined without being imported, and its definition does not match the federation one ({mismatch}). Import it from the federation spec, or fix its definition."
                                ),
                            },
                            locations: subgraph.node_locations(definition),
                        });
                        continue;
                    }
                    self.error_reporter.add_hint(CompositionHint {
                        definition: HintCode::IgnoredFederationDirectiveRedefinition.definition(),
                        message: format!(
                            "Subgraph \"{}\" defines directive \"@{name}\" without importing it, and its definition does not match the federation one ({mismatch}). Composition ignores it and its applications in that subgraph.",
                            subgraph.name
                        ),
                        locations: subgraph.node_locations(definition),
                    });
                }
            }
        }
    }

    /// Why a subgraph's own definition of a federation directive name does not match the
    /// definition federation gives that subgraph, or `None` if it matches.
    fn unlinked_definition_mismatch(
        &self,
        subgraph_idx: usize,
        spec_identity: &Identity,
        name_in_feature: &Name,
        definition: &DirectiveDefinition,
    ) -> Option<String> {
        let name = &definition.name;
        // A subgraph on an older federation version that predates the directive gets no
        // definition from federation, so its own definition is checked against the supergraph one.
        // Its argument types are named after the supergraph's specs, so they are resolved there.
        let (expected, schema) = match self.federation_definition_in_subgraph(
            subgraph_idx,
            spec_identity,
            name_in_feature,
        ) {
            Some(expected) => (expected, self.subgraphs[subgraph_idx].schema()),
            None => {
                let Some(expected) = self.merged.schema().directive_definitions.get(name) else {
                    return Some(format!(
                        "the federation version it links does not define \"@{name}\""
                    ));
                };
                (expected, &self.merged)
            }
        };
        let args = expected
            .arguments
            .iter()
            .map(|arg| ResolvedArgumentSpecification {
                name: arg.name.clone(),
                ty: (*arg.ty).clone(),
                default_value: arg.default_value.as_deref().cloned(),
            })
            .collect::<Vec<_>>();
        ensure_same_directive_structure(
            definition,
            name,
            &args,
            expected.repeatable,
            &expected.locations.iter().copied().collect(),
            schema,
        )
        .err()
        .map(|error| error.to_string())
    }

    /// The definition federation adds to a subgraph for a spec directive the subgraph links but
    /// does not import, such as `@federation__policy`.
    fn federation_definition_in_subgraph(
        &self,
        subgraph_idx: usize,
        spec_identity: &Identity,
        name_in_feature: &Name,
    ) -> Option<&Node<DirectiveDefinition>> {
        let schema = self.subgraphs[subgraph_idx].schema();
        schema.metadata()?.all_links().find_map(|link| {
            let composition_spec = SPEC_REGISTRY.get_composition_spec(link, name_in_feature)?;
            let supergraph_spec =
                (composition_spec.supergraph_specification)(&self.latest_federation_version_used)?;
            if supergraph_spec.identity() != spec_identity {
                return None;
            }
            schema
                .schema()
                .directive_definitions
                .get(&link.directive_name_in_schema(name_in_feature))
        })
    }
}
