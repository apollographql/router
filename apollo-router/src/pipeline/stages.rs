//! The assemble phase of [`build_pipeline`](super::build_pipeline): the construction-time
//! tower stack for each pipeline stage, built infallibly from acquired resources.

use std::collections::HashMap;
use std::sync::Arc;

use apollo_cache_memory::InMemoryConfig;
use apollo_federation::query_plan::query_planner::QueryPlanner;
use indexmap::IndexMap;
use tower::BoxError;
use tower::Service;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tower::layer::LayerFn;
use tower::layer::layer_fn;
use tower::util::BoxCloneService;
use tower::util::BoxService;

use super::acquire::HttpClientInputsMaps;
use crate::Configuration;
use crate::apollo_studio_interop::extended_references_layer::ExtendedReferencesLayer;
use crate::cache::DeduplicatingCache;
use crate::cache::redis::RedisCacheStorage;
use crate::introspection;
use crate::introspection::IntrospectionService;
use crate::layers::DEFAULT_BUFFER_SIZE;
use crate::layers::InternalServiceBuilderExt as _;
use crate::layers::ServiceBuilderExt as _;
use crate::layers::unconstrained_buffer::UnconstrainedBuffer;
use crate::plugins::authorization::AuthorizationPlugin;
use crate::plugins::batching::BatchingPlugin;
use crate::plugins::circuit_breaker::CircuitBreaker;
use crate::plugins::connectors::mcp_session;
use crate::plugins::connectors::mcp_session::McpSessionLayer;
use crate::plugins::connectors::request_limit::RequestLimitLayer;
use crate::plugins::connectors::tracing::connect_mcp_instrument;
use crate::plugins::connectors::tracing::connect_spec_version_instrument;
use crate::plugins::connectors::tracing::connect_stream_mode_instrument;
use crate::plugins::connectors::tracing::connector_subscriptions_instrument;
use crate::plugins::headers::Headers;
use crate::plugins::include_subgraph_errors::IncludeSubgraphErrors;
use crate::plugins::limits::LimitsPlugin;
use crate::plugins::subscription::APOLLO_SUBSCRIPTION_PLUGIN;
use crate::plugins::subscription::Subscription;
use crate::plugins::subscription::SubscriptionConfig;
use crate::plugins::subscription::SubscriptionExecutionLayer;
use crate::plugins::subscription::subgraph::SubscriptionSubgraphLayer;
use crate::plugins::telemetry::Telemetry;
use crate::plugins::telemetry::config::ApolloMetricsReferenceMode;
use crate::plugins::telemetry::config::Conf as TelemetryConfig;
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

/// What an HTTP client calls, and so whose settings it uses.
#[derive(Clone, Debug)]
pub(crate) enum HttpClientTarget {
    /// A subgraph, by name.
    Subgraph(Arc<str>),
    /// A connector source, keyed by `<subgraph name>.<source name>`.
    ConnectorSource(Arc<str>),
}

impl HttpClientTarget {
    /// The name of the subgraph this target belongs to: the subgraph itself, or the subgraph
    /// that owns the connector source.
    fn subgraph_name(&self) -> &str {
        match self {
            Self::Subgraph(name) => name,
            Self::ConnectorSource(source) => source.split('.').next().unwrap_or(source),
        }
    }
}

/// Builds the HTTP client service stack for `target` around the [`HttpClientService`] built from `inputs`.
///
/// `mcp_sessions` is set for a connector source configured to hold MCP sessions. It goes
/// innermost, so it sees requests exactly as they are sent.
pub(crate) fn build_http_client_service(
    target: HttpClientTarget,
    inputs: HttpClientInputs,
    plugins: Arc<Plugins>,
    mcp_sessions: Option<McpSessionLayer>,
) -> http::BoxCloneService {
    let name = target.subgraph_name();
    ServiceBuilder::new()
        .apply_required_plugin_layer(&plugins, |b: &BatchingPlugin| {
            b.join_batch_requests_layer(name)
        })
        .apply_required_plugin_layer(&plugins, |l: &LimitsPlugin| {
            l.response_size_limit_layer(&target)
        })
        .apply_plugin_layer(&plugins, Telemetry::overhead_subgraph_request_timing_layer)
        .apply_plugin_layer(&plugins, Telemetry::instrument_http_client_layer)
        .apply_plugin_layer(&plugins, Telemetry::custom_instrument_http_client_layer)
        .rust_plugins(plugins, |plugin, service| {
            plugin.http_client_service(name, service)
        })
        .option_layer(mcp_sessions)
        .service(HttpClientService::new(inputs))
        .boxed_clone()
}

/// Builds HTTP client services from parsed client inputs, keyed like
/// [`HttpClientInputsMaps`].
pub(crate) fn build_http_services(
    client_inputs: HttpClientInputsMaps,
    plugins: &Arc<Plugins>,
    configuration: &Configuration,
) -> (
    IndexMap<String, http::BoxCloneService>,
    IndexMap<String, http::BoxCloneService>,
) {
    let HttpClientInputsMaps {
        subgraphs: subgraph_inputs,
        connectors: connector_inputs,
        mcp_sources,
    } = client_inputs;
    let subgraph_services = subgraph_inputs
        .into_iter()
        .map(|(name, inputs)| {
            let service = build_http_client_service(
                HttpClientTarget::Subgraph(name.as_str().into()),
                inputs,
                plugins.clone(),
                None,
            );
            (name, service)
        })
        .collect();
    let mut mcp_sessions =
        mcp_session::layers(configuration, connector_inputs.keys(), &mcp_sources);
    let connector_services = connector_inputs
        .into_iter()
        .map(|(source, inputs)| {
            let mcp_sessions = mcp_sessions.remove(&source);
            let service = build_http_client_service(
                HttpClientTarget::ConnectorSource(source.as_str().into()),
                inputs,
                plugins.clone(),
                mcp_sessions,
            );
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
    let target = HttpClientTarget::Subgraph(name.into());

    // The stack is boxed at three points, so no layer wraps a type that names the whole stack
    // beneath it; [`box_layer`] explains why that matters. The trade-off is one boxed future
    // per box on every fetch. The outermost box sits *inside* the per-subgraph buffer, as in
    // [`build_connector_request_services`], so [`SubgraphServices::get`], which runs once per
    // fetch node per request, only adds the box that erases that buffer.
    let service = ServiceBuilder::new()
        .layer(box_clone_layer())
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
        // The rate limit can't be cloned, so neither box beneath this buffer needs `Clone`; the
        // buffer is what makes the stack cloneable again.
        .layer(box_layer())
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
            t.subgraph_error_response_layer(name)
        })
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| t.load_shed_layer(&target))
        .apply_required_plugin_layer(plugins, |t: &TrafficShaping| t.rate_limit_layer(&target))
        .layer(box_layer())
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
        .service(transport);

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
        let target = HttpClientTarget::ConnectorSource(source.as_str().into());
        // One buffer per connector source provides per-source backpressure and lets
        // every clone from [`ConnectorRequestServices::get`] share this stack. It mirrors
        // the per-subgraph buffer in [`build_subgraph_service`], whose comment explains the
        // boxes.
        let service = UnconstrainedBuffer::new(
            ServiceBuilder::new()
                .layer(box_clone_layer())
                .apply_required_plugin_layer(plugins, |h: &Headers| {
                    h.connector_headers_layer(&source)
                })
                .apply_plugin_layer(plugins, Telemetry::instrument_connector_layer)
                .buffered()
                .layer(box_layer())
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.connector_source_error_response_layer(&source)
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.load_shed_layer(&target)
                })
                .apply_required_plugin_layer(plugins, |t: &TrafficShaping| {
                    t.rate_limit_layer(&target)
                })
                // The operation's `max_requests` is admission too: a request over it is never sent,
                // so no plugin hook sees it.
                .layer(RequestLimitLayer)
                .layer(box_layer())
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
                .service(ConnectorRequestService { http_client }.boxed_clone()),
            DEFAULT_BUFFER_SIZE,
        );
        map.insert(source, service);
    }

    ConnectorRequestServices {
        services: Arc::new(map),
    }
}

/// The longest type name a service may have where [`box_layer`] or [`box_clone_layer`] boxes
/// it: well above the largest boxed type in these stacks, and far below the unboxed stack.
const MAX_BOXED_TYPE_NAME_LEN: usize = 20_000;

/// A layer that boxes a service `S` into `Boxed`.
type BoxingLayer<S, Boxed> = LayerFn<fn(S) -> Boxed>;

/// A layer that boxes the service beneath it into a [`BoxService`], so the layers above wrap a
/// short, fixed type.
///
/// Each optional layer is an `Either` that names the service beneath it twice, so an unboxed
/// stack's type name grows exponentially with its layers, and with it the crate's debug info
/// and the compiler's and linker's memory.
///
/// # Panics
///
/// In debug builds, when the stack is built, if the boxed service's type name is longer than
/// [`MAX_BOXED_TYPE_NAME_LEN`], or if it wraps one optional layer's `Either` directly in another.
fn box_layer<S, Req>() -> BoxingLayer<S, BoxService<Req, S::Response, S::Error>>
where
    S: Service<Req> + Send + 'static,
    S::Future: Send + 'static,
{
    layer_fn(|service| {
        debug_assert_boxed_type_name_bounded::<S>();
        BoxService::new(service)
    })
}

/// Like [`box_layer`], into a [`BoxCloneService`] for a service that can be cloned.
///
/// # Panics
///
/// In debug builds, when the stack is built, if the boxed service's type name is longer than
/// [`MAX_BOXED_TYPE_NAME_LEN`], or if it wraps one optional layer's `Either` directly in another.
fn box_clone_layer<S, Req>() -> BoxingLayer<S, BoxCloneService<Req, S::Response, S::Error>>
where
    S: Service<Req> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    layer_fn(|service| {
        debug_assert_boxed_type_name_bounded::<S>();
        BoxCloneService::new(service)
    })
}

fn debug_assert_boxed_type_name_bounded<S>() {
    let name = std::any::type_name::<S>();
    debug_assert!(
        name.len() <= MAX_BOXED_TYPE_NAME_LEN,
        "a boxed service's type name is {} bytes, over the limit of {MAX_BOXED_TYPE_NAME_LEN}; \
         see `box_layer` and box the stack again beneath this point. The type starts: {}",
        name.len(),
        name.get(..500).unwrap_or(name),
    );
    // `apply_plugin_layer` wraps its getter's layer in an `OptionLayer`; a getter that already
    // returns one names the service beneath three times instead of twice.
    let nested = name.find("tower::util::either::Either<tower::util::either::Either<");
    debug_assert!(
        nested.is_none(),
        "an optional layer is wrapped in a second optional layer, usually because \
         `apply_plugin_layer` was given a getter that already returns an `OptionLayer`. \
         The doubled layer: {}",
        // From the match on, so the message names the doubled layer, not the top of the box.
        nested.map_or("", |at| name.get(at..at + 500).unwrap_or(&name[at..])),
    );
}

/// Builds a [`ConnectorService`] for each of the schema's connectors, keyed by the
/// connector's service name, wrapped in the plugins' connector stage.
fn build_connector_services(
    schema: Arc<Schema>,
    subgraph_schemas: Arc<SubgraphSchemas>,
    subscription_config: Option<SubscriptionConfig>,
    connector_request_services: ConnectorRequestServices,
    plugins: &Arc<Plugins>,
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
            subgraph_schemas: subgraph_schemas.clone(),
            _subscription_config: subscription_config.clone(),
            connector: connector.clone(),
            connector_request_service,
        };
        let service = ServiceBuilder::new()
            .apply_plugin_layer(plugins, Telemetry::instrument_connector_cache_layer)
            .rust_plugins(plugins.clone(), |plugin, service| {
                plugin.connector_service(service)
            })
            .service(service.boxed_clone())
            .boxed_clone();
        services.insert(
            service_name.to_string(),
            UnconstrainedBuffer::new(service, DEFAULT_BUFFER_SIZE),
        );
    }

    ConnectorServices {
        connectors_by_service_name,
        _connect_spec_version_instrument: connect_spec_version_instrument(
            schema.connectors.as_ref(),
        ),
        _connect_stream_mode_instrument: connect_stream_mode_instrument(schema.connectors.as_ref()),
        _connector_subscriptions_instrument: connector_subscriptions_instrument(&schema),
        _connect_mcp_instrument: connect_mcp_instrument(schema.connectors.as_ref()),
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
/// The cache size is the same as the query plan cache size. When the authorization plugin has
/// directives enabled and the schema links one of them, each parsed document also carries its
/// operation's authorization requirements, worked out once on a cache miss.
///
/// # Panics
///
/// If a mandatory plugin is missing from `plugins`.
pub(crate) fn build_query_parsing_service(
    schema: Arc<Schema>,
    configuration: Arc<Configuration>,
    plugins: &Plugins,
) -> query_parsing::BoxCloneService {
    let cache_limit = configuration
        .supergraph
        .query_planning
        .cache
        .in_memory
        .limit;

    let cache_config = InMemoryConfig {
        limit: u64::try_from(cache_limit.get()).expect("usize should fit in u64"),
    };

    ServiceBuilder::new()
        .layer(QueryParsingCacheLayer::new(cache_config))
        .apply_required_plugin_layer(
            plugins,
            AuthorizationPlugin::authorization_requirements_layer,
        )
        .apply_required_plugin_layer(plugins, LimitsPlugin::measure_operation_limits_layer)
        .apply_required_plugin_layer(plugins, LimitsPlugin::recursive_selections_limit_layer)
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
        &plugins,
    );

    let request_batches = crate::layers::find_plugin::<BatchingPlugin>(&plugins)
        .map(|batching| {
            subgraph_services
                .services
                .keys()
                .filter(|name| batching.takes_request_batches(name))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let fetch_service = FetchService::new(
        schema.clone(),
        Arc::new(subgraph_services),
        Arc::new(connector_services),
        subscription_plugin_conf.clone(),
        Arc::new(configuration.experimental_hoist_orphan_errors.clone()),
    )
    .with_request_batches(request_batches);

    let metrics_reference_mode = plugins
        .iter()
        .find(|i| i.0.as_str() == "apollo.telemetry")
        .and_then(|plugin| (*plugin.1).as_any().downcast_ref::<Telemetry>())
        .map(|t| t.config.apollo.metrics_reference_mode)
        .unwrap_or_default();

    ServiceBuilder::new()
        .apply_required_plugin_layer(&plugins, BatchingPlugin::query_plan_analysis_layer)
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
                metrics_reference_mode,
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
        .rust_plugins(plugins.clone(), |plugin, service| {
            plugin.supergraph_service(service)
        })
        .layer(AllowOnlyHttpPostMutationsLayer::default())
        .apply_required_plugin_layer(&plugins, LimitsPlugin::enforce_operation_limits_layer)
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
    let extended_references = matches!(
        TelemetryConfig::metrics_reference_mode(configuration),
        ApolloMetricsReferenceMode::Extended
    );

    ServiceBuilder::new()
        .layer(StaticPageLayer::new(configuration))
        .apply_required_plugin_layer(&plugins, Headers::router_masking_layer)
        .apply_plugin_layer(&plugins, Telemetry::allocation_metrics_layer)
        .apply_plugin_layer(&plugins, Telemetry::instrument_router_layer)
        // Enforce the header list limit before the plugins, so no downstream layer sees anything
        // over the limit.
        .apply_required_plugin_layer(&plugins, LimitsPlugin::router_header_list_limit_layer)
        .rust_plugins(plugins.clone(), |plugin, service| {
            plugin.router_service(service)
        })
        .layer(content_negotiation::RouterContentNegotiationLayer::default())
        .layer(DisplayRouterRequestLayer)
        .apply_required_plugin_layer(&plugins, BatchingPlugin::split_batch_request_layer)
        .layer(RouterToSupergraphRequestLayer)
        .layer(ExpandIdsLayer::new(persisted_queries.clone()))
        .layer(APQCachingLayer::new(Arc::new(apq_expander)))
        .layer(ParseQueryLayer::new(
            query_parsing_service,
            configuration.supergraph.redact_query_validation_errors,
        ))
        .apply_required_plugin_layer(
            &plugins,
            AuthorizationPlugin::extract_authorization_checks_layer,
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

#[cfg(test)]
mod boxed_type_names {
    use super::*;
    use crate::pipeline::tests::stage_stack::required_stage_plugins;

    // Building a stack runs each box's type-name check, a debug assertion.
    #[tokio::test]
    async fn subgraph_stack_boxes_are_bounded() {
        let (http, _) = tower_test::mock::pair();
        build_subgraph_service(
            "s",
            http.boxed_clone(),
            &required_stage_plugins().await,
            &Configuration::default(),
        );
    }

    #[tokio::test]
    async fn connector_source_stack_boxes_are_bounded() {
        let (http, _) = tower_test::mock::pair();
        build_connector_request_services(
            IndexMap::from([("s.a".to_string(), http.boxed_clone())]),
            &required_stage_plugins().await,
        );
    }
}
