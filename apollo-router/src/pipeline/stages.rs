//! The assemble phase of [`build_pipeline`](super::build_pipeline): the construction-time
//! tower stack for each pipeline stage, built infallibly from acquired resources.

use std::collections::HashMap;
use std::sync::Arc;

use apollo_federation::query_plan::query_planner::QueryPlanner;
use indexmap::IndexMap;
use tower::BoxError;
use tower::Service;
use tower::ServiceBuilder;
use tower::ServiceExt;

use super::acquire::HttpClientInputsMaps;
use crate::Configuration;
use crate::apollo_studio_interop::extended_references_layer::ExtendedReferencesLayer;
use crate::batching::BatchQueryPlanAnalysisLayer;
use crate::batching::JoinBatchRequestsLayer;
use crate::batching::SplitBatchRequestLayer;
use crate::cache::DeduplicatingCache;
use crate::cache::redis::RedisCacheStorage;
use crate::introspection;
use crate::introspection::IntrospectionService;
use crate::layers::DEFAULT_BUFFER_SIZE;
use crate::layers::InternalServiceBuilderExt as _;
use crate::layers::ServiceBuilderExt as _;
use crate::layers::unconstrained_buffer::UnconstrainedBuffer;
use crate::plugins::authorization::AuthorizationPlugin;
use crate::plugins::authorization::extract_authorization_checks_layer::ExtractAuthorizationChecksLayer;
use crate::plugins::circuit_breaker::CircuitBreaker;
use crate::plugins::connectors::request_limit::RequestLimitLayer;
use crate::plugins::connectors::tracing::connect_spec_version_instrument;
use crate::plugins::headers::Headers;
use crate::plugins::include_subgraph_errors::IncludeSubgraphErrors;
use crate::plugins::limits::operation_limits_layer::EnforceOperationLimitsLayer;
use crate::plugins::limits::response_size_limit::SubgraphResponseSizeLimitLayer;
use crate::plugins::subscription::APOLLO_SUBSCRIPTION_PLUGIN;
use crate::plugins::subscription::Subscription;
use crate::plugins::subscription::SubscriptionConfig;
use crate::plugins::subscription::SubscriptionExecutionLayer;
use crate::plugins::subscription::subgraph::SubscriptionSubgraphLayer;
use crate::plugins::telemetry::Telemetry;
use crate::plugins::telemetry::config::ApolloMetricsReferenceMode;
use crate::plugins::telemetry::config::Conf as TelemetryConfig;
use crate::plugins::traffic_shaping::ShapingTarget;
use crate::plugins::traffic_shaping::TrafficShaping;
use crate::query_planner::CachingQueryPlanner;
use crate::query_planner::QueryPlanCache;
use crate::query_planner::QueryPlannerService;
use crate::query_planner::SubgraphSchemas;
use crate::query_planner::warmup;
use crate::services::Plugins;
use crate::services::SubgraphService;
use crate::services::SubgraphServices;
use crate::services::connector::request_service::ConnectorRequestService;
use crate::services::connector::request_service::ConnectorRequestServices;
use crate::services::connector_service::ConnectorService;
use crate::services::connector_service::ConnectorServices;
use crate::services::execution;
use crate::services::execution::service::ExecutionService;
use crate::services::fetch_service::FetchService;
use crate::services::http;
use crate::services::http::HttpClientService;
use crate::services::http::service::HttpClientInputs;
use crate::services::layers::allow_only_http_post_mutations::AllowOnlyHttpPostMutationsLayer;
use crate::services::layers::apq::APQExpander;
use crate::services::layers::apq::subgraph::SubgraphApqLayer;
use crate::services::layers::content_negotiation;
use crate::services::layers::persisted_queries::EnforceSafelistLayer;
use crate::services::layers::persisted_queries::ExpandIdsLayer;
use crate::services::layers::persisted_queries::PersistedQueryExpander;
use crate::services::layers::static_page::StaticPageLayer;
use crate::services::query_parsing;
use crate::services::query_parsing::cache::QueryParsingCacheLayer;
use crate::services::query_parsing::recursive_selections_limit::LimitRecursiveSelectionLayer;
use crate::services::query_parsing::service::QueryParsingService;
use crate::services::query_planner;
use crate::services::router;
use crate::services::router::parse_query::ParseQueryLayer;
use crate::services::router::service::DisplayRouterRequestLayer;
use crate::services::router::service::RouterToSupergraphRequestLayer;
use crate::services::router::tower_compat::APQCachingLayer;
use crate::services::subgraph;
use crate::services::subgraph::service::BufferedSubgraphService;
use crate::services::supergraph;
use crate::services::supergraph::service::SupergraphService;
use crate::spec::Schema;

/// Builds the query-plan cache around a pre-connected Redis client and registers its
/// gauges.
pub(crate) fn build_query_plan_cache(
    configuration: &Configuration,
    redis: Option<RedisCacheStorage>,
) -> QueryPlanCache {
    Arc::new(DeduplicatingCache::with_capacity(
        configuration
            .supergraph
            .query_planning
            .cache
            .in_memory
            .limit,
        redis,
        "query planner",
    ))
}

/// Builds the APQ expander around a pre-connected Redis client and registers its cache
/// gauges. When APQ is disabled the expander rejects persisted-query hashes instead.
pub(crate) fn build_apq_expander(
    configuration: &Configuration,
    redis: Option<RedisCacheStorage>,
) -> APQExpander {
    if configuration.apq.enabled {
        APQExpander::with_cache(DeduplicatingCache::with_capacity(
            configuration.apq.router.cache.in_memory.limit,
            redis,
            "APQ",
        ))
    } else {
        APQExpander::disabled()
    }
}

/// Builds the query planner service around the acquired federation planner, wrapped in
/// the query-plan cache.
pub(crate) fn build_query_planner_service(
    schema: Arc<Schema>,
    configuration: Arc<Configuration>,
    planner: Arc<QueryPlanner>,
    subgraph_schemas: Arc<SubgraphSchemas>,
    query_plan_cache: QueryPlanCache,
) -> query_planner::CacheBoxCloneService {
    let query_planner_service =
        QueryPlannerService::new(schema.clone(), configuration.clone(), planner);
    CachingQueryPlanner::new(
        query_planner_service,
        schema,
        subgraph_schemas,
        &configuration,
        query_plan_cache,
    )
    .boxed_clone()
}

/// Builds the HTTP client service stack for one target around the [`HttpClientService`]
/// built from `inputs`.
///
/// `name` is the subgraph name — for a connector source's client, the name of the
/// subgraph that owns the source — and is what the plugin hook receives.
pub(crate) fn build_http_client_service(
    name: &str,
    inputs: HttpClientInputs,
    plugins: Arc<Plugins>,
) -> http::BoxCloneService {
    ServiceBuilder::new()
        .layer(JoinBatchRequestsLayer::new(name))
        .layer(SubgraphResponseSizeLimitLayer::new(name))
        .apply_plugin_layer(&plugins, Telemetry::overhead_subgraph_request_timing_layer)
        .apply_plugin_layer(&plugins, Telemetry::instrument_http_client_layer)
        .apply_plugin_layer(&plugins, Telemetry::custom_instrument_http_client_layer)
        .rust_plugins(plugins, |plugin, service| {
            plugin.http_client_service(name, service)
        })
        .service(HttpClientService::new(inputs))
        .boxed_clone()
}

/// Builds HTTP client services from parsed client inputs, keyed like
/// [`HttpClientInputsMaps`].
pub(crate) fn build_http_services(
    client_inputs: HttpClientInputsMaps,
    plugins: &Arc<Plugins>,
) -> (
    IndexMap<String, http::BoxCloneService>,
    IndexMap<String, http::BoxCloneService>,
) {
    let HttpClientInputsMaps {
        subgraphs: subgraph_inputs,
        connectors: connector_inputs,
    } = client_inputs;
    let subgraph_services = subgraph_inputs
        .into_iter()
        .map(|(name, inputs)| {
            let service = build_http_client_service(&name, inputs, plugins.clone());
            (name, service)
        })
        .collect();
    let connector_services = connector_inputs
        .into_iter()
        .map(|(source, inputs)| {
            // source_config_key() format is "{subgraph_name}.{source_or_synthetic}"; the
            // http_client_service plugin hook receives the subgraph name, not the source key.
            let subgraph_name = source.split('.').next().unwrap_or(&source);
            let service = build_http_client_service(subgraph_name, inputs, plugins.clone());
            (source, service)
        })
        .collect();
    (subgraph_services, connector_services)
}

/// Builds the full service stack for one subgraph around its HTTP client.
pub(crate) fn build_subgraph_service(
    name: &str,
    http_service: http::BoxCloneService,
    plugins: &Arc<Plugins>,
    configuration: &Configuration,
) -> BufferedSubgraphService {
    let subscription_config = subscription_plugin_config(plugins).map(Arc::new);
    let apq_enabled = configuration.apq.subgraph.get(name).enabled;

    let transport = ServiceBuilder::new()
        .layer(SubscriptionSubgraphLayer::new(
            configuration.notify.clone(),
            subscription_config,
            Arc::from(name),
        ))
        .layer(SubgraphApqLayer::new(apq_enabled))
        .layer(content_negotiation::SubgraphContentNegotiationLayer::default())
        .service(SubgraphService::new(name, http_service));
    wrap_subgraph_service(name, transport, plugins)
}

/// Builds every layer of one subgraph's stack above `transport`, the service that sends the
/// request. Tests put a mock here so it sits beneath every hook and every shaping layer, as the
/// subgraph does.
pub(crate) fn wrap_subgraph_service<S>(
    name: &str,
    transport: S,
    plugins: &Arc<Plugins>,
) -> BufferedSubgraphService
where
    S: Service<subgraph::Request, Response = subgraph::Response, Error = BoxError>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    // Box *inside* the buffer, as [`build_connector_request_services`] does: it erases the
    // stack's type without a second box on the way out of [`SubgraphServices::get`], which
    // runs once per fetch node per request.
    let service = ServiceBuilder::new()
        .apply_required_plugin_layer(plugins, |p: &IncludeSubgraphErrors| {
            p.tag_errors_with_subgraph_name_layer(Arc::from(name))
        })
        .apply_required_plugin_layer(plugins, |h: &Headers| h.subgraph_headers_layer(name))
        .apply_plugin_layer(plugins, Telemetry::instrument_subgraph_layer)
        .apply_plugin_layer(plugins, Telemetry::subgraph_ftv1_layer)
        // Traffic shaping runs outside every plugin hook and inside telemetry, which records
        // what it rejects. The `admission` module in traffic shaping explains the order of this
        // buffer and the three layers after it. The buffer is placed even without shaping
        // configuration: the rate limit can't be cloned, and the telemetry layers need a
        // service they can clone. The timeout answers its own errors, so it doesn't depend on
        // the layers above it.
        .buffered()
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.subgraph_error_response_layer(name)
        })
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.load_shed_layer(ShapingTarget::Subgraph(name))
        })
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.rate_limit_layer(ShapingTarget::Subgraph(name))
        })
        // The circuit judges execution, never admission: what admission turns away never
        // reaches it, and the timeout and every plugin hook are beneath it, so an expired
        // timeout or a failing coprocessor counts against the subgraph.
        .apply_plugin_layer(plugins, |c: &CircuitBreaker| c.subgraph_circuit_layer(name))
        // The timeout bounds the plugins and the call beneath it.
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| t.subgraph_timeout_layer(name))
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.subgraph_compression_layer(name)
        })
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.subgraph_backpressure_buffer_layer(name)
        })
        .rust_plugins(plugins.clone(), |plugin, service| {
            plugin.subgraph_service(name, service)
        })
        // Extensibility layers like Rhai, coprocessors, and user plugins can add headers that
        // make subgraph requests unsafe to combine, such as auth headers. Deduplication only
        // runs after they have completed, so its key covers what the subgraph receives.
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.subgraph_deduplication_layer(name)
        })
        .service(transport)
        .boxed_clone();

    // We apply the buffered() here separately so it works on an inner BoxCloneService, which makes
    // the type easier to name
    ServiceBuilder::new().buffered().service(service)
}

/// Builds the full service stack for every subgraph, keyed by subgraph name.
pub(crate) fn build_subgraph_services(
    http_services: IndexMap<String, http::BoxCloneService>,
    plugins: &Arc<Plugins>,
    configuration: &Configuration,
) -> SubgraphServices {
    let mut map = HashMap::with_capacity(http_services.len());
    for (name, http_service) in http_services.into_iter() {
        let service = build_subgraph_service(&name, http_service, plugins, configuration);
        map.insert(name, service);
    }
    SubgraphServices {
        services: Arc::new(map),
    }
}

/// Builds the request service stack for each connector source, keyed by
/// `source_config_key()`.
pub(crate) fn build_connector_request_services(
    connector_http_services: IndexMap<String, http::BoxCloneService>,
    plugins: &Arc<Plugins>,
) -> ConnectorRequestServices {
    let mut map = HashMap::with_capacity(connector_http_services.len());
    for (source, http_client) in connector_http_services.into_iter() {
        // One buffer per connector source provides per-source backpressure and lets
        // every clone from [`ConnectorRequestServices::get`] share this stack (mirrors
        // the per-subgraph buffer in [`build_subgraph_service`]).
        let service = UnconstrainedBuffer::new(
            ServiceBuilder::new()
                .apply_required_plugin_layer(plugins, |h: &Headers| {
                    h.connector_headers_layer(&source)
                })
                .apply_plugin_layer(plugins, Telemetry::instrument_connector_layer)
                .buffered()
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.connector_source_error_response_layer(&source)
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.load_shed_layer(ShapingTarget::ConnectorSource(&source))
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.rate_limit_layer(ShapingTarget::ConnectorSource(&source))
                })
                // The operation's `max_requests` is admission too: a request over it is never sent,
                // so no plugin hook sees it.
                .layer(RequestLimitLayer)
                .apply_plugin_layer(plugins, |c: &CircuitBreaker| {
                    c.connector_source_circuit_layer(&source)
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.connector_source_timeout_layer(&source)
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.connector_source_compression_layer(&source)
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.connector_source_backpressure_buffer_layer(&source)
                })
                .rust_plugins(plugins.clone(), |plugin, service| {
                    plugin.connector_request_service(service, source.clone())
                })
                .service(ConnectorRequestService { http_client }.boxed_clone())
                .boxed_clone(),
            DEFAULT_BUFFER_SIZE,
        );
        map.insert(source, service);
    }

    ConnectorRequestServices {
        services: Arc::new(map),
    }
}

/// Builds a [`ConnectorService`] for each of the schema's connectors, keyed by the
/// connector's service name.
fn build_connector_services(
    schema: Arc<Schema>,
    subgraph_schemas: Arc<SubgraphSchemas>,
    subscription_config: Option<SubscriptionConfig>,
    connector_request_services: ConnectorRequestServices,
) -> ConnectorServices {
    let connectors_by_service_name = schema
        .connectors
        .as_ref()
        .map(|c| c.by_service_name.clone())
        .unwrap_or_default();

    let mut services = HashMap::with_capacity(connectors_by_service_name.len());
    for (service_name, connector) in connectors_by_service_name.iter() {
        let connector_request_service =
            connector_request_services.get(connector.source_config_key());

        let service = ConnectorService {
            _schema: schema.clone(),
            _subgraph_schemas: subgraph_schemas.clone(),
            _subscription_config: subscription_config.clone(),
            connector: connector.clone(),
            connector_request_service,
        };
        services.insert(
            service_name.to_string(),
            UnconstrainedBuffer::new(service.boxed_clone(), DEFAULT_BUFFER_SIZE),
        );
    }

    ConnectorServices {
        connectors_by_service_name,
        _connect_spec_version_instrument: connect_spec_version_instrument(
            schema.connectors.as_ref(),
        ),
        services: Arc::new(services),
    }
}

/// The subscription plugin's configuration, when the plugin is installed.
fn subscription_plugin_config(plugins: &Plugins) -> Option<SubscriptionConfig> {
    plugins
        .iter()
        .find(|i| i.0.as_str() == APOLLO_SUBSCRIPTION_PLUGIN)
        .and_then(|plugin| (*plugin.1).as_any().downcast_ref::<Subscription>())
        .map(|p| p.config.clone())
}

/// Build a query parsing service with in-memory caching.
///
/// The cache size is the same as the query plan cache size.
pub(crate) fn build_query_parsing_service(
    schema: Arc<Schema>,
    configuration: Arc<Configuration>,
) -> query_parsing::BoxCloneService {
    let cache_limit = configuration
        .supergraph
        .query_planning
        .cache
        .in_memory
        .limit;
    let max_recursive_selections = configuration.limits.router.max_recursive_selections;
    let warn_only = configuration.limits.router.warn_only;

    ServiceBuilder::new()
        .layer(QueryParsingCacheLayer::new(cache_limit))
        .layer(LimitRecursiveSelectionLayer::new(
            max_recursive_selections,
            warn_only,
        ))
        .service(QueryParsingService::new(schema, configuration))
        .boxed_clone()
}

/// Builds the supergraph service and the execution service it dispatches to.
pub(crate) fn build_supergraph_pipeline(
    query_planner_service: query_planner::CacheBoxCloneService,
    schema: Arc<Schema>,
    subgraph_schemas: Arc<SubgraphSchemas>,
    configuration: Arc<Configuration>,
    plugins: Arc<Plugins>,
    subgraph_services: SubgraphServices,
    connector_http_services: IndexMap<String, http::BoxCloneService>,
) -> supergraph::BoxCloneService {
    let introspection_service = introspection::introspection_service(&configuration);

    let execution_service = build_execution_service(
        schema.clone(),
        subgraph_schemas,
        plugins.clone(),
        subgraph_services,
        connector_http_services,
        configuration.clone(),
    );

    build_supergraph_service(
        query_planner_service,
        execution_service,
        introspection_service,
        schema,
        &configuration,
        plugins,
    )
}

/// Builds the execution service stack, which executes query plans by dispatching their
/// fetch nodes to subgraphs and connectors.
fn build_execution_service(
    schema: Arc<Schema>,
    subgraph_schemas: Arc<SubgraphSchemas>,
    plugins: Arc<Plugins>,
    subgraph_services: SubgraphServices,
    connector_http_services: IndexMap<String, http::BoxCloneService>,
    configuration: Arc<Configuration>,
) -> execution::BoxCloneService {
    let subscription_plugin_conf = subscription_plugin_config(&plugins);

    let connector_services = build_connector_services(
        schema.clone(),
        subgraph_schemas.clone(),
        subscription_plugin_conf.clone(),
        build_connector_request_services(connector_http_services, &plugins),
    );

    let fetch_service = FetchService::new(
        schema.clone(),
        subgraph_schemas.clone(),
        Arc::new(subgraph_services),
        Arc::new(connector_services),
        subscription_plugin_conf.clone(),
        Arc::new(configuration.experimental_hoist_orphan_errors.clone()),
    );

    let apollo_telemetry_conf = plugins
        .iter()
        .find(|i| i.0.as_str() == "apollo.telemetry")
        .and_then(|plugin| (*plugin.1).as_any().downcast_ref::<Telemetry>())
        .map(|t| t.config.apollo.clone());

    ServiceBuilder::new()
        .layer(BatchQueryPlanAnalysisLayer::new())
        .layer(SubscriptionExecutionLayer::new(
            configuration.notify.clone(),
        ))
        .apply_plugin_layer(&plugins, Telemetry::instrument_execution_layer)
        .rust_plugins(plugins.clone(), |plugin, service| {
            plugin.execution_service(service)
        })
        .service(
            ExecutionService {
                schema,
                fetch_service,
                subscription_config: subscription_plugin_conf,
                subgraph_schemas,
                apollo_telemetry_config: apollo_telemetry_conf,
                configuration,
            }
            .boxed_clone(),
        )
        .boxed_clone()
}

/// Builds the supergraph service stack, which plans GraphQL requests and dispatches
/// them to the execution service.
fn build_supergraph_service(
    query_planner_service: query_planner::CacheBoxCloneService,
    execution_service: execution::BoxCloneService,
    introspection_service: IntrospectionService,
    schema: Arc<Schema>,
    configuration: &Configuration,
    plugins: Arc<Plugins>,
) -> supergraph::BoxCloneService {
    let supergraph_service = SupergraphService::builder()
        .query_planner_service(query_planner_service)
        .execution_service(execution_service)
        .introspection_service(introspection_service)
        .schema(schema)
        .strict_variable_validation(configuration.supergraph.strict_variable_validation)
        .build();

    ServiceBuilder::new()
        .layer(content_negotiation::SupergraphContentNegotiationLayer::default())
        .layer(crate::compute_job::ComputeJobMetricsLayer::new())
        .apply_required_plugin_layer(
            &plugins,
            IncludeSubgraphErrors::redact_subgraph_errors_layer,
        )
        .apply_plugin_layer(&plugins, Telemetry::instrument_supergraph_layer)
        .rust_plugins(plugins, |plugin, service| {
            plugin.supergraph_service(service)
        })
        .layer(AllowOnlyHttpPostMutationsLayer::default())
        .layer(EnforceOperationLimitsLayer::new(
            &configuration.limits.router,
        ))
        .service(supergraph_service)
}

/// Builds the router service stack, which turns HTTP requests into GraphQL requests
/// and dispatches them to the supergraph service.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_router_service(
    supergraph_service: supergraph::BoxCloneService,
    apq_expander: APQExpander,
    persisted_queries: Arc<PersistedQueryExpander>,
    query_parsing_service: query_parsing::BoxCloneService,
    schema: Arc<Schema>,
    configuration: &Configuration,
    plugins: Arc<Plugins>,
) -> router::BoxCloneService {
    let enable_authorization_directives =
        AuthorizationPlugin::enable_directives(configuration, &schema);
    let extended_references = matches!(
        TelemetryConfig::metrics_reference_mode(configuration),
        ApolloMetricsReferenceMode::Extended
    );

    ServiceBuilder::new()
        .layer(StaticPageLayer::new(configuration))
        .apply_required_plugin_layer(&plugins, Headers::router_masking_layer)
        .apply_plugin_layer(&plugins, Telemetry::allocation_metrics_layer)
        .apply_plugin_layer(&plugins, Telemetry::instrument_router_layer)
        .rust_plugins(plugins, |plugin, service| plugin.router_service(service))
        .layer(content_negotiation::RouterContentNegotiationLayer::default())
        .layer(DisplayRouterRequestLayer)
        .layer(SplitBatchRequestLayer::new(configuration.batching.clone()))
        .layer(RouterToSupergraphRequestLayer)
        .layer(ExpandIdsLayer::new(persisted_queries.clone()))
        .layer(APQCachingLayer::new(Arc::new(apq_expander)))
        .layer(ParseQueryLayer::new(
            query_parsing_service,
            configuration.supergraph.redact_query_validation_errors,
        ))
        .option_layer(
            enable_authorization_directives
                .then(|| ExtractAuthorizationChecksLayer::new(schema.clone())),
        )
        .option_layer(extended_references.then(|| ExtendedReferencesLayer::new(schema)))
        .layer(EnforceSafelistLayer::new(persisted_queries))
        .service(supergraph_service)
        .boxed_clone()
}

/// Assembles the query-plan warm-up service: parses each warm-up query, feeds it to the
/// caching query planner to populate the plan cache, and discards the responses.
pub(crate) fn build_warmup_service(
    query_parsing_service: query_parsing::BoxCloneService,
    caching_query_planner: query_planner::CacheBoxCloneService,
) -> warmup::BoxCloneService {
    ServiceBuilder::new()
        .layer(warmup::WarmupParseQueryLayer::new(query_parsing_service))
        .map_response(drop) // Ignore response
        .service(caching_query_planner)
        .boxed_clone()
}
