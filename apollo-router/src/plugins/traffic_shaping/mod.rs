//! Traffic shaping plugin
//!
//! Currently includes:
//! * Query deduplication
//! * Timeout
//! * Compression
//! * Rate limiting
//!
mod admission;
mod deduplication;
mod timeout;

use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use apollo_configuration::ErrorCollector;
use apollo_federation::connectors::runtime::http_json_transport::TransportRequest;
use apollo_qos::rate_limit::FixedWindowRateLimitConfig;
use apollo_qos::rate_limit::RateLimitKey;
use apollo_qos::rate_limit::RateLimitLayer as QosRateLimitLayer;
use apollo_qos::rate_limit::is_rate_limited;
use futures::future::BoxFuture;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_ENCODING;
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tower::BoxError;
use tower::Layer;
use tower::Service;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tower::limit::RateLimitLayer;
use tower::load_shed::LoadShedLayer;
use tower::timeout::TimeoutLayer;
use tower::timeout::error::Elapsed;
use tower::util::Either;
use tower::util::MapRequestLayer;
use tower::util::option_layer;

use self::admission::ConnectorSourceErrorResponseLayer;
use self::admission::SubgraphErrorResponseLayer;
use self::deduplication::QueryDeduplicationLayer;
use self::timeout::ConnectorSourceTimeoutLayer;
use self::timeout::SubgraphTimeoutLayer;
use crate::configuration::shared::DnsResolutionStrategy;
use crate::configuration::shared::default_pool_idle_timeout;
use crate::configuration::shared::without_default;
use crate::graphql;
use crate::layers::DEFAULT_BUFFER_SIZE;
use crate::layers::OptionLayer;
use crate::layers::unconstrained_buffer::UnconstrainedBufferLayer;
use crate::pipeline::HttpClientTarget;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::services::RouterResponse;
use crate::services::SubgraphRequest;
use crate::services::connector;
use crate::services::http::service::Compression;
use crate::services::router;
use crate::services::subgraph;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const APOLLO_TRAFFIC_SHAPING: &str = "apollo.traffic_shaping";

trait Merge {
    fn merge(&self, fallback: Option<&Self>) -> Self;
}

/// `pool_idle_timeout` as written in one block: `None` if omitted (inherit from `all`, then
/// [`default_pool_idle_timeout`]), `Some(None)` for `null` (no idle eviction).
type PoolIdleTimeout = Option<Option<apollo_configuration::types::Duration>>;

fn deserialize_pool_idle_timeout<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<PoolIdleTimeout, D::Error> {
    use serde::Deserialize as _;
    Option::<apollo_configuration::types::Duration>::deserialize(deserializer).map(Some)
}

fn resolve_pool_idle_timeout(pool_idle_timeout: PoolIdleTimeout) -> Option<Duration> {
    pool_idle_timeout
        .map(|inner| inner.map(|duration| *duration))
        .unwrap_or_else(default_pool_idle_timeout)
}

/// Traffic shaping options
#[apollo_configuration::configuration]
#[derive(PartialEq)]
struct Shaping {
    /// Enable query deduplication
    deduplicate_query: Option<bool>,
    /// Enable compression for subgraphs (available compressions are deflate, br, gzip)
    compression: Option<Compression>,
    /// Enable global rate limiting
    global_rate_limit: Option<RateLimitConf>,
    #[schemars(with = "String", default)]
    /// Enable timeout for incoming requests
    timeout: Option<apollo_configuration::types::Duration>,
    /// Whether to use HTTP/2 for subgraph requests: `enable`, `disable` (default) or `http2only`.
    http2: Option<Http2Config>,
    /// DNS resolution strategy for subgraphs
    dns_resolution_strategy: Option<DnsResolutionStrategy>,
    /// Specify a timeout for idle sockets being kept-alive in the client's connection pool.
    /// Defaults to 15 seconds; `null` disables idle eviction. A `subgraphs.<name>` block that
    /// omits it uses the value from `all`.
    #[serde(deserialize_with = "deserialize_pool_idle_timeout")]
    #[config(default)]
    #[schemars(with = "Option<String>", transform = without_default)]
    pool_idle_timeout: PoolIdleTimeout,
    /// Configure the interval for HTTP/2 keep-alive pings. Requires HTTP/2 to be enabled. If
    /// unset (the default), keep-alive pings are disabled.
    #[schemars(with = "Option<String>", default)]
    experimental_http2_keep_alive_interval: Option<apollo_configuration::types::Duration>,
    /// Configure the timeout for HTTP/2 keep-alive pings. Requires HTTP/2 to be enabled and
    /// `experimental_http2_keep_alive_interval` to be set. Defaults to 20 seconds.
    #[schemars(with = "Option<String>", default)]
    experimental_http2_keep_alive_timeout: Option<apollo_configuration::types::Duration>,
}

#[apollo_configuration::configuration]
#[derive(PartialEq)]
pub(crate) enum Http2Config {
    /// Offer HTTP/2 and HTTP/1.1, and use HTTP/2 when the server supports it
    Enable,
    #[config(default)]
    /// Use HTTP/1.1 only (default)
    Disable,
    /// Only HTTP2 is active
    // The macro renames variants to snake_case; this keeps the lowercase name.
    #[serde(rename = "http2only")]
    Http2Only,
}

impl Merge for Shaping {
    fn merge(&self, fallback: Option<&Self>) -> Self {
        match fallback {
            None => self.clone(),
            Some(fallback) => Shaping {
                deduplicate_query: self.deduplicate_query.or(fallback.deduplicate_query),
                compression: self.compression.or(fallback.compression),
                timeout: self.timeout.or(fallback.timeout),
                global_rate_limit: self
                    .global_rate_limit
                    .as_ref()
                    .or(fallback.global_rate_limit.as_ref())
                    .cloned(),
                http2: self.http2.as_ref().or(fallback.http2.as_ref()).cloned(),
                dns_resolution_strategy: self
                    .dns_resolution_strategy
                    .as_ref()
                    .or(fallback.dns_resolution_strategy.as_ref())
                    .cloned(),
                pool_idle_timeout: self
                    .pool_idle_timeout
                    .as_ref()
                    .or(fallback.pool_idle_timeout.as_ref())
                    .cloned(),
                experimental_http2_keep_alive_interval: self
                    .experimental_http2_keep_alive_interval
                    .as_ref()
                    .or(fallback.experimental_http2_keep_alive_interval.as_ref())
                    .cloned(),
                experimental_http2_keep_alive_timeout: self
                    .experimental_http2_keep_alive_timeout
                    .as_ref()
                    .or(fallback.experimental_http2_keep_alive_timeout.as_ref())
                    .cloned(),
            },
        }
    }
}

// this is a wrapper struct to add subgraph specific options over Shaping
#[apollo_configuration::configuration]
#[derive(PartialEq)]
struct SubgraphShaping {
    #[serde(flatten)]
    shaping: Shaping,
}

impl Merge for SubgraphShaping {
    fn merge(&self, fallback: Option<&Self>) -> Self {
        match fallback {
            None => self.clone(),
            Some(fallback) => SubgraphShaping {
                shaping: self.shaping.merge(Some(&fallback.shaping)),
            },
        }
    }
}

#[apollo_configuration::configuration]
#[derive(PartialEq)]
struct ConnectorsShapingConfig {
    /// Applied on all connectors
    all: Option<ConnectorShaping>,
    /// Applied on specific connector sources
    sources: HashMap<String, ConnectorShaping>,
}

#[apollo_configuration::configuration]
#[derive(PartialEq)]
struct ConnectorShaping {
    /// Enable compression for connectors (available compressions are deflate, br, gzip)
    compression: Option<Compression>,
    /// Enable global rate limiting
    global_rate_limit: Option<RateLimitConf>,
    #[schemars(with = "String", default)]
    /// Enable timeout for connectors requests
    timeout: Option<apollo_configuration::types::Duration>,
    /// Whether to use HTTP/2 for connector requests: `enable`, `disable` (default) or `http2only`.
    experimental_http2: Option<Http2Config>,
    /// DNS resolution strategy for connectors
    dns_resolution_strategy: Option<DnsResolutionStrategy>,
    /// Specify a timeout for idle sockets being kept-alive in the client's connection pool.
    /// Defaults to 15 seconds; `null` disables idle eviction. A `sources.<name>` block that omits
    /// it uses the value from `connector.all`.
    #[serde(deserialize_with = "deserialize_pool_idle_timeout")]
    #[config(default)]
    #[schemars(with = "Option<String>", transform = without_default)]
    pool_idle_timeout: PoolIdleTimeout,
    /// Configure the interval for HTTP/2 keep-alive pings. Requires HTTP/2 to be enabled. If
    /// unset (the default), keep-alive pings are disabled.
    #[schemars(with = "Option<String>", default)]
    experimental_http2_keep_alive_interval: Option<apollo_configuration::types::Duration>,
    /// Configure the timeout for HTTP/2 keep-alive pings. Requires HTTP/2 to be enabled and
    /// `experimental_http2_keep_alive_interval` to be set. Defaults to 20 seconds.
    #[schemars(with = "Option<String>", default)]
    experimental_http2_keep_alive_timeout: Option<apollo_configuration::types::Duration>,
}

impl Merge for ConnectorShaping {
    fn merge(&self, fallback: Option<&Self>) -> Self {
        match fallback {
            None => self.clone(),
            Some(fallback) => ConnectorShaping {
                compression: self.compression.or(fallback.compression),
                timeout: self.timeout.or(fallback.timeout),
                global_rate_limit: self
                    .global_rate_limit
                    .as_ref()
                    .or(fallback.global_rate_limit.as_ref())
                    .cloned(),
                experimental_http2: self
                    .experimental_http2
                    .as_ref()
                    .or(fallback.experimental_http2.as_ref())
                    .cloned(),
                dns_resolution_strategy: self
                    .dns_resolution_strategy
                    .as_ref()
                    .or(fallback.dns_resolution_strategy.as_ref())
                    .cloned(),
                pool_idle_timeout: self
                    .pool_idle_timeout
                    .as_ref()
                    .or(fallback.pool_idle_timeout.as_ref())
                    .cloned(),
                experimental_http2_keep_alive_interval: self
                    .experimental_http2_keep_alive_interval
                    .as_ref()
                    .or(fallback.experimental_http2_keep_alive_interval.as_ref())
                    .cloned(),
                experimental_http2_keep_alive_timeout: self
                    .experimental_http2_keep_alive_timeout
                    .as_ref()
                    .or(fallback.experimental_http2_keep_alive_timeout.as_ref())
                    .cloned(),
            },
        }
    }
}

#[apollo_configuration::configuration(validate = validate_router_shaping)]
#[derive(PartialEq)]
struct RouterShaping {
    /// The global concurrency limit
    concurrency_limit: Option<usize>,

    /// Enable global rate limiting
    global_rate_limit: Option<RateLimitConf>,
    #[schemars(with = "String", default)]
    /// Enable timeout for incoming requests
    timeout: Option<apollo_configuration::types::Duration>,
}

fn validate_router_shaping(config: &RouterShaping, mut errors: ErrorCollector<'_>) {
    if let Some(limit) = &config.global_rate_limit
        && limit.interval.is_zero()
    {
        errors
            .nest("global_rate_limit")
            .nest("interval")
            .report_simple("traffic_shaping.router.global_rate_limit.interval must be positive");
    }
    if config
        .concurrency_limit
        .is_some_and(|limit| limit > Semaphore::MAX_PERMITS)
    {
        errors.nest("concurrency_limit").report_simple(format!(
            "traffic_shaping.router.concurrency_limit must be at most {}",
            Semaphore::MAX_PERMITS
        ));
    }
}

#[apollo_configuration::configuration]
#[schemars(rename = "TrafficShapingConfig")]
// FIXME: This struct is pub(crate) because we need its configuration in the query planner service.
// Remove this once the configuration yml changes.
/// Configuration for the traffic shaping plugin
pub(crate) struct Config {
    /// Applied at the router level
    router: Option<RouterShaping>,
    /// Applied on all subgraphs
    all: Option<SubgraphShaping>,
    /// Applied on specific subgraphs
    subgraphs: HashMap<String, SubgraphShaping>,
    /// Applied on specific subgraphs
    connector: ConnectorsShapingConfig,
}

#[apollo_configuration::configuration]
#[derive(PartialEq)]
struct RateLimitConf {
    /// Number of requests allowed
    #[config(required)]
    capacity: NonZeroU64,
    #[config(required)]
    #[schemars(with = "String")]
    /// Per interval
    interval: apollo_configuration::types::Duration,
}

impl Merge for RateLimitConf {
    fn merge(&self, fallback: Option<&Self>) -> Self {
        match fallback {
            None => self.clone(),
            Some(fallback) => Self {
                capacity: fallback.capacity,
                interval: fallback.interval,
            },
        }
    }
}

// FIXME: This struct is pub(crate) because we need its configuration in the query planner service.
// Remove this once the configuration yml changes.
pub(crate) struct TrafficShaping {
    config: Config,
    router_rate_limit: Option<FixedWindowRateLimitConfig>,
    rate_limit_subgraphs: Mutex<HashMap<String, RateLimitLayer>>,
    rate_limit_sources: Mutex<HashMap<String, RateLimitLayer>>,
}

#[async_trait::async_trait]
impl PluginPrivate for TrafficShaping {
    type Config = Config;
    type State = ();

    async fn new(init: PluginInit<Self::Config>, _state: Arc<()>) -> Result<Self, BoxError> {
        let config = apollo_configuration::validate(init.config)
            .map_err(apollo_configuration::ConfigError::ValidationError)?;
        let router_rate_limit = config
            .router
            .as_ref()
            .and_then(|router| router.global_rate_limit.as_ref())
            .map(|limit| FixedWindowRateLimitConfig::new(limit.capacity, *limit.interval))
            .transpose()?;
        Ok(Self {
            config,
            router_rate_limit,
            rate_limit_subgraphs: Mutex::new(HashMap::new()),
            rate_limit_sources: Mutex::new(HashMap::new()),
        })
    }

    fn router_service(&self, service: router::BoxCloneService) -> router::BoxCloneService {
        let router = self.config.router.as_ref();
        let timeout = router
            .and_then(|config| config.timeout.as_deref().copied())
            .unwrap_or(DEFAULT_TIMEOUT);
        let permits = router
            .and_then(|config| config.concurrency_limit)
            .map(|limit| Arc::new(Semaphore::new(limit)));
        let rate = self.router_rate_limit.map(|config| {
            let key = RateLimitKey::from("router");
            QosRateLimitLayer::with_fixed_window_key(
                "router",
                config,
                move |_: &router::Request| key.clone(),
            )
        });
        let service = if permits.is_some() || rate.is_some() {
            // Apply admission before waiting for the pipeline to become ready.
            Either::Left(
                ServiceBuilder::new()
                    .option_layer(rate)
                    .service_fn(move |request| {
                        let response = service.clone().oneshot(request);
                        async move { Ok::<_, BoxError>(response.await) }
                    }),
            )
        } else {
            Either::Right(service.map_result(Ok::<_, BoxError>))
        };
        RouterAdmission {
            inner: TimeoutLayer::new(timeout).layer(service),
            permits,
        }
        .boxed_clone()
    }
}

#[derive(Clone)]
struct RouterAdmission<S> {
    inner: S,
    permits: Option<Arc<Semaphore>>,
}

impl<S> Service<router::Request> for RouterAdmission<S>
where
    S: Service<router::Request, Response = router::ServiceResult, Error = BoxError>,
    S::Future: Send + 'static,
{
    type Response = RouterResponse;
    type Error = BoxError;
    type Future = BoxFuture<'static, router::ServiceResult>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: router::Request) -> Self::Future {
        let context = request.context.clone();
        let admitted = self
            .permits
            .as_ref()
            .map(|permits| permits.clone().try_acquire_owned())
            .transpose()
            .map(|permit| (permit, self.inner.call(request)));
        Box::pin(async move {
            let (status, error) = match admitted {
                Err(_) => (StatusCode::SERVICE_UNAVAILABLE, concurrency_limit_error()),
                // The wrapped result preserves errors returned by the pipeline itself.
                Ok((_permit, future)) => match future.await {
                    Ok(response) => return response,
                    Err(err) if is_rate_limited(err.as_ref()) => {
                        (StatusCode::SERVICE_UNAVAILABLE, rate_limit_error())
                    }
                    Err(err) if err.is::<Elapsed>() => {
                        (StatusCode::GATEWAY_TIMEOUT, gateway_timeout_error())
                    }
                    Err(err) => return Err(err),
                },
            };
            RouterResponse::error_builder()
                .status_code(status)
                .error(error)
                .context(context)
                .build()
        })
    }
}

impl TrafficShaping {
    fn merge_config<T: Merge + Clone>(
        all_config: Option<&T>,
        subgraph_config: Option<&T>,
    ) -> Option<T> {
        let merged_subgraph_config = subgraph_config.map(|c| c.merge(all_config));
        merged_subgraph_config.or_else(|| all_config.cloned())
    }

    pub(crate) fn subgraph_client_config(
        &self,
        service_name: &str,
    ) -> crate::configuration::shared::HttpClientConfig {
        Self::merge_config(
            self.config.all.as_ref(),
            self.config.subgraphs.get(service_name),
        )
        .map(|config| config.shaping.into())
        .unwrap_or_default()
    }

    pub(crate) fn connector_client_config(
        &self,
        source_name: &str,
    ) -> crate::configuration::shared::HttpClientConfig {
        let source_config = self.config.connector.sources.get(source_name).cloned();
        Self::merge_config(self.config.connector.all.as_ref(), source_config.as_ref())
            .map(Into::into)
            .unwrap_or_default()
    }
}

/// The layers traffic shaping applies to each subgraph and connector source.
///
/// A target with no traffic shaping configuration, neither its own block nor `all`, gets an
/// identity layer from every constructor. The layers go in this order, from the outside in:
///
/// 1. admission: a buffer, error responses, load shedding and rate limit (the stage places the
///    buffer itself)
/// 2. deduplication (subgraphs only)
/// 3. timeout, which answers its own errors
/// 4. compression
/// 5. backpressure buffer
///
/// The timeout sits below deduplication, so a request joined to an identical one in flight is
/// bounded by that one's timeout. The [`admission`] module explains the order of the admission
/// parts.
impl TrafficShaping {
    /// This subgraph's shaping: its own block merged over `all`, or `all` alone.
    fn subgraph_shaping(&self, name: &str) -> Option<Shaping> {
        Self::merge_config(self.config.all.as_ref(), self.config.subgraphs.get(name))
            .map(|config| config.shaping)
    }

    /// This connector source's shaping: its own block merged over `all`, or `all` alone.
    fn connector_source_shaping(&self, source: &str) -> Option<ConnectorShaping> {
        Self::merge_config(
            self.config.connector.all.as_ref(),
            self.config.connector.sources.get(source),
        )
    }

    /// Returns a layer that rejects a request to `target` when the rate limit beneath it is not
    /// ready, instead of waiting.
    pub(crate) fn load_shed_layer(&self, target: &HttpClientTarget) -> OptionLayer<LoadShedLayer> {
        let shaped = match target {
            HttpClientTarget::Subgraph(name) => self.subgraph_shaping(name).is_some(),
            HttpClientTarget::ConnectorSource(source) => {
                self.connector_source_shaping(source).is_some()
            }
        };
        option_layer(shaped.then(LoadShedLayer::new))
    }

    /// Returns the rate limit for `target`, when `global_rate_limit` is configured for it.
    ///
    /// The rate configuration is cached per target for the plugin's lifetime. Each service built
    /// from the layer has an independent counter.
    pub(crate) fn rate_limit_layer(
        &self,
        target: &HttpClientTarget,
    ) -> OptionLayer<RateLimitLayer> {
        let (rate_limits, key, conf) = match target {
            HttpClientTarget::Subgraph(name) => (
                &self.rate_limit_subgraphs,
                name,
                self.subgraph_shaping(name)
                    .and_then(|shaping| shaping.global_rate_limit),
            ),
            HttpClientTarget::ConnectorSource(source) => (
                &self.rate_limit_sources,
                source,
                self.connector_source_shaping(source)
                    .and_then(|shaping| shaping.global_rate_limit),
            ),
        };
        option_layer(conf.map(|conf| {
            rate_limits
                .lock()
                .entry(key.to_string())
                .or_insert_with(|| RateLimitLayer::new(conf.capacity.into(), *conf.interval))
                .clone()
        }))
    }

    /// Returns a layer that answers a request to this subgraph that load shedding rejected with a
    /// `503`.
    pub(crate) fn subgraph_error_response_layer(
        &self,
        name: &str,
    ) -> OptionLayer<SubgraphErrorResponseLayer> {
        option_layer(
            self.subgraph_shaping(name)
                .map(|_| SubgraphErrorResponseLayer),
        )
    }

    /// Returns a layer that answers a request to this subgraph with a `504` once it runs past
    /// the subgraph's timeout (30 seconds by default).
    pub(crate) fn subgraph_timeout_layer(&self, name: &str) -> OptionLayer<SubgraphTimeoutLayer> {
        option_layer(self.subgraph_shaping(name).map(|shaping| {
            SubgraphTimeoutLayer::new(
                shaping
                    .timeout
                    .as_deref()
                    .copied()
                    .unwrap_or(DEFAULT_TIMEOUT),
            )
        }))
    }

    /// Returns a layer that lets identical in-flight queries to this subgraph share one
    /// request, when `deduplicate_query` is enabled for it.
    pub(crate) fn subgraph_deduplication_layer(
        &self,
        name: &str,
    ) -> OptionLayer<QueryDeduplicationLayer> {
        option_layer(self.subgraph_shaping(name).and_then(|shaping| {
            shaping
                .deduplicate_query
                .unwrap_or_default()
                .then(|| QueryDeduplicationLayer::new(name))
        }))
    }

    /// Returns a layer that sets `Content-Encoding` on requests to this subgraph, when
    /// compression is configured for it.
    pub(crate) fn subgraph_compression_layer(
        &self,
        name: &str,
    ) -> OptionLayer<MapRequestLayer<impl Fn(SubgraphRequest) -> SubgraphRequest + Clone + use<>>>
    {
        option_layer(
            self.subgraph_shaping(name)
                .and_then(|shaping| shaping.compression)
                .map(|compression| {
                    let encoding = content_encoding(compression);
                    MapRequestLayer::new(move |mut req: SubgraphRequest| {
                        req.subgraph_request
                            .headers_mut()
                            .insert(CONTENT_ENCODING, encoding.clone());
                        req
                    })
                }),
        )
    }

    /// Returns the buffer beneath this subgraph's shaping layers, which gives the rate limit
    /// and load shedding above it a backpressure surface.
    pub(crate) fn subgraph_backpressure_buffer_layer(
        &self,
        name: &str,
    ) -> OptionLayer<UnconstrainedBufferLayer<subgraph::Request>> {
        option_layer(
            self.subgraph_shaping(name)
                .map(|_| UnconstrainedBufferLayer::new(DEFAULT_BUFFER_SIZE)),
        )
    }

    /// Returns a layer that answers a request to this connector source, keyed by
    /// `<subgraph name>.<source name>`, that load shedding rejected with a rate-limited error.
    pub(crate) fn connector_source_error_response_layer(
        &self,
        source: &str,
    ) -> OptionLayer<ConnectorSourceErrorResponseLayer> {
        option_layer(
            self.connector_source_shaping(source)
                .map(|_| ConnectorSourceErrorResponseLayer),
        )
    }

    /// Returns a layer that answers a request to this connector source with a gateway-timeout
    /// error once it runs past the source's timeout (30 seconds by default).
    pub(crate) fn connector_source_timeout_layer(
        &self,
        source: &str,
    ) -> OptionLayer<ConnectorSourceTimeoutLayer> {
        option_layer(self.connector_source_shaping(source).map(|shaping| {
            ConnectorSourceTimeoutLayer::new(
                shaping
                    .timeout
                    .as_deref()
                    .copied()
                    .unwrap_or(DEFAULT_TIMEOUT),
            )
        }))
    }

    /// Returns a layer that sets `Content-Encoding` on HTTP requests to this connector source,
    /// when compression is configured for it.
    pub(crate) fn connector_source_compression_layer(
        &self,
        source: &str,
    ) -> OptionLayer<
        MapRequestLayer<
            impl Fn(connector::request_service::Request) -> connector::request_service::Request
            + Clone
            + use<>,
        >,
    > {
        option_layer(
            self.connector_source_shaping(source)
                .and_then(|shaping| shaping.compression)
                .map(|compression| {
                    let encoding = content_encoding(compression);
                    MapRequestLayer::new(move |mut req: connector::request_service::Request| {
                        if let TransportRequest::Http(ref mut http_request) = req.transport_request
                        {
                            http_request
                                .inner
                                .headers_mut()
                                .insert(CONTENT_ENCODING, encoding.clone());
                        }
                        req
                    })
                }),
        )
    }

    /// Returns the buffer beneath this connector source's shaping layers, which gives the rate
    /// limit and load shedding above it a backpressure surface.
    pub(crate) fn connector_source_backpressure_buffer_layer(
        &self,
        source: &str,
    ) -> OptionLayer<UnconstrainedBufferLayer<connector::request_service::Request>> {
        option_layer(
            self.connector_source_shaping(source)
                .map(|_| UnconstrainedBufferLayer::new(DEFAULT_BUFFER_SIZE)),
        )
    }
}

impl From<Shaping> for crate::configuration::shared::HttpClientConfig {
    fn from(shaping: Shaping) -> Self {
        Self {
            http2: shaping.http2.unwrap_or_default(),
            dns_resolution_strategy: shaping.dns_resolution_strategy,
            pool_idle_timeout: resolve_pool_idle_timeout(shaping.pool_idle_timeout),
            experimental_http2_keep_alive_interval: shaping
                .experimental_http2_keep_alive_interval
                .as_deref()
                .copied(),
            experimental_http2_keep_alive_timeout: shaping
                .experimental_http2_keep_alive_timeout
                .as_deref()
                .copied(),
        }
    }
}

impl From<ConnectorShaping> for crate::configuration::shared::HttpClientConfig {
    fn from(shaping: ConnectorShaping) -> Self {
        Self {
            http2: shaping.experimental_http2.unwrap_or_default(),
            dns_resolution_strategy: shaping.dns_resolution_strategy,
            pool_idle_timeout: resolve_pool_idle_timeout(shaping.pool_idle_timeout),
            experimental_http2_keep_alive_interval: shaping
                .experimental_http2_keep_alive_interval
                .as_deref()
                .copied(),
            experimental_http2_keep_alive_timeout: shaping
                .experimental_http2_keep_alive_timeout
                .as_deref()
                .copied(),
        }
    }
}

/// The `Content-Encoding` header value for `compression`.
fn content_encoding(compression: Compression) -> HeaderValue {
    HeaderValue::from_str(&compression.to_string())
        .expect("compression is manually implemented and already have the right values; qed")
}

fn concurrency_limit_error() -> graphql::Error {
    graphql::Error::builder()
        .message("Your request has been concurrency limited")
        .extension_code("REQUEST_CONCURRENCY_LIMITED")
        .build()
}

fn gateway_timeout_error() -> graphql::Error {
    graphql::Error::builder()
        .message("Your request has been timed out")
        .extension_code("GATEWAY_TIMEOUT")
        .build()
}

fn rate_limit_error() -> graphql::Error {
    graphql::Error::builder()
        .message("Your request has been rate limited")
        .extension_code("REQUEST_RATE_LIMITED")
        .build()
}

register_private_plugin!("apollo", "traffic_shaping", TrafficShaping, mandatory);

#[cfg(test)]
mod test {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use bytes::Bytes;
    use maplit::hashmap;
    use once_cell::sync::Lazy;
    use serde_json_bytes::ByteString;
    use serde_json_bytes::Value;
    use serde_json_bytes::json;
    use tokio::task::JoinSet;
    use tokio::time::sleep;
    use tower::Service;

    use super::*;
    use crate::Configuration;
    use crate::json_ext::Object;
    use crate::pipeline::build_apq_expander;
    use crate::pipeline::build_query_plan_cache;
    use crate::pipeline::build_supergraph_pipeline;
    use crate::pipeline::connect_apq_redis;
    use crate::pipeline::connect_query_plan_redis;
    use crate::pipeline::create_plugins;
    use crate::pipeline::tests::stage_stack::query_parsing_plugins;
    use crate::plugin::DynPlugin;
    use crate::plugin::test::MockSubgraph;
    use crate::query_planner::QueryPlannerService;
    use crate::services::RouterRequest;
    use crate::services::RouterResponse;
    use crate::services::SupergraphRequest;
    use crate::services::layers::persisted_queries::PersistedQueryExpander;
    use crate::services::router;
    use crate::spec::Schema;

    static EXPECTED_RESPONSE: Lazy<Bytes> = Lazy::new(|| {
        Bytes::from_static(r#"{"data":{"topProducts":[{"upc":"1","name":"Table","reviews":[{"id":"1","product":{"name":"Table"},"author":{"id":"1","name":"Ada Lovelace"}},{"id":"4","product":{"name":"Table"},"author":{"id":"2","name":"Alan Turing"}}]},{"upc":"2","name":"Couch","reviews":[{"id":"2","product":{"name":"Couch"},"author":{"id":"1","name":"Ada Lovelace"}}]}]}}"#.as_bytes())
    });

    static VALID_QUERY: &str = r#"query TopProducts($first: Int) { topProducts(first: $first) { upc name reviews { id product { name } author { id name } } } }"#;

    async fn execute_router_test(
        query: &str,
        body: &Bytes,
        mut router_service: router::BoxCloneService,
    ) {
        let request = SupergraphRequest::fake_builder()
            .query(query.to_string())
            .variable("first", 2usize)
            .build()
            .expect("expecting valid request")
            .try_into()
            .unwrap();

        let response = router_service
            .ready()
            .await
            .unwrap()
            .call(request)
            .await
            .unwrap()
            .next_response()
            .await
            .unwrap()
            .unwrap();

        assert_eq!(response, body);
    }

    async fn build_mock_router_with_variable_dedup_optimization(
        plugin: Box<dyn DynPlugin>,
    ) -> router::BoxCloneService {
        let mut extensions = Object::new();
        extensions.insert("test", Value::String(ByteString::from("value")));

        let account_mocks = vec![
            (
                r#"{"query":"query TopProducts__accounts__3($representations:[_Any!]!){_entities(representations:$representations){...on User{name}}}","operationName":"TopProducts__accounts__3","variables":{"representations":[{"__typename":"User","id":"1"},{"__typename":"User","id":"2"}]}}"#,
                r#"{"data":{"_entities":[{"name":"Ada Lovelace"},{"name":"Alan Turing"}]}}"#
            )
        ].into_iter().map(|(query, response)| (serde_json::from_str(query).unwrap(), serde_json::from_str(response).unwrap())).collect();
        let account_service = MockSubgraph::new(account_mocks);

        let review_mocks = vec![
            (
                r#"{"query":"query TopProducts__reviews__1($representations:[_Any!]!){_entities(representations:$representations){...on Product{reviews{id product{__typename upc}author{__typename id}}}}}","operationName":"TopProducts__reviews__1","variables":{"representations":[{"__typename":"Product","upc":"1"},{"__typename":"Product","upc":"2"}]}}"#,
                r#"{"data":{"_entities":[{"reviews":[{"id":"1","product":{"__typename":"Product","upc":"1"},"author":{"__typename":"User","id":"1"}},{"id":"4","product":{"__typename":"Product","upc":"1"},"author":{"__typename":"User","id":"2"}}]},{"reviews":[{"id":"2","product":{"__typename":"Product","upc":"2"},"author":{"__typename":"User","id":"1"}}]}]}}"#
            )
            ].into_iter().map(|(query, response)| (serde_json::from_str(query).unwrap(), serde_json::from_str(response).unwrap())).collect();
        let review_service = MockSubgraph::new(review_mocks);

        let product_mocks = vec![
            (
                r#"{"query":"query TopProducts__products__0($first:Int){topProducts(first:$first){__typename upc name}}","operationName":"TopProducts__products__0","variables":{"first":2}}"#,
                r#"{"data":{"topProducts":[{"__typename":"Product","upc":"1","name":"Table"},{"__typename":"Product","upc":"2","name":"Couch"}]}}"#
            ),
            (
                r#"{"query":"query TopProducts__products__2($representations:[_Any!]!){_entities(representations:$representations){...on Product{name}}}","operationName":"TopProducts__products__2","variables":{"representations":[{"__typename":"Product","upc":"1"},{"__typename":"Product","upc":"2"}]}}"#,
                r#"{"data":{"_entities":[{"name":"Table"},{"name":"Couch"}]}}"#
            )
            ].into_iter().map(|(query, response)| (serde_json::from_str(query).unwrap(), serde_json::from_str(response).unwrap())).collect();

        let product_service = MockSubgraph::new(product_mocks).with_extensions(extensions);

        let schema = include_str!(
            "../../../../apollo-router-benchmarks/benches/fixtures/supergraph.graphql"
        );

        let config: Configuration = yaml_serde::from_str(
            r#"
        supergraph:
            # TODO(@goto-bus-stop): need to update the mocks and remove this, #6013
            generate_query_fragments: false
        "#,
        )
        .unwrap();

        let config = Arc::new(config);
        let schema = Arc::new(Schema::parse(schema, &config).unwrap());

        let qp_arc = QueryPlannerService::create_planner(&schema, &config).unwrap();
        let subgraph_schemas = crate::query_planner::build_subgraph_schemas(&qp_arc);

        let query_parser_service = crate::pipeline::build_query_parsing_service(
            schema.clone(),
            config.clone(),
            &query_parsing_plugins().await,
        );

        let plugins = Arc::new(
            create_plugins(
                &config,
                &schema,
                subgraph_schemas.clone(),
                None,
                Some(vec![
                    (APOLLO_TRAFFIC_SHAPING.to_string(), plugin),
                    // Replaces each subgraph's transport with a mock. Must be last so
                    // the traffic-shaping hooks under test still wrap the mocks.
                    (
                        "mocked_subgraphs".to_string(),
                        Box::new(crate::test_harness::MockedSubgraphs(hashmap! {
                            "accounts" => account_service,
                            "reviews" => review_service,
                            "products" => product_service,
                        })),
                    ),
                ]),
                None,
                None,
            )
            .await
            .expect("create plugins should work")
            .0,
        );

        for (_, plugin) in plugins.iter() {
            plugin.activate();
        }

        let query_plan_cache =
            build_query_plan_cache(&config, connect_query_plan_redis(&config).await.unwrap());
        let query_planner_service = crate::pipeline::build_query_planner_service(
            schema.clone(),
            config.clone(),
            qp_arc,
            subgraph_schemas.clone(),
            query_plan_cache,
        );

        let mut http_services = indexmap::IndexMap::new();
        for name in ["accounts", "reviews", "products"] {
            http_services.insert(
                name.to_string(),
                crate::pipeline::tests::stage_stack::test_http_client_service(name).await,
            );
        }
        let subgraph_services =
            crate::pipeline::build_subgraph_services(http_services, &plugins, &config);
        let supergraph_service = build_supergraph_pipeline(
            query_planner_service,
            schema.clone(),
            subgraph_schemas,
            config.clone(),
            plugins.clone(),
            subgraph_services,
            Default::default(),
        );

        let apq_expander = build_apq_expander(&config, connect_apq_redis(&config).await.unwrap());
        crate::pipeline::build_router_service(
            supergraph_service,
            apq_expander,
            Arc::new(PersistedQueryExpander::new(&config).await.unwrap()),
            query_parser_service,
            schema,
            &config,
            plugins,
        )
    }

    async fn get_traffic_shaping_plugin(config: &serde_json::Value) -> Box<dyn DynPlugin> {
        // Build a traffic shaping plugin
        crate::plugin::plugins()
            .find(|factory| factory.name == APOLLO_TRAFFIC_SHAPING)
            .expect("Plugin not found")
            .create_instance_without_schema(config)
            .await
            .expect("Plugin not created")
    }

    #[tokio::test]
    async fn it_returns_valid_response_for_deduplicated_variables() {
        // Variable deduplication is now unconditionally enabled, so an empty
        // traffic shaping config is sufficient.
        let config = yaml_serde::from_str::<serde_json::Value>("{}").unwrap();
        // Build a traffic shaping plugin
        let plugin = get_traffic_shaping_plugin(&config).await;
        let router = build_mock_router_with_variable_dedup_optimization(plugin).await;
        execute_router_test(VALID_QUERY, &EXPECTED_RESPONSE, router).await;
    }

    #[test]
    fn test_merge_config() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          deduplicate_query: true
        subgraphs:
          products:
            deduplicate_query: false
        "#,
        )
        .unwrap();

        assert_eq!(TrafficShaping::merge_config::<Shaping>(None, None), None);
        assert_eq!(
            TrafficShaping::merge_config(config.all.as_ref(), None),
            config.all
        );
        assert_eq!(
            TrafficShaping::merge_config(config.all.as_ref(), config.subgraphs.get("products"))
                .as_ref(),
            config.subgraphs.get("products")
        );

        assert_eq!(
            TrafficShaping::merge_config(None, config.subgraphs.get("products")).as_ref(),
            config.subgraphs.get("products")
        );
    }

    #[test]
    fn test_merge_http2_all() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          http2: disable
        subgraphs:
          products:
            http2: enable
          reviews:
            http2: disable
        router:
          timeout: 65s
        "#,
        )
        .unwrap();

        assert!(
            TrafficShaping::merge_config(config.all.as_ref(), config.subgraphs.get("products"))
                .unwrap()
                .shaping
                .http2
                .unwrap()
                == Http2Config::Enable
        );
        assert!(
            TrafficShaping::merge_config(config.all.as_ref(), config.subgraphs.get("reviews"))
                .unwrap()
                .shaping
                .http2
                .unwrap()
                == Http2Config::Disable
        );
        assert!(
            TrafficShaping::merge_config(config.all.as_ref(), None)
                .unwrap()
                .shaping
                .http2
                .unwrap()
                == Http2Config::Disable
        );
    }

    #[tokio::test]
    async fn test_subgraph_client_config() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          http2: disable
          dns_resolution_strategy: ipv6_only
        subgraphs:
          products:
            http2: enable
            dns_resolution_strategy: ipv6_then_ipv4
          reviews:
            http2: disable
            dns_resolution_strategy: ipv4_only
        router:
          timeout: 65s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config.subgraph_client_config("products"),
            crate::configuration::shared::HttpClientConfig {
                http2: Http2Config::Enable,
                dns_resolution_strategy: Some(DnsResolutionStrategy::Ipv6ThenIpv4),
                pool_idle_timeout: default_pool_idle_timeout(),
                ..Default::default()
            },
        );
        assert_eq!(
            shaping_config.subgraph_client_config("reviews"),
            crate::configuration::shared::HttpClientConfig {
                http2: Http2Config::Disable,
                dns_resolution_strategy: Some(DnsResolutionStrategy::Ipv4Only),
                pool_idle_timeout: default_pool_idle_timeout(),
                ..Default::default()
            },
        );
        assert_eq!(
            shaping_config.subgraph_client_config("this_doesnt_exist"),
            crate::configuration::shared::HttpClientConfig {
                http2: Http2Config::Disable,
                dns_resolution_strategy: Some(DnsResolutionStrategy::Ipv6Only),
                pool_idle_timeout: default_pool_idle_timeout(),
                ..Default::default()
            },
        );
    }

    #[tokio::test]
    async fn test_http2_omitted_inherits_from_all() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          http2: enable
        subgraphs:
          products:
            pool_idle_timeout: 2s
        connector:
          all:
            experimental_http2: enable
          sources:
            my_source:
              pool_idle_timeout: 3s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config.subgraph_client_config("products").http2,
            Http2Config::Enable,
            "a subgraph block that omits http2 inherits it from all"
        );
        assert_eq!(
            shaping_config.connector_client_config("my_source").http2,
            Http2Config::Enable,
            "a source block that omits experimental_http2 inherits it from all"
        );
    }

    #[tokio::test]
    async fn test_http2_omitted_everywhere_defaults_to_disable() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          pool_idle_timeout: 20s
        subgraphs:
          products:
            pool_idle_timeout: 2s
        connector:
          all:
            pool_idle_timeout: 20s
          sources:
            my_source:
              pool_idle_timeout: 3s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        for subgraph in ["products", "unconfigured"] {
            assert_eq!(
                shaping_config.subgraph_client_config(subgraph).http2,
                Http2Config::Disable,
                "subgraph {subgraph}"
            );
        }
        for source in ["my_source", "unconfigured"] {
            assert_eq!(
                shaping_config.connector_client_config(source).http2,
                Http2Config::Disable,
                "connector source {source}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_rate_limit_router_requests() {
        let config = yaml_serde::from_str::<serde_json::Value>(
            r#"
        router:
            global_rate_limit:
                capacity: 1
                interval: 100ms
            timeout: 500ms
        "#,
        )
        .unwrap();

        let plugin = get_traffic_shaping_plugin(&config).await;
        let (mock, mut handle) = tower_test::mock::pair::<RouterRequest, RouterResponse>();

        // First and third requests pass through; the second is rate-limited by the plugin and
        // never reaches the inner service.
        let driver = tokio::spawn(async move {
            for _ in 0..2 {
                let (_req, responder) = handle.next_request().await.unwrap();
                responder.send_response(
                    RouterResponse::fake_builder()
                        .data(json!({ "test": 1234_u32 }))
                        .build()
                        .unwrap(),
                );
            }
        });

        let mut svc = plugin.router_service(mock.boxed_clone());

        let response: RouterResponse = svc
            .ready()
            .await
            .expect("it is ready")
            .call(RouterRequest::fake_builder().build().unwrap())
            .await
            .unwrap();
        assert_eq!(StatusCode::OK, response.response.status());

        let response: RouterResponse = svc
            .ready()
            .await
            .expect("it is ready")
            .call(RouterRequest::fake_builder().build().unwrap())
            .await
            .unwrap();
        assert_eq!(StatusCode::SERVICE_UNAVAILABLE, response.response.status());
        let j: serde_json::Value = serde_json::from_slice(
            &router::body::into_bytes(response.response)
                .await
                .expect("we have a body"),
        )
        .expect("our body is valid json");
        assert_eq!(
            "Your request has been rate limited",
            j["errors"][0]["message"]
        );

        tokio::time::sleep(Duration::from_millis(300)).await;

        let response: RouterResponse = svc
            .ready()
            .await
            .expect("it is ready")
            .call(RouterRequest::fake_builder().build().unwrap())
            .await
            .unwrap();
        assert_eq!(StatusCode::OK, response.response.status());
        crate::plugin::test::await_mock_driver(driver).await;
    }

    async fn router_shaping_service(
        config: Config,
        inner: router::BoxCloneService,
    ) -> Result<router::BoxCloneService, BoxError> {
        let plugin = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await?;
        Ok(DynPlugin::router_service(&plugin, inner))
    }

    async fn admit_mock_request(
        service: &router::BoxCloneService,
        handle: &mut tower_test::mock::Handle<RouterRequest, RouterResponse>,
    ) -> Result<
        (
            BoxFuture<'static, router::ServiceResult>,
            tower_test::mock::SendResponse<RouterResponse>,
        ),
        BoxError,
    > {
        let mut response = service
            .clone()
            .ready()
            .await?
            .call(RouterRequest::fake_builder().build()?);
        assert!(futures::poll!(response.as_mut()).is_pending());
        let (_, reply) = tokio::time::timeout(Duration::from_secs(2), handle.next_request())
            .await?
            .ok_or("mock did not receive request")?;
        Ok((response, reply))
    }

    async fn assert_router_rejection(
        response: RouterResponse,
        status: StatusCode,
        code: &str,
    ) -> Result<(), BoxError> {
        assert_eq!(response.response.status(), status);
        let body: serde_json::Value =
            serde_json::from_slice(&router::body::into_bytes(response.response).await?)?;
        assert_eq!(body["errors"][0]["extensions"]["code"], code, "{body}");
        Ok(())
    }

    #[derive(Clone)]
    struct CooperativeReadiness {
        inner: router::BoxCloneService,
        polls: Arc<AtomicUsize>,
    }

    impl Service<router::Request> for CooperativeReadiness {
        type Response = RouterResponse;
        type Error = BoxError;
        type Future = BoxFuture<'static, router::ServiceResult>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.polls.fetch_add(1, Ordering::Relaxed);
            std::task::ready!(tokio::task::coop::poll_proceed(cx)).made_progress();
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: router::Request) -> Self::Future {
            self.inner.call(request)
        }
    }

    #[tokio::test]
    async fn it_router_admission_respects_readiness() -> Result<(), BoxError> {
        for yaml in [
            "{}",
            "router: {}",
            "router: {timeout: 5s}",
            "router: {concurrency_limit: 1}",
            "router: {global_rate_limit: {capacity: 1, interval: 1min}}",
            "router: {concurrency_limit: 1, global_rate_limit: {capacity: 1, interval: 1min}}",
        ] {
            let (mock, mut handle) = tower_test::mock::pair::<RouterRequest, RouterResponse>();
            handle.allow(0);
            let polls = Arc::new(AtomicUsize::new(0));
            let service = router_shaping_service(
                yaml_serde::from_str(yaml)?,
                CooperativeReadiness {
                    inner: mock.boxed_clone(),
                    polls: polls.clone(),
                }
                .boxed_clone(),
            )
            .await?;
            let request = RouterRequest::fake_builder().build()?;
            let mut response = Box::pin(service.oneshot(request));
            let first_polls = polls.clone();
            let response = tokio::spawn(async move {
                let mut first_poll = true;
                std::future::poll_fn(|cx| {
                    if std::mem::take(&mut first_poll) {
                        while let Poll::Ready(budget) = tokio::task::coop::poll_proceed(cx) {
                            budget.made_progress();
                        }
                        let result = response.as_mut().poll(cx);
                        assert!(result.is_pending(), "{yaml}");
                        assert_eq!(first_polls.load(Ordering::Relaxed), 1, "{yaml}");
                        result
                    } else {
                        response.as_mut().poll(cx)
                    }
                })
                .await
            });
            // Wait for both the budget yield and the mock's own readiness wait.
            tokio::time::timeout(Duration::from_secs(2), async {
                while polls.load(Ordering::Relaxed) < 2 && !response.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            assert!(!response.is_finished(), "{yaml}");
            handle.allow(1);
            let (_, reply) = tokio::time::timeout(Duration::from_secs(2), handle.next_request())
                .await?
                .ok_or("mock did not receive the admitted request")?;
            reply.send_response(
                RouterResponse::fake_builder()
                    .data(json!({ "ok": true }))
                    .build()?,
            );
            let response = response.await??;
            assert_eq!(response.response.status(), StatusCode::OK, "{yaml}");
            let body: serde_json::Value =
                serde_json::from_slice(&router::body::into_bytes(response.response).await?)?;
            assert_eq!(body["data"]["ok"], true, "{yaml}");
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn it_router_admission_releases_permit() -> Result<(), BoxError> {
        let (mock, mut handle) = tower_test::mock::pair::<RouterRequest, RouterResponse>();
        let config = yaml_serde::from_str(
            "router: {concurrency_limit: 2, timeout: 1s, global_rate_limit: {capacity: 5, interval: 1min}}",
        )?;
        let service = router_shaping_service(config, mock.boxed_clone()).await?;
        let (mut first, first_reply) = admit_mock_request(&service, &mut handle).await?;
        let (_second, _second_reply) = admit_mock_request(&service, &mut handle).await?;
        assert_router_rejection(
            service
                .clone()
                .oneshot(RouterRequest::fake_builder().build()?)
                .await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "REQUEST_CONCURRENCY_LIMITED",
        )
        .await?;

        let mut streaming = RouterResponse::fake_builder().build()?;
        *streaming.response.body_mut() =
            router::body::from_result_stream(futures::stream::pending::<Result<Bytes, BoxError>>());
        first_reply.send_response(streaming);
        let streaming = first.as_mut().await?;
        assert_eq!(streaming.response.status(), StatusCode::OK);

        let (cancelled, cancelled_reply) = admit_mock_request(&service, &mut handle).await?;
        drop(cancelled);
        drop(cancelled_reply);

        let (mut timed_out, _timed_out_reply) = admit_mock_request(&service, &mut handle).await?;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_router_rejection(
            timed_out.as_mut().await?,
            StatusCode::GATEWAY_TIMEOUT,
            "GATEWAY_TIMEOUT",
        )
        .await?;
        // The second call still holds its slot, so this must use the timed-out slot.
        let (next, reply) = admit_mock_request(&service, &mut handle).await?;
        reply.send_response(RouterResponse::fake_builder().build()?);
        assert_eq!(next.await?.response.status(), StatusCode::OK);

        // All five admissions still count, including the cancelled and timed-out calls.
        assert_router_rejection(
            service
                .clone()
                .oneshot(RouterRequest::fake_builder().build()?)
                .await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "REQUEST_RATE_LIMITED",
        )
        .await?;
        drop(streaming);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn it_router_admission_checks_concurrency_before_rate() -> Result<(), BoxError> {
        let (mock, mut handle) = tower_test::mock::pair::<RouterRequest, RouterResponse>();
        let config = yaml_serde::from_str(
            "router: {concurrency_limit: 1, global_rate_limit: {capacity: 1, interval: 1min}}",
        )?;
        let service = router_shaping_service(config, mock.boxed_clone()).await?;
        let (first, reply) = admit_mock_request(&service, &mut handle).await?;
        let context = crate::Context::new();
        context.insert("admission-test", true)?;
        let request = RouterRequest::fake_builder()
            .context(context.clone())
            .build()?;
        let rejected = service.clone().oneshot(request).await?;
        assert_eq!(
            rejected.context.get::<_, bool>("admission-test")?,
            Some(true)
        );
        assert_router_rejection(
            rejected,
            StatusCode::SERVICE_UNAVAILABLE,
            "REQUEST_CONCURRENCY_LIMITED",
        )
        .await?;
        reply.send_response(RouterResponse::fake_builder().build()?);
        assert_eq!(first.await?.response.status(), StatusCode::OK);
        handle.allow(0);
        for _ in 0..2 {
            let request = RouterRequest::fake_builder()
                .context(context.clone())
                .build()?;
            let rejected = service.clone().oneshot(request).await?;
            assert_eq!(
                rejected.context.get::<_, bool>("admission-test")?,
                Some(true)
            );
            assert_router_rejection(
                rejected,
                StatusCode::SERVICE_UNAVAILABLE,
                "REQUEST_RATE_LIMITED",
            )
            .await?;
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn it_router_admission_preserves_pipeline_results() -> Result<(), BoxError> {
        let (mock, mut handle) = tower_test::mock::pair::<RouterRequest, RouterResponse>();
        let config = yaml_serde::from_str(
            "router: {concurrency_limit: 1, global_rate_limit: {capacity: 2, interval: 1min}}",
        )?;
        let service = router_shaping_service(config, mock.boxed_clone()).await?;
        let (failure, reply) = admit_mock_request(&service, &mut handle).await?;
        reply.send_error(Elapsed::new());
        let error = failure.await.expect_err("pipeline error must propagate");
        assert!(error.is::<Elapsed>());

        let (response, reply) = admit_mock_request(&service, &mut handle).await?;
        reply.send_response(
            RouterResponse::fake_builder()
                .status_code(StatusCode::TOO_MANY_REQUESTS)
                .build()?,
        );
        assert_eq!(
            response.await?.response.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_router_rejection(
            service
                .oneshot(RouterRequest::fake_builder().build()?)
                .await?,
            StatusCode::SERVICE_UNAVAILABLE,
            "REQUEST_RATE_LIMITED",
        )
        .await?;
        Ok(())
    }

    fn parse_shaping_config(yaml: &str) -> Result<Config, BoxError> {
        let config: Configuration = yaml.parse()?;
        config
            .apollo_plugins
            .get(APOLLO_TRAFFIC_SHAPING)
            .ok_or("missing shaping config")?
            .config
            .typed()
    }

    #[tokio::test]
    async fn it_router_rate_config_boundaries() -> Result<(), BoxError> {
        let inner =
            tower::service_fn(|_: RouterRequest| async { RouterResponse::fake_builder().build() })
                .boxed_clone();
        for (capacity, interval, duration) in [
            (10, "5s", Duration::from_secs(5)),
            (4_294_967_297, "1ns", Duration::from_nanos(1)),
            (u64::MAX, "1s", Duration::from_secs(1)),
            (1, "18446744074s", Duration::from_secs(18_446_744_074)),
        ] {
            let yaml = format!(
                "traffic_shaping:\n  router:\n    global_rate_limit: {{capacity: {capacity}, interval: {interval}}}"
            );
            let config = parse_shaping_config(&yaml)?;
            let rate = config
                .router
                .as_ref()
                .and_then(|router| router.global_rate_limit.as_ref())
                .ok_or("missing rate config")?;
            assert_eq!(rate.capacity.get(), capacity);
            assert_eq!(*rate.interval, duration);
            let service = router_shaping_service(config, inner.clone()).await?;
            assert_eq!(
                service
                    .oneshot(RouterRequest::fake_builder().build()?)
                    .await?
                    .response
                    .status(),
                StatusCode::OK
            );
        }
        let error = "traffic_shaping: {router: {global_rate_limit: {capacity: 1, interval: 0s}}}"
            .parse::<Configuration>()
            .expect_err("zero interval should fail validation");
        assert!(matches!(
            error,
            crate::configuration::ConfigurationError::ApolloConfiguration(message)
                if message.contains("traffic_shaping.router.global_rate_limit.interval")
        ));
        for rate in [
            "{capacity: 0, interval: 1s}",
            "{capacity: 18446744073709551616, interval: 1s}",
            "{interval: 1s}",
            "{capacity: 1}",
            "{capacity: 1, interval: invalid}",
        ] {
            let yaml = format!("traffic_shaping: {{router: {{global_rate_limit: {rate}}}}}");
            assert!(yaml.parse::<Configuration>().is_err(), "{yaml}");
        }
        let max = Semaphore::MAX_PERMITS;
        for (limit, status) in [(0, StatusCode::SERVICE_UNAVAILABLE), (max, StatusCode::OK)] {
            let yaml = format!("traffic_shaping: {{router: {{concurrency_limit: {limit}}}}}");
            let service =
                router_shaping_service(parse_shaping_config(&yaml)?, inner.clone()).await?;
            let response = service
                .oneshot(RouterRequest::fake_builder().build()?)
                .await?;
            if limit == 0 {
                assert_router_rejection(response, status, "REQUEST_CONCURRENCY_LIMITED").await?;
            } else {
                assert_eq!(response.response.status(), status);
            }
        }
        let excess = max + 1;
        let yaml = format!("traffic_shaping: {{router: {{concurrency_limit: {excess}}}}}");
        let error = yaml
            .parse::<Configuration>()
            .expect_err("limit above semaphore capacity");
        assert!(matches!(
            error,
            crate::configuration::ConfigurationError::ApolloConfiguration(message)
                if message.contains("traffic_shaping.router.concurrency_limit")
        ));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_timeout_router_requests() {
        let config = yaml_serde::from_str::<serde_json::Value>(
            r#"
        router:
            timeout: 1ns
        "#,
        )
        .unwrap();

        let plugin = get_traffic_shaping_plugin(&config).await;

        let svc = ServiceBuilder::new()
            .service_fn(move |_req: router::Request| async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                RouterResponse::fake_builder()
                    .data(json!({ "test": 1234_u32 }))
                    .build()
            })
            .boxed_clone();

        let mut rs = plugin.router_service(svc);

        let response: RouterResponse = rs
            .ready()
            .await
            .expect("it is ready")
            .call(RouterRequest::fake_builder().build().unwrap())
            .await
            .unwrap();
        assert_eq!(StatusCode::GATEWAY_TIMEOUT, response.response.status());
        let j: serde_json::Value = serde_json::from_slice(
            &crate::services::router::body::into_bytes(response.response)
                .await
                .expect("we have a body"),
        )
        .expect("our body is valid json");
        assert_eq!("Your request has been timed out", j["errors"][0]["message"]);
    }

    #[tokio::test]
    async fn test_subgraph_pool_idle_timeout_override_and_fallback() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          pool_idle_timeout: 10s
        subgraphs:
          fast:
            pool_idle_timeout: 2s
          explicit_null:
            pool_idle_timeout: null
          omitted:
            http2: enable
        router:
          timeout: 65s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .subgraph_client_config("fast")
                .pool_idle_timeout,
            Some(Duration::from_secs(2)),
            "subgraph-specific override should win"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("explicit_null")
                .pool_idle_timeout,
            None,
            "explicit null disables idle eviction"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("omitted")
                .pool_idle_timeout,
            Some(Duration::from_secs(10)),
            "subgraph block that omits it falls back to all"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("unknown")
                .pool_idle_timeout,
            Some(Duration::from_secs(10)),
            "unknown subgraph falls back to all"
        );
    }

    #[tokio::test]
    async fn test_subgraph_pool_idle_timeout_null() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          pool_idle_timeout: null
        subgraphs:
          explicit_value:
            pool_idle_timeout: 10s
          explicit_null:
            pool_idle_timeout: null
          omitted:
            http2: enable
        router:
          timeout: 65s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .subgraph_client_config("explicit_value")
                .pool_idle_timeout,
            Some(Duration::from_secs(10)),
            "subgraph-specific override should win"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("explicit_null")
                .pool_idle_timeout,
            None,
            "explicit null disables idle eviction instead of using the default"
        );

        assert!(
            shaping_config
                .subgraph_client_config("omitted")
                .pool_idle_timeout
                .is_none(),
            "subgraph block that omits it falls back to all"
        );

        assert!(
            shaping_config
                .subgraph_client_config("unknown")
                .pool_idle_timeout
                .is_none(),
            "unknown subgraph falls back to all"
        );
    }

    #[tokio::test]
    async fn test_connector_pool_idle_timeout_override_and_fallback() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        connector:
          all:
            pool_idle_timeout: 20s
          sources:
            my_source:
              pool_idle_timeout: 3s
            explicit_null:
              pool_idle_timeout: null
            omitted:
              experimental_http2: enable
        router:
          timeout: 65s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .connector_client_config("my_source")
                .pool_idle_timeout,
            Some(Duration::from_secs(3)),
            "source-specific override should win"
        );

        assert_eq!(
            shaping_config
                .connector_client_config("explicit_null")
                .pool_idle_timeout,
            None,
            "explicit null disables idle eviction"
        );

        assert_eq!(
            shaping_config
                .connector_client_config("omitted")
                .pool_idle_timeout,
            Some(Duration::from_secs(20)),
            "source block that omits it falls back to all"
        );

        assert_eq!(
            shaping_config
                .connector_client_config("unknown")
                .pool_idle_timeout,
            Some(Duration::from_secs(20)),
            "unknown source falls back to all"
        );
    }

    #[tokio::test]
    async fn test_pool_idle_timeout_uses_default_when_not_configured() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          http2: disable
        router:
          timeout: 65s
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .subgraph_client_config("any")
                .pool_idle_timeout,
            default_pool_idle_timeout(),
            "when pool_idle_timeout is not in the config, it should use the default"
        );
    }

    #[tokio::test]
    async fn test_pool_idle_timeout_uses_default_without_all_block() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        subgraphs:
          products:
            pool_idle_timeout: 2s
          explicit_null:
            pool_idle_timeout: null
        connector:
          sources:
            my_source:
              pool_idle_timeout: 3s
            explicit_null:
              pool_idle_timeout: null
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .subgraph_client_config("products")
                .pool_idle_timeout,
            Some(Duration::from_secs(2)),
        );
        assert_eq!(
            shaping_config
                .subgraph_client_config("unconfigured")
                .pool_idle_timeout,
            default_pool_idle_timeout(),
            "a subgraph with no block and no all block should use the default"
        );
        assert_eq!(
            shaping_config
                .subgraph_client_config("explicit_null")
                .pool_idle_timeout,
            None,
            "explicit null must not fall through to the default"
        );
        assert_eq!(
            shaping_config
                .connector_client_config("my_source")
                .pool_idle_timeout,
            Some(Duration::from_secs(3)),
        );
        assert_eq!(
            shaping_config
                .connector_client_config("unconfigured")
                .pool_idle_timeout,
            default_pool_idle_timeout(),
            "a source with no block and no all block should use the default"
        );
        assert_eq!(
            shaping_config
                .connector_client_config("explicit_null")
                .pool_idle_timeout,
            None,
            "explicit null must not fall through to the default"
        );
    }

    #[tokio::test]
    async fn test_subgraph_keep_alive_override_and_fallback() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        all:
          experimental_http2_keep_alive_interval: 30s
          experimental_http2_keep_alive_timeout: 10s
        subgraphs:
          fast:
            experimental_http2_keep_alive_interval: 5s
          explicit_null:
            experimental_http2_keep_alive_interval: null
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .subgraph_client_config("fast")
                .experimental_http2_keep_alive_interval,
            Some(Duration::from_secs(5)),
            "subgraph-specific override should win"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("explicit_null")
                .experimental_http2_keep_alive_interval,
            Some(Duration::from_secs(30)),
            "explicit null falls back to all"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("unknown")
                .experimental_http2_keep_alive_interval,
            Some(Duration::from_secs(30)),
            "unknown subgraph falls back to all"
        );

        assert_eq!(
            shaping_config
                .subgraph_client_config("unknown")
                .experimental_http2_keep_alive_timeout,
            Some(Duration::from_secs(10)),
            "timeout is inherited from all"
        );
    }

    #[tokio::test]
    async fn test_connector_keep_alive_override_and_fallback() {
        let config = yaml_serde::from_str::<Config>(
            r#"
        connector:
          all:
            experimental_http2_keep_alive_interval: 30s
            experimental_http2_keep_alive_timeout: 10s
          sources:
            my_source:
              experimental_http2_keep_alive_interval: 5s
            explicit_null:
              experimental_http2_keep_alive_interval: null
        "#,
        )
        .unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .connector_client_config("my_source")
                .experimental_http2_keep_alive_interval,
            Some(Duration::from_secs(5)),
            "source-specific override should win"
        );

        assert_eq!(
            shaping_config
                .connector_client_config("explicit_null")
                .experimental_http2_keep_alive_interval,
            Some(Duration::from_secs(30)),
            "explicit null falls back to all"
        );

        assert_eq!(
            shaping_config
                .connector_client_config("unknown")
                .experimental_http2_keep_alive_interval,
            Some(Duration::from_secs(30)),
            "unknown source falls back to all"
        );

        assert_eq!(
            shaping_config
                .connector_client_config("unknown")
                .experimental_http2_keep_alive_timeout,
            Some(Duration::from_secs(10)),
            "timeout is inherited from all"
        );
    }

    #[tokio::test]
    async fn test_keep_alive_is_none_when_not_configured() {
        let config = yaml_serde::from_str::<Config>("{}").unwrap();

        let shaping_config = TrafficShaping::new(
            PluginInit::fake_builder().config(config).build(),
            Default::default(),
        )
        .await
        .unwrap();

        assert_eq!(
            shaping_config
                .subgraph_client_config("any")
                .experimental_http2_keep_alive_interval,
            None,
            "keep-alive interval should be None when not configured"
        );
        assert_eq!(
            shaping_config
                .subgraph_client_config("any")
                .experimental_http2_keep_alive_timeout,
            None,
            "keep-alive timeout should be None when not configured"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_raises_different_errors_for_timeouts_and_rate_limits() {
        // expected behavior: the first request sent will timeout, the second request will return
        // immediately due to the ratelimit
        let config: serde_json::Value = yaml_serde::from_str(
            r#"
        router:
            global_rate_limit:
                capacity: 1
                interval: 100ms
            timeout: 150ms
        "#,
        )
        .unwrap();

        let plugin = get_traffic_shaping_plugin(&config).await;
        let svc = ServiceBuilder::new()
            .service_fn(move |_req: router::Request| async {
                sleep(Duration::from_millis(500)).await;
                RouterResponse::fake_builder().build()
            })
            .boxed_clone();

        let mut router_service = plugin.router_service(svc);

        let mut tasks = JoinSet::new();
        for _ in 0..2 {
            let request = RouterRequest::fake_builder().build().unwrap();
            tasks.spawn(router_service.ready().await.unwrap().call(request));
        }

        let mut results = tasks.join_all().await.into_iter();

        let response = results.next().unwrap().unwrap().response;
        assert_eq!(StatusCode::SERVICE_UNAVAILABLE, response.status());

        let response = results.next().unwrap().unwrap().response;
        assert_eq!(StatusCode::GATEWAY_TIMEOUT, response.status());
    }
}
