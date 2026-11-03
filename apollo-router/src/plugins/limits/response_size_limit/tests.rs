//! Tests of the response size limit layer, on its own and as the pipeline places it.
//!
//! The pipeline tests build the stacks with the stage builders down to each HTTP client, and a
//! [`tower_test::mock`] stands in for each subgraph's or source's connection, so a response body
//! passes through every layer between the connection and the subgraph or connector request
//! service. Every test sends its fetches with one shared [`Context`], as the fetches of one client
//! request are.

use std::collections::HashMap;
use std::sync::Arc;

use apollo_federation::connectors::runtime::responses::MappedResponse;
use indexmap::IndexMap;
use tower::BoxError;
use tower::ServiceBuilder;
use tower::ServiceExt as _;
use tower_test::mock::Mock;

use super::*;
use crate::Configuration;
use crate::Context;
use crate::graphql;
use crate::metrics::FutureMetricsExt as _;
use crate::pipeline::HttpClientTarget;
use crate::pipeline::build_connector_request_services;
use crate::pipeline::build_http_client_service;
use crate::pipeline::build_http_services;
use crate::pipeline::build_subgraph_services;
use crate::pipeline::parse_http_client_inputs;
use crate::pipeline::tests::stage_stack;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::services::Plugins;
use crate::services::SubgraphRequest;
use crate::services::SubgraphServices;
use crate::services::connector::request_service;
use crate::services::connector::request_service::ConnectorRequestServices;
use crate::services::http;
use crate::services::http::HttpRequest;
use crate::services::http::HttpResponse;
use crate::services::router;
use crate::spec::Schema;

const SUBGRAPH_NAME: &str = "test-subgraph";
const SOURCE_KEY: &str = "test-subgraph.api";

fn request() -> HttpRequest {
    HttpRequest {
        http_request: ::http::Request::builder()
            .body(router::body::empty())
            .unwrap(),
        context: Context::new(),
    }
}

fn response_of_size(size: usize) -> HttpResponse {
    HttpResponse {
        http_response: ::http::Response::builder()
            .body(router::body::from_bytes(vec![0; size]))
            .unwrap(),
        context: Context::new(),
    }
}

/// Reads a 10,000-byte response through a 1,000-byte limit for `target`.
async fn read_over_limit(target: HttpClientTarget) -> axum::Error {
    let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
    let driver = tokio::spawn(async move {
        let (_req, responder) = handle.next_request().await.unwrap();
        responder.send_response(response_of_size(10_000));
    });

    let service = ServiceBuilder::new()
        .layer(ResponseSizeLimitLayer::new(target, 1_000))
        .service(mock);

    let response = service.oneshot(request()).await.unwrap();
    let result = response.http_response.into_body().collect().await;
    crate::plugin::test::await_mock_driver(driver).await;

    let Err(err) = result else {
        panic!("response size should have been limited");
    };
    err
}

#[tokio::test]
async fn test_under_limit() {
    const RESPONSE_SIZE: usize = 1_000;
    const LIMIT: usize = 10_000;

    let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
    let driver = tokio::spawn(async move {
        let (_req, responder) = handle.next_request().await.unwrap();
        responder.send_response(response_of_size(RESPONSE_SIZE));
    });

    let service = ServiceBuilder::new()
        .layer(ResponseSizeLimitLayer::new(
            HttpClientTarget::Subgraph(SUBGRAPH_NAME.into()),
            LIMIT,
        ))
        .service(mock);

    let response = service.oneshot(request()).await.unwrap();

    let _bytes = response
        .http_response
        .into_body()
        .collect()
        .await
        .expect("small response should succeed");

    crate::plugin::test::await_mock_driver(driver).await;
}

#[tokio::test]
async fn test_over_limit() {
    async {
        let err = read_over_limit(HttpClientTarget::Subgraph(SUBGRAPH_NAME.into())).await;
        assert_eq!(
            err.to_string(),
            "subgraph response body exceeded limit of 1000 bytes"
        );

        assert_counter!(
            "apollo.router.limits.subgraph_response_size.exceeded",
            1,
            "subgraph.name" = SUBGRAPH_NAME.to_string()
        );
    }
    .with_metrics()
    .await;
}

#[tokio::test]
async fn test_connector_source_over_limit() {
    async {
        let err = read_over_limit(HttpClientTarget::ConnectorSource(SOURCE_KEY.into())).await;
        assert_eq!(
            err.to_string(),
            "connector response body exceeded limit of 1000 bytes"
        );
        assert_eq!(
            ResponseSizeLimitError::find(&err).map(ResponseSizeLimitError::limit),
            Some(1_000)
        );

        assert_counter!(
            "apollo.router.limits.connector_response_size.exceeded",
            1,
            "connector.source" = SOURCE_KEY.to_string()
        );
    }
    .with_metrics()
    .await;
}

const LIMITED: &str = "products";
const UNLIMITED: &str = "reviews";
/// The connector subgraph of [`CONNECT_SUPERGRAPH`], whose two sources call out over HTTP.
const CONNECTORS: &str = "posts";
const LIMITED_SOURCE: &str = "posts.jsonPlaceholder";
const UNLIMITED_SOURCE: &str = "posts.routerHealth";
const CONNECT_SUPERGRAPH: &str =
    include_str!("../../../../tests/fixtures/supergraph_connect.graphql");

/// Every response body: valid GraphQL, and longer than [`LIMITED`]'s limit.
const BODY: &str = r#"{"data":{"name":"longer than ten bytes"}}"#;

struct StubConnections {
    mocks: HashMap<String, Mock<HttpRequest, HttpResponse>>,
}

#[async_trait::async_trait]
impl PluginPrivate for StubConnections {
    type Config = ();
    type State = ();

    async fn new(_: PluginInit<Self::Config>, _: Arc<Self::State>) -> Result<Self, BoxError> {
        unreachable!("inserted into the plugin registry directly")
    }

    fn http_client_service(
        &self,
        subgraph_name: &str,
        service: http::BoxCloneService,
    ) -> http::BoxCloneService {
        // Supergraphs with connectors also give each connector's expanded subgraph a client, which
        // these tests never call.
        match self.mocks.get(subgraph_name) {
            Some(mock) => mock.clone().boxed_clone(),
            None => service,
        }
    }
}

struct Subgraphs {
    plugins: Arc<Plugins>,
    services: SubgraphServices,
    connections: HashMap<&'static str, tower_test::mock::Handle<HttpRequest, HttpResponse>>,
}

impl Subgraphs {
    async fn new() -> Self {
        let limits = serde_json::json!({ "subgraph": { "subgraphs": {
            LIMITED: { "http_max_response_size": "10B" }
        } } });
        let mut mocks = HashMap::new();
        let mut connections = HashMap::new();
        for name in [LIMITED, UNLIMITED, CONNECTORS] {
            let (mock, handle) = tower_test::mock::pair();
            mocks.insert(name.to_string(), mock);
            connections.insert(name, handle);
        }
        let mut plugins =
            stage_stack::required_stage_plugin_registry(&[("apollo.limits", limits)]).await;
        plugins.insert("stub".to_string(), Box::new(StubConnections { mocks }));
        let plugins = Arc::new(plugins);

        let http_services: IndexMap<_, _> = [LIMITED, UNLIMITED]
            .into_iter()
            .map(|name| {
                let client = http_client(HttpClientTarget::Subgraph(name.into()), name, &plugins);
                (name.to_string(), client)
            })
            .collect();
        let services = build_subgraph_services(http_services, &plugins, &Configuration::default());
        Self {
            plugins,
            services,
            connections,
        }
    }

    async fn fetch(&mut self, name: &str, context: &Context) -> Vec<graphql::Error> {
        let request = SubgraphRequest::fake_builder()
            .subgraph_name(name)
            .context(context.clone())
            .build();
        let service = self.services.get(name).expect("the subgraph has a service");
        let connection = self
            .connections
            .get_mut(name)
            .expect("the subgraph has a connection");
        let (response, ()) = tokio::join!(service.oneshot(request), answer(connection));
        response
            .expect("the fetch is answered")
            .response
            .into_body()
            .errors
    }
}

fn http_client(
    target: HttpClientTarget,
    name: &str,
    plugins: &Arc<Plugins>,
) -> http::BoxCloneService {
    let inputs = http::service::HttpClientInputs::for_subgraph(
        name,
        &Configuration::default(),
        &rustls::RootCertStore::empty(),
        crate::configuration::shared::HttpClientConfig::default(),
        &mut http::service::DnsResolverCache::default(),
    )
    .unwrap();
    build_http_client_service(target, inputs, plugins.clone(), None)
}

async fn answer(connection: &mut tower_test::mock::Handle<HttpRequest, HttpResponse>) {
    let (_, respond) = connection
        .next_request()
        .await
        .expect("the subgraph receives a request");
    respond.send_response(HttpResponse {
        http_response: ::http::Response::builder()
            .header(::http::header::CONTENT_TYPE, "application/json")
            .body(router::body::from_bytes(BODY))
            .unwrap(),
        context: Context::new(),
    });
}

fn assert_over_limit(errors: &[graphql::Error]) {
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("exceeded limit of 10 bytes")),
        "expected the response to exceed the limit: {errors:?}"
    );
}

#[tokio::test]
async fn an_unlimited_subgraph_is_not_held_to_a_limit_fetched_before_it() {
    let mut subgraphs = Subgraphs::new().await;
    let context = Context::new();

    assert_over_limit(&subgraphs.fetch(LIMITED, &context).await);
    assert_eq!(subgraphs.fetch(UNLIMITED, &context).await, []);
}

#[tokio::test]
async fn a_limited_subgraph_is_held_to_its_limit_after_an_unlimited_one() {
    let mut subgraphs = Subgraphs::new().await;
    let context = Context::new();

    assert_eq!(subgraphs.fetch(UNLIMITED, &context).await, []);
    assert_over_limit(&subgraphs.fetch(LIMITED, &context).await);
}

#[tokio::test]
async fn parallel_fetches_are_each_held_to_their_own_limit() {
    let mut subgraphs = Subgraphs::new().await;
    let context = Context::new();
    let mut limited_connection = subgraphs.connections.remove(LIMITED).unwrap();
    let mut unlimited_connection = subgraphs.connections.remove(UNLIMITED).unwrap();
    let fetch = |name: &str| {
        let request = SubgraphRequest::fake_builder()
            .subgraph_name(name)
            .context(context.clone())
            .build();
        let service = subgraphs
            .services
            .get(name)
            .expect("the subgraph has a service");
        service.oneshot(request)
    };

    let (limited, unlimited, (), ()) = tokio::join!(
        fetch(LIMITED),
        fetch(UNLIMITED),
        answer(&mut limited_connection),
        answer(&mut unlimited_connection),
    );

    assert_over_limit(&limited.unwrap().response.into_body().errors);
    assert_eq!(unlimited.unwrap().response.into_body().errors, []);
}

#[tokio::test]
async fn a_connector_client_is_not_held_to_a_subgraph_limit() {
    let mut subgraphs = Subgraphs::new().await;
    let context = Context::new();
    assert_over_limit(&subgraphs.fetch(LIMITED, &context).await);

    let client = http_client(
        HttpClientTarget::ConnectorSource(UNLIMITED_SOURCE.into()),
        CONNECTORS,
        &subgraphs.plugins,
    );
    let request = HttpRequest {
        http_request: ::http::Request::new(router::body::empty()),
        context,
    };
    let connection = subgraphs.connections.get_mut(CONNECTORS).unwrap();
    let (response, ()) = tokio::join!(client.oneshot(request), answer(connection));
    let body = response
        .expect("the source answers")
        .http_response
        .into_body()
        .collect()
        .await
        .expect("the whole body is read");
    assert_eq!(body.to_bytes(), BODY);
}

/// The request services of [`CONNECT_SUPERGRAPH`]'s connector sources, built as the pipeline
/// builds them.
struct Sources {
    schema: Schema,
    services: ConnectorRequestServices,
}

impl Sources {
    /// The sources, with [`LIMITED_SOURCE`] limited to 10 bytes, and the mock connection of
    /// [`CONNECTORS`], which serves both.
    async fn new() -> (Self, tower_test::mock::Handle<HttpRequest, HttpResponse>) {
        let limits = serde_json::json!({ "connector": { "sources": {
            LIMITED_SOURCE: { "http_max_response_size": "10B" }
        } } });
        let (mock, connection) = tower_test::mock::pair();
        let mut plugins =
            stage_stack::required_stage_plugin_registry(&[("apollo.limits", limits)]).await;
        let mocks = HashMap::from([(CONNECTORS.to_string(), mock)]);
        plugins.insert("stub".to_string(), Box::new(StubConnections { mocks }));
        let plugins = Arc::new(plugins);

        let configuration = Configuration::default();
        let schema = Schema::parse(CONNECT_SUPERGRAPH, &configuration).unwrap();
        let client_inputs = parse_http_client_inputs(&plugins, &schema, &configuration).unwrap();
        let (_, http_services) = build_http_services(client_inputs, &plugins, &configuration);
        let services = build_connector_request_services(http_services, &plugins);
        (Self { schema, services }, connection)
    }

    /// Sends a request from a connector on `source` to the service the pipeline picks for that
    /// connector, and returns the connector error it maps to, if any.
    async fn fetch(&self, source: &str, context: &Context) -> Option<String> {
        let connector = self
            .schema
            .connectors
            .as_ref()
            .and_then(|connectors| {
                connectors
                    .by_service_name
                    .values()
                    .find(|connector| connector.source_config_key() == source)
            })
            .expect("the source has a connector");
        let mut request = request_service::Request::test_new();
        request.context = context.clone();
        request.connector = Arc::new(connector.clone());
        let service = self.services.get(connector.source_config_key());
        let response = service.oneshot(request).await;
        match response.expect("the source is answered").mapped_response {
            MappedResponse::Error { error, .. } => Some(error.message),
            _ => None,
        }
    }
}

const SOURCE_OVER_LIMIT: &str = "connector response body exceeded limit of 10 bytes";

#[tokio::test]
async fn an_unlimited_source_is_not_held_to_a_limit_fetched_before_it() {
    let (sources, mut connection) = Sources::new().await;
    let context = Context::new();

    let (error, ()) = tokio::join!(
        sources.fetch(LIMITED_SOURCE, &context),
        answer(&mut connection)
    );
    assert_eq!(error.as_deref(), Some(SOURCE_OVER_LIMIT));

    let (error, ()) = tokio::join!(
        sources.fetch(UNLIMITED_SOURCE, &context),
        answer(&mut connection)
    );
    assert_eq!(error, None);
}

#[tokio::test]
async fn parallel_source_fetches_are_each_held_to_their_own_limit() {
    let (sources, mut connection) = Sources::new().await;
    let context = Context::new();

    let (limited, unlimited, ()) = tokio::join!(
        sources.fetch(LIMITED_SOURCE, &context),
        sources.fetch(UNLIMITED_SOURCE, &context),
        async {
            answer(&mut connection).await;
            answer(&mut connection).await;
        },
    );

    assert_eq!(limited.as_deref(), Some(SOURCE_OVER_LIMIT));
    assert_eq!(unlimited, None);
}
