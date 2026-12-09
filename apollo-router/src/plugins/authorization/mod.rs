//! Authorization plugin

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::ast;
use apollo_federation::schema::AccessControlDirectiveNames;
use apollo_federation::schema::ValidFederationSchema;
use http::StatusCode;
use serde::Deserialize;
use serde::Serialize;
use serde_json_bytes::Value;
use tower::BoxError;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tower::util::option_layer;

use self::authenticated::AuthenticatedCheckVisitor;
use self::authenticated::AuthenticatedVisitor;
use self::authorization_requirements::AuthorizationRequirementsLayer;
use self::extract_authorization_checks_layer::ExtractAuthorizationChecksLayer;
use self::policy::PolicyExtractionVisitor;
use self::policy::PolicyFilteringVisitor;
use self::scopes::ScopeExtractionVisitor;
use self::scopes::ScopeFilteringVisitor;
use crate::Configuration;
use crate::Context;
use crate::error::QueryPlannerError;
use crate::graphql;
use crate::json_ext::Path;
use crate::layers::OptionLayer;
use crate::layers::ServiceBuilderExt;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::plugins::authentication;
use crate::query_planner::QueryKey;
use crate::services::execution;
use crate::services::supergraph;
use crate::spec::Schema;
use crate::spec::SpecError;
use crate::spec::query::transform;
use crate::spec::query::traverse;
use crate::uplink::license_enforcement::AllowedFeature;
use crate::uplink::license_enforcement::LicensedSetting;

pub(crate) mod authenticated;
pub(crate) mod authorization_requirements;
pub(crate) mod extract_authorization_checks_layer;
pub(crate) mod policy;
pub(crate) mod scopes;

pub(crate) const AUTHENTICATION_REQUIRED_KEY: &str =
    "apollo::authorization::authentication_required";
pub(crate) const REQUIRED_SCOPES_KEY: &str = "apollo::authorization::required_scopes";
pub(crate) const REQUIRED_POLICIES_KEY: &str = "apollo::authorization::required_policies";

/// Applies GraphQL [list input coercion] to a value given for a list type: a list is used as-is,
/// and any other value is treated as a list containing only that value.
///
/// The spec doesn't wrap null: it stays null for a nullable list type, and is an error for a
/// non-null one. It's wrapped here anyway. The arguments this is used for are non-null at every
/// level, so a valid schema has no null to coerce, and if one is there regardless, wrapping it
/// makes it an item of an inner list, where (not being a string) it's a requirement that no
/// request meets. Leaving it out instead would lose the requirement it was written in.
///
/// [list input coercion]: https://spec.graphql.org/September2025/#sec-List.Input-Coercion
fn coerce_to_list(
    value: &apollo_compiler::Node<ast::Value>,
) -> &[apollo_compiler::Node<ast::Value>] {
    match value.as_ref() {
        ast::Value::List(items) => items,
        _ => std::slice::from_ref(value),
    }
}

/// Reads the requirements in a directive argument that is a list of lists of strings: the `scopes`
/// argument of `@requiresScopes` or the `policies` argument of `@policy`. Each inner list is one
/// alternative way to meet the requirement, by having everything that the inner list names.
///
/// The value in the schema isn't necessarily a list of lists of strings, and it must not be taken
/// for a weaker requirement than the one that was written when it isn't:
///
/// - GraphQL validation accepts non-list values for list types, so `"a"` and `["a"]` are both
///   valid ways to write `[["a"]]`, and `["a", "b"]` is a valid way to write `[["a"], ["b"]]`.
///   Those are read as the list of lists they stand for.
/// - Scopes and policies are custom scalars, so GraphQL validation accepts any value for them,
///   but only a string can be matched against what a request has. An alternative that has
///   anything else in it (like `1`, an unquoted `admin`, or a further list) is `None` here, for an
///   alternative that no request can meet.
///
/// Note that `[]` has no alternatives, and is a requirement that every request meets. A directive
/// without the argument has no alternatives here either, but [`is_requirement_met`] doesn't treat
/// it as `[]`.
pub(crate) fn requirement_alternatives<'a>(
    directive: &'a ast::Directive,
    argument_name: &str,
) -> impl Iterator<Item = Option<HashSet<String>>> + use<'a> {
    directive
        .specified_argument_by_name(argument_name)
        .map(coerce_to_list)
        .into_iter()
        .flatten()
        .map(|alternative| {
            coerce_to_list(alternative)
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
}

/// Returns whether having `granted` meets the requirements in the given directive argument (see
/// [`requirement_alternatives`]): either there are no alternatives, or one of them is fully in
/// `granted`.
///
/// The argument is required, so a directive without it can't come from a valid schema. It is a
/// requirement that no request meets, rather than one with no alternatives.
pub(crate) fn is_requirement_met(
    directive: &ast::Directive,
    argument_name: &str,
    granted: &HashSet<String>,
) -> bool {
    if directive
        .specified_argument_by_name(argument_name)
        .is_none()
    {
        return false;
    }
    let mut alternatives = requirement_alternatives(directive, argument_name).peekable();
    alternatives.peek().is_none()
        || alternatives
            .any(|alternative| alternative.is_some_and(|required| granted.is_superset(&required)))
}

/// Returns everything named by the requirements in the given directive argument (see
/// [`requirement_alternatives`]), leaving out the alternatives that no request can meet.
pub(crate) fn requirement_names<'a>(
    directive: &'a ast::Directive,
    argument_name: &str,
) -> impl Iterator<Item = String> + use<'a> {
    requirement_alternatives(directive, argument_name)
        .flatten()
        .flatten()
}

#[derive(Clone, Debug, Default, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CacheKeyMetadata {
    pub(crate) is_authenticated: bool,
    pub(crate) scopes: Vec<String>,
    pub(crate) policies: Vec<String>,
}

/// Whether the supergraph links at least one of the authorization directives at a supported
/// version.
///
/// This checks the `@link`, not whether any type or field applies the directive. Composition
/// links a directive's spec in the supergraph only when some subgraph applies the directive, so
/// in a composed supergraph a linked directive is in use.
pub(crate) fn any_linked(names: &AccessControlDirectiveNames) -> bool {
    names.authenticated.is_some() || names.requires_scopes.is_some() || names.policy.is_some()
}

impl CacheKeyMetadata {
    /// The metadata for a request that sends several fetches. Subgraph requests are deduplicated
    /// and cached under this metadata as well as their body, so the request carries every
    /// requirement any of its fetches has: two requests are shared only when they are authorized
    /// the same way for all of them. Sorted, so the same requirements compare equal.
    pub(crate) fn combined<'a>(each: impl IntoIterator<Item = &'a CacheKeyMetadata>) -> Self {
        let mut combined = CacheKeyMetadata::default();
        for metadata in each {
            combined.is_authenticated |= metadata.is_authenticated;
            combined.scopes.extend(metadata.scopes.iter().cloned());
            combined.policies.extend(metadata.policies.iter().cloned());
        }
        combined.scopes.sort();
        combined.scopes.dedup();
        combined.policies.sort();
        combined.policies.dedup();
        combined
    }
}

/// Authorization plugin
#[apollo_configuration::configuration]
#[schemars(rename = "AuthorizationConfig")]
pub(crate) struct Conf {
    /// Reject unauthenticated requests
    require_authentication: bool,
    /// `@authenticated`, `@requiresScopes` and `@policy` directives
    directives: Directives,
}

impl Conf {
    pub(crate) fn error_config(&self) -> ErrorConfig {
        self.directives.errors
    }
}

#[apollo_configuration::configuration]
#[derive(Copy)]
#[schemars(rename = "AuthorizationDirectivesConfig")]
pub(crate) struct Directives {
    /// enables the `@authenticated` and `@requiresScopes` directives
    #[config(default = default_enable_directives())]
    enabled: bool,
    /// generates the authorization error messages without modying the query
    dry_run: bool,
    /// refuse a query entirely if any part would be filtered
    reject_unauthorized: bool,
    /// authorization errors behaviour
    errors: ErrorConfig,
}

#[apollo_configuration::configuration]
#[derive(Copy, PartialEq, Eq, Serialize)]
#[schemars(rename = "AuthorizationErrorConfig")]
pub(crate) struct ErrorConfig {
    /// log authorization errors
    #[config(default = enable_log_errors())]
    pub(crate) log: bool,
    /// location of authorization errors in the GraphQL response
    pub(crate) response: ErrorLocation,
}

fn enable_log_errors() -> bool {
    true
}

#[apollo_configuration::configuration]
#[derive(Copy, PartialEq, Eq, Serialize)]
pub(crate) enum ErrorLocation {
    /// store authorization errors in the response errors
    #[config(default)]
    Errors,
    /// store authorization errors in the response extensions
    Extensions,
    /// do not add the authorization errors to the GraphQL response
    Disabled,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UnauthorizedPaths {
    pub(crate) paths: Vec<Path>,
    pub(crate) errors: ErrorConfig,
}

/// What [`AuthorizationPlugin::filter_query`] did to an operation.
pub(crate) enum FilterResult {
    /// The operation asks for nothing the request lacks authorization for.
    Unchanged,
    /// `document` is the operation with `paths` removed. Filtering can empty the
    /// document entirely, leaving no definitions.
    Filtered {
        paths: Vec<Path>,
        document: ast::Document,
    },
}

impl UnauthorizedPaths {
    pub(crate) fn log_unauthorized_paths(&self) {
        // nothing to do if we have no paths or we're not supposed to log
        if self.paths.is_empty() || !self.errors.log {
            return;
        }

        tracing::Span::current().in_scope(|| {
            let unauthorized_paths = self
                .paths
                .iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>();

            tracing::event!(tracing_core::Level::ERROR, unauthorized_query_paths = ?unauthorized_paths, "Authorization error",);
        })
    }

    pub(crate) fn update_response_with_unauthorized_path_errors(
        &self,
        response: &mut graphql::Response,
    ) {
        let unauthorized_path_errors = self.paths.iter().map(|path| {
            graphql::Error::builder()
                .message("Unauthorized field or type")
                .path(path.clone())
                .extension_code("UNAUTHORIZED_FIELD_OR_TYPE")
                .build()
        });

        match self.errors.response {
            ErrorLocation::Errors => {
                response.errors.extend(unauthorized_path_errors);
            }
            ErrorLocation::Extensions => {
                let serialized_auth_errors = unauthorized_path_errors
                    .map(|err| {
                        serde_json_bytes::to_value(err)
                            .expect("error serialization should not fail")
                    })
                    .collect();
                response
                    .extensions
                    .insert("authorizationErrors", Value::Array(serialized_auth_errors));
            }
            ErrorLocation::Disabled => {}
        }
    }
}

fn default_enable_directives() -> bool {
    true
}

pub(crate) struct AuthorizationPlugin {
    require_authentication: bool,
    reject_unauthorized: bool,
    directives_enabled: bool,
    supergraph_schema: ValidFederationSchema,
    directives: AccessControlDirectiveNames,
}

impl AuthorizationPlugin {
    pub(crate) fn enable_directives(configuration: &Configuration, schema: &Schema) -> bool {
        Self::configuration(configuration).directives.enabled
            && any_linked(
                &schema
                    .federation_supergraph()
                    .access_control_directive_names(),
            )
    }

    /// Returns a layer for the query parsing service that stores each parsed operation's
    /// authorization requirements on its document. It does nothing when authorization
    /// directives are disabled or the supergraph links none of them.
    pub(crate) fn authorization_requirements_layer(
        &self,
    ) -> OptionLayer<AuthorizationRequirementsLayer> {
        option_layer(self.directives_in_effect().then(|| {
            AuthorizationRequirementsLayer::new(
                self.supergraph_schema.clone(),
                self.directives.clone(),
            )
        }))
    }

    /// Returns the router-service layer that writes each operation's authorization
    /// requirements into the request context. It does nothing when authorization directives
    /// are disabled or the supergraph links none of them.
    pub(crate) fn extract_authorization_checks_layer(
        &self,
    ) -> OptionLayer<ExtractAuthorizationChecksLayer> {
        option_layer(
            self.directives_in_effect()
                .then_some(ExtractAuthorizationChecksLayer),
        )
    }

    /// Whether directives are enabled and the supergraph links at least one of them. Both
    /// layers above are provided under this one condition, so a document reaching the
    /// router-service layer always went through the requirements layer.
    fn directives_in_effect(&self) -> bool {
        self.directives_enabled && any_linked(&self.directives)
    }

    pub(crate) fn configuration(configuration: &Configuration) -> Conf {
        configuration
            .typed_plugin_config::<Conf>("apollo.authorization")
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn generate_cache_metadata(
        document: &ExecutableDocument,
        operation_name: Option<&str>,
        schema: &apollo_compiler::Schema,
        entity_query: bool,
        directives: &AccessControlDirectiveNames,
    ) -> CacheKeyMetadata {
        let mut is_authenticated = false;
        if let Some(directive_name) = &directives.authenticated {
            let mut visitor =
                AuthenticatedCheckVisitor::new(schema, document, entity_query, directive_name);
            // if this fails, the query is invalid and will fail at the query planning phase.
            // We do not return validation errors here for now because that would imply a huge
            // refactoring of telemetry and tests
            if traverse::document(&mut visitor, document, operation_name).is_ok() && visitor.found {
                is_authenticated = true;
            }
        }

        let mut scopes = Vec::new();
        if let Some(directive_name) = &directives.requires_scopes {
            let mut visitor =
                ScopeExtractionVisitor::new(schema, document, entity_query, directive_name);
            // if this fails, the query is invalid and will fail at the query planning phase.
            // We do not return validation errors here for now because that would imply a huge
            // refactoring of telemetry and tests
            if traverse::document(&mut visitor, document, operation_name).is_ok() {
                scopes = visitor.extracted_scopes.into_iter().collect();
            }
        }

        let mut policies: Vec<String> = Vec::new();
        if let Some(directive_name) = &directives.policy {
            let mut visitor =
                PolicyExtractionVisitor::new(schema, document, entity_query, directive_name);
            // if this fails, the query is invalid and will fail at the query planning phase.
            // We do not return validation errors here for now because that would imply a huge
            // refactoring of telemetry and tests
            if traverse::document(&mut visitor, document, operation_name).is_ok() {
                policies = visitor.extracted_policies.into_iter().collect();
            }
        }

        CacheKeyMetadata {
            is_authenticated,
            scopes,
            policies,
        }
    }

    pub(crate) fn update_cache_key(context: &Context) {
        let is_authenticated = authentication::has_authenticated_jwt(context);

        let request_scopes = authentication::jwt_scopes(context);
        let query_scopes = context.get_json_value(REQUIRED_SCOPES_KEY).and_then(|v| {
            v.as_array().map(|v| {
                v.iter()
                    .filter_map(|s| s.as_str().map(|s| s.to_string()))
                    .collect::<HashSet<_>>()
            })
        });

        let mut scopes = match (request_scopes, query_scopes) {
            (None, _) => vec![],
            (_, None) => vec![],
            (Some(req), Some(query)) => req.intersection(&query).cloned().collect(),
        };
        scopes.sort();

        let mut policies = context
            .get_json_value(REQUIRED_POLICIES_KEY)
            .and_then(|v| {
                v.as_object().map(|v| {
                    v.iter()
                        .filter_map(|(policy, result)| match result {
                            Value::Bool(true) => Some(policy.as_str().to_string()),
                            _ => None,
                        })
                        .collect::<Vec<String>>()
                })
            })
            .unwrap_or_default();
        policies.sort();

        context.extensions().with_lock(|lock| {
            lock.insert(CacheKeyMetadata {
                is_authenticated,
                scopes,
                policies,
            })
        });
    }

    pub(crate) fn intersect_cache_keys_subgraph(
        left: &CacheKeyMetadata,
        right: &CacheKeyMetadata,
    ) -> CacheKeyMetadata {
        CacheKeyMetadata {
            is_authenticated: left.is_authenticated && right.is_authenticated,
            scopes: left
                .scopes
                .iter()
                .collect::<HashSet<_>>()
                .intersection(&right.scopes.iter().collect::<HashSet<_>>())
                .map(|s| s.to_string())
                .collect(),
            policies: left
                .policies
                .iter()
                .collect::<HashSet<_>>()
                .intersection(&right.policies.iter().collect::<HashSet<_>>())
                .map(|s| s.to_string())
                .collect(),
        }
    }

    pub(crate) fn filter_query(
        configuration: &Conf,
        key: &QueryKey,
        schema: &Schema,
        directives: &AccessControlDirectiveNames,
    ) -> Result<FilterResult, QueryPlannerError> {
        let dry_run = configuration.directives.dry_run;

        // The filtered query will then be used
        // to generate selections for response formatting, to execute introspection and
        // generating a query plan

        // TODO: do we need to (re)parse here?
        let doc = ast::Document::parse(&key.filtered_query, "filtered_query")
            // Ignore parse errors: assume they’ve been handled elsewhere
            .unwrap_or_else(|invalid| invalid.partial);

        let is_authenticated = key.metadata.is_authenticated;
        let scopes = &key.metadata.scopes;
        let policies = &key.metadata.policies;

        let mut is_filtered = false;
        let mut unauthorized_paths: Vec<Path> = vec![];

        let filter_res =
            Self::authenticated_filter_query(schema, directives, dry_run, &doc, is_authenticated)?;

        let doc = match filter_res {
            None => doc,
            Some((filtered_doc, paths)) => {
                unauthorized_paths.extend(paths);

                // FIXME: consider only `filtered_doc.operations.get(key.operation_name)`?
                if filtered_doc.definitions.is_empty() {
                    return Ok(FilterResult::Filtered {
                        paths: unauthorized_paths,
                        document: filtered_doc,
                    });
                }

                is_filtered = true;

                filtered_doc
            }
        };

        let filter_res = Self::scopes_filter_query(schema, directives, dry_run, &doc, scopes)?;

        let doc = match filter_res {
            None => doc,
            Some((filtered_doc, paths)) => {
                unauthorized_paths.extend(paths);

                // FIXME: consider only `filtered_doc.operations.get(key.operation_name)`?
                if filtered_doc.definitions.is_empty() {
                    return Ok(FilterResult::Filtered {
                        paths: unauthorized_paths,
                        document: filtered_doc,
                    });
                }

                is_filtered = true;

                filtered_doc
            }
        };

        let filter_res = Self::policies_filter_query(schema, directives, dry_run, &doc, policies)?;

        let doc = match filter_res {
            None => doc,
            Some((filtered_doc, paths)) => {
                unauthorized_paths.extend(paths);

                // FIXME: consider only `filtered_doc.operations.get(key.operation_name)`?
                if filtered_doc.definitions.is_empty() {
                    return Ok(FilterResult::Filtered {
                        paths: unauthorized_paths,
                        document: filtered_doc,
                    });
                }

                is_filtered = true;

                filtered_doc
            }
        };

        if is_filtered {
            Ok(FilterResult::Filtered {
                paths: unauthorized_paths,
                document: doc,
            })
        } else {
            Ok(FilterResult::Unchanged)
        }
    }

    fn authenticated_filter_query(
        schema: &Schema,
        directives: &AccessControlDirectiveNames,
        dry_run: bool,
        doc: &ast::Document,
        is_authenticated: bool,
    ) -> Result<Option<(ast::Document, Vec<Path>)>, QueryPlannerError> {
        if let Some(directive_name) = &directives.authenticated {
            let mut visitor = AuthenticatedVisitor::new(
                schema.supergraph_schema(),
                &schema.implementers_map,
                dry_run,
                directive_name,
            );
            let modified_query = transform::document(&mut visitor, doc)
                .map_err(|e| SpecError::TransformError(e.to_string()))?;

            if visitor.query_requires_authentication {
                if is_authenticated {
                    tracing::debug!(
                        "the query contains @authenticated, the request is authenticated, keeping the query"
                    );
                    Ok(None)
                } else {
                    tracing::debug!(
                        "the query contains @authenticated, modified query:\n{modified_query}\nunauthorized paths: {:?}",
                        visitor
                            .unauthorized_paths
                            .iter()
                            .map(|path| path.to_string())
                            .collect::<Vec<_>>()
                    );

                    Ok(Some((modified_query, visitor.unauthorized_paths)))
                }
            } else {
                tracing::debug!("the query does not contain @authenticated");
                Ok(None)
            }
        } else {
            tracing::debug!("the schema does not contain @authenticated");
            Ok(None)
        }
    }

    fn scopes_filter_query(
        schema: &Schema,
        directives: &AccessControlDirectiveNames,
        dry_run: bool,
        doc: &ast::Document,
        scopes: &[String],
    ) -> Result<Option<(ast::Document, Vec<Path>)>, QueryPlannerError> {
        if let Some(directive_name) = &directives.requires_scopes {
            let mut visitor = ScopeFilteringVisitor::new(
                schema.supergraph_schema(),
                &schema.implementers_map,
                scopes.iter().cloned().collect(),
                dry_run,
                directive_name,
            );
            let modified_query = transform::document(&mut visitor, doc)
                .map_err(|e| SpecError::TransformError(e.to_string()))?;
            if visitor.query_requires_scopes {
                tracing::debug!(
                    "the query required scopes, the requests present scopes: {scopes:?}, modified query:\n{modified_query}\nunauthorized paths: {:?}",
                    visitor
                        .unauthorized_paths
                        .iter()
                        .map(|path| path.to_string())
                        .collect::<Vec<_>>()
                );
                Ok(Some((modified_query, visitor.unauthorized_paths)))
            } else {
                tracing::debug!("the query does not require scopes");
                Ok(None)
            }
        } else {
            tracing::debug!("the schema does not contain @requiresScopes");
            Ok(None)
        }
    }

    fn policies_filter_query(
        schema: &Schema,
        directives: &AccessControlDirectiveNames,
        dry_run: bool,

        doc: &ast::Document,
        policies: &[String],
    ) -> Result<Option<(ast::Document, Vec<Path>)>, QueryPlannerError> {
        if let Some(directive_name) = &directives.policy {
            let mut visitor = PolicyFilteringVisitor::new(
                schema.supergraph_schema(),
                &schema.implementers_map,
                policies.iter().cloned().collect(),
                dry_run,
                directive_name,
            );
            let modified_query = transform::document(&mut visitor, doc)
                .map_err(|e| SpecError::TransformError(e.to_string()))?;

            if visitor.query_requires_policies {
                tracing::debug!(
                    "the query required policies, the requests present policies: {policies:?}, modified query:\n{modified_query}\nunauthorized paths: {:?}",
                    visitor
                        .unauthorized_paths
                        .iter()
                        .map(|path| path.to_string())
                        .collect::<Vec<_>>()
                );
                Ok(Some((modified_query, visitor.unauthorized_paths)))
            } else {
                tracing::debug!("the query does not require policies");
                Ok(None)
            }
        } else {
            tracing::debug!("the schema does not contain @policy");
            Ok(None)
        }
    }
}

#[async_trait::async_trait]
impl PluginPrivate for AuthorizationPlugin {
    type Config = Conf;
    type State = ();

    fn licensed_features(
        config: &Self::Config,
        supergraph: &apollo_federation::Supergraph,
    ) -> Vec<LicensedSetting> {
        let mut settings = Vec::new();
        if config.require_authentication {
            settings.push(LicensedSetting {
                feature: AllowedFeature::Authorization,
                path: "authorization.require_authentication",
            });
        }
        // The directives are enforced only when enabled and the supergraph links one of them.
        if config.directives.enabled && any_linked(&supergraph.access_control_directive_names()) {
            settings.push(LicensedSetting {
                feature: AllowedFeature::Authorization,
                path: "authorization.directives.enabled",
            });
        }
        settings
    }

    async fn new(init: PluginInit<Self::Config>, _state: Arc<()>) -> Result<Self, BoxError> {
        Ok(AuthorizationPlugin {
            require_authentication: init.config.require_authentication,
            reject_unauthorized: init.config.directives.reject_unauthorized,
            directives_enabled: init.config.directives.enabled,
            directives: init.supergraph.access_control_directive_names(),
            supergraph_schema: init.supergraph.schema,
        })
    }

    fn supergraph_service(
        &self,
        service: supergraph::BoxCloneService,
    ) -> supergraph::BoxCloneService {
        if self.require_authentication {
            ServiceBuilder::new()
                .checkpoint(move |request: supergraph::Request| {
                    // Whether to reject unauthenticated requests is an authorization policy,
                    // same as `@authenticated`/`@requiresScopes`/`@policy` — authentication only
                    // verifies tokens, it doesn't decide this.
                    if authentication::has_authenticated_jwt(&request.context) {
                        Ok(ControlFlow::Continue(request))
                    } else {
                        tracing::error!("rejecting unauthenticated request");
                        let response = supergraph::Response::error_builder()
                            .error(
                                graphql::Error::builder()
                                    .message("unauthenticated".to_string())
                                    .extension_code("AUTH_ERROR")
                                    .build(),
                            )
                            .status_code(StatusCode::UNAUTHORIZED)
                            .context(request.context)
                            .build()?;
                        Ok(ControlFlow::Break(response))
                    }
                })
                .service(service)
                .boxed_clone()
        } else {
            service
        }
    }

    fn execution_service(&self, service: execution::BoxCloneService) -> execution::BoxCloneService {
        // Only directive filtering records unauthorized paths, and only the extract checks layer
        // sets the context keys counted below.
        if !self.directives_in_effect() {
            return service;
        }
        let reject_unauthorized = self.reject_unauthorized;

        ServiceBuilder::new()
            // Ahead of the counter below, so a refused operation stays uncounted.
            .checkpoint(move |request: execution::Request| {
                if reject_unauthorized && !request.query_plan.query.unauthorized.paths.is_empty() {
                    let unauthorized = request.query_plan.query.unauthorized.clone();
                    unauthorized.log_unauthorized_paths();

                    // We knowingly build an invalid response here. Execution was prevented,
                    // so we should respond with a request error and no data. Instead, we're
                    // responding with execution errors and a fake/incorrect `data: null`. We
                    // maintain backwards compatibility for the time being.
                    // Tracked in ROUTER-2063.
                    let mut response = graphql::Response::builder().data(Value::Null).build();
                    unauthorized.update_response_with_unauthorized_path_errors(&mut response);

                    return Ok(ControlFlow::Break(
                        execution::Response::new_from_graphql_response(response, request.context),
                    ));
                }

                Ok(ControlFlow::Continue(request))
            })
            .map_request(|request: execution::Request| {
                let filtered = !request.query_plan.query.unauthorized.paths.is_empty();
                let needs_authenticated = request.context.contains_key(AUTHENTICATION_REQUIRED_KEY);
                let needs_requires_scopes = request.context.contains_key(REQUIRED_SCOPES_KEY);

                if needs_authenticated || needs_requires_scopes {
                    u64_counter!(
                        "apollo.router.operations.authorization",
                        "Number of subgraph requests requiring authorization",
                        1,
                        authorization.filtered = filtered,
                        authorization.needs_authenticated = needs_authenticated,
                        authorization.needs_requires_scopes = needs_requires_scopes
                    );
                }

                request
            })
            .service(service)
            .boxed_clone()
    }
}

// This macro allows us to use it in our plugin registry!
// register_plugin takes a group name, and a plugin name.
//
// In order to keep the plugin names consistent,
// we use using the `Reverse domain name notation`
// Authorization directives are enforced without an `authorization:` section, so the plugin that
// provides their layers must exist without one too.
register_private_plugin!("apollo", "authorization", AuthorizationPlugin, mandatory);

#[cfg(test)]
mod tests;
