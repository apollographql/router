use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use async_compression::tokio::write::GzipDecoder;
use async_compression::tokio::write::GzipEncoder;
use futures::Future;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream;
use futures::stream::poll_fn;
use http::HeaderMap;
use http::HeaderValue;
use http::header::ACCEPT_ENCODING;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_TYPE;
use http::header::{self};
#[cfg(unix)]
use http_body_util::BodyExt;
#[cfg(unix)]
use hyper::rt::ReadBufCursor;
#[cfg(unix)]
use hyper_util::rt::TokioIo;
use mime::APPLICATION_JSON;
use mockall::mock;
use multimap::MultiMap;
#[cfg(unix)]
use pin_project_lite::pin_project;
use reqwest::Client;
use reqwest::Method;
use reqwest::StatusCode;
use reqwest::header::ACCEPT;
use reqwest::header::ACCESS_CONTROL_ALLOW_HEADERS;
use reqwest::header::ACCESS_CONTROL_ALLOW_METHODS;
use reqwest::header::ACCESS_CONTROL_ALLOW_ORIGIN;
use reqwest::header::ACCESS_CONTROL_MAX_AGE;
use reqwest::header::ACCESS_CONTROL_REQUEST_HEADERS;
use reqwest::header::ACCESS_CONTROL_REQUEST_METHOD;
use reqwest::header::ORIGIN;
use serde_json::json;
use test_log::test;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
#[cfg(unix)]
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
#[cfg(unix)]
use tokio::io::ReadBuf;
use tokio::sync::mpsc;
use tokio_util::io::StreamReader;
use tower::BoxError;
use tower::Service;
use tower::ServiceExt;
use tower::service_fn;

use super::*;
use crate::ApolloRouterError;
use crate::Configuration;
use crate::ListenAddr;
use crate::TestHarness;
use crate::assert_response_eq_ignoring_error_id;
use crate::axum_factory::Endpoint;
use crate::configuration::Homepage;
use crate::configuration::Sandbox;
use crate::configuration::Supergraph;
use crate::configuration::cors::Cors;
use crate::configuration::cors::Policy;
use crate::graphql;
use crate::http_server_factory::HttpServerFactory;
use crate::http_server_factory::HttpServerHandle;
use crate::json_ext::Path;
use crate::plugins::healthcheck::Config as HealthCheck;
use crate::router_factory::RouterFactory;
use crate::services::MULTIPART_DEFER_ACCEPT;
use crate::services::MULTIPART_DEFER_CONTENT_TYPE;
use crate::services::Plugins;
use crate::services::RouterRequest;
use crate::services::RouterResponse;
use crate::services::SupergraphResponse;
use crate::services::layers::static_page::home_page_content;
use crate::services::layers::static_page::sandbox_page_content;
use crate::services::router;
use crate::services::router::pipeline_handle::PipelineHandle;
use crate::test_harness::http_client;
use crate::test_harness::http_client::MaybeMultipart;
use crate::uplink::license_enforcement::LicenseState;

macro_rules! assert_header {
        ($response:expr, $header:expr, $expected:expr $(, $msg:expr)?) => {
            assert_eq!(
                $response
                    .headers()
                    .get_all($header)
                    .iter()
                    .map(|v|v.to_str().unwrap().to_string())
                    .collect::<Vec<_>>(),
                $expected
                $(, $msg)*
            );
        };
    }

/// `assert_header_contains` works like `assert_headers`,
/// except it doesn't care for the order of the items
macro_rules! assert_header_contains {
        ($response:expr, $header:expr, $expected:expr $(, $msg:expr)?) => {
            let header_values = $response
            .headers()
            .get_all($header)
            .iter()
            .map(|v|v.to_str().unwrap().to_string())
            .collect::<Vec<_>>();

            for e in $expected {
                assert!(
                    header_values
                        .iter()
                        .find(|header_value| header_value.contains(&e.to_string()))
                        .is_some(),
                    $($msg)*
                );
            }

        };
    }

mock! {
    #[derive(Debug)]
    pub(super) RouterService {
        fn service_call(&mut self, req: RouterRequest) -> impl Future<Output = Result<RouterResponse, BoxError>> + Send + 'static;
    }
}

type MockRouterServiceType = tower_test::mock::Mock<RouterRequest, RouterResponse>;

#[derive(Clone)]
struct TestRouterFactory {
    inner: MockRouterServiceType,
    plugins: Arc<Plugins>,
}

impl RouterFactory for TestRouterFactory {
    fn create(&self) -> router::BoxCloneService {
        self.inner.clone().boxed_clone()
    }

    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        MultiMap::new()
    }

    fn pipeline_handle(&self) -> Arc<PipelineHandle> {
        Arc::new(PipelineHandle::new(
            "dummy".to_string(),
            None,
            "dummy".to_string(),
        ))
    }

    fn plugins(&self) -> Arc<Plugins> {
        self.plugins.clone()
    }
}

/// Like [`TestRouterFactory`], but counts calls to `create()` so tests can observe how many
/// times the pipeline is actually built, independent of how many requests/connections use it.
#[derive(Clone)]
struct CountingRouterFactory {
    inner: MockRouterServiceType,
    create_calls: Arc<AtomicU32>,
}

impl RouterFactory for CountingRouterFactory {
    fn create(&self) -> router::BoxCloneService {
        self.create_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.clone().boxed_clone()
    }

    fn web_endpoints(&self) -> MultiMap<ListenAddr, Endpoint> {
        MultiMap::new()
    }

    fn pipeline_handle(&self) -> Arc<PipelineHandle> {
        Arc::new(PipelineHandle::new(
            "dummy".to_string(),
            None,
            "dummy".to_string(),
        ))
    }

    fn plugins(&self) -> Arc<Plugins> {
        Arc::new(Plugins::default())
    }
}

/// Confirms `RouterFactory::create()` runs once per server startup rather than per
/// connection or per request; each connection clones the resulting service.
#[tokio::test]
async fn it_creates_the_router_service_once_per_reload() {
    let create_calls = Arc::new(AtomicU32::new(0));
    let (service, mut handle) = tower_test::mock::spawn::<router::Request, router::Response>();

    tokio::spawn(async move {
        loop {
            while let Some((request, responder)) = handle.next_request().await {
                let response = router::Response::http_response_builder()
                    .response(
                        http::Response::builder()
                            .body::<crate::services::router::Body>(router::body::from_bytes(
                                r#"{"data":{"__typename":"Query"}}"#,
                            ))
                            .unwrap(),
                    )
                    .context(request.context)
                    .build()
                    .unwrap();
                responder.send_response(response);
            }
        }
    });

    let (all_connections_stopped_sender, _) = mpsc::channel::<()>(1);
    let server_factory = AxumHttpServerFactory::new();
    let server = server_factory
        .create(
            CountingRouterFactory {
                inner: service.into_inner(),
                create_calls: create_calls.clone(),
            },
            Arc::new(Configuration::fake_builder().build().unwrap()),
            None,
            vec![],
            MultiMap::new(),
            Arc::new(LicenseState::Unlicensed),
            all_connections_stopped_sender,
        )
        .await
        .expect("failed to create server");

    let url = server
        .graphql_listen_address()
        .as_ref()
        .unwrap()
        .to_string();
    let mut default_headers = HeaderMap::new();
    default_headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(APPLICATION_JSON.essence_str()),
    );
    default_headers.insert(
        ACCEPT,
        HeaderValue::from_static(APPLICATION_JSON.essence_str()),
    );

    // reqwest::Client pools and reuses one keep-alive connection per host by default, so
    // several sequential requests here should all land on the same connection.
    let client = reqwest::Client::builder()
        .default_headers(default_headers.clone())
        .build()
        .unwrap();
    for i in 0..3 {
        let response = client
            .post(&url)
            .body(json!({ "query": "query { __typename }" }).to_string())
            .send()
            .await
            .unwrap();
        let status = response.status();
        // Draining the body (not just checking the status) is required for reqwest to
        // consider this HTTP/1.1 connection idle and eligible for reuse by the next request.
        response.bytes().await.unwrap();
        assert_eq!(
            status,
            reqwest::StatusCode::OK,
            "request {i} should succeed"
        );
    }
    assert_eq!(
        create_calls.load(Ordering::SeqCst),
        1,
        "multiple requests on the same connection should not trigger additional create() calls"
    );

    // A distinct client (own connection pool) forces a fresh TCP connection.
    let client2 = reqwest::Client::builder()
        .default_headers(default_headers)
        .build()
        .unwrap();
    let response = client2
        .post(&url)
        .body(json!({ "query": "query { __typename }" }).to_string())
        .send()
        .await
        .unwrap();
    let status = response.status();
    response.bytes().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(
        create_calls.load(Ordering::SeqCst),
        1,
        "a second connection should reuse the same create() call — service is built once per reload"
    );

    server.shutdown().await.unwrap();
}

async fn init(
    mut mock: impl Service<
        router::Request,
        Response = router::Response,
        Error = BoxError,
        Future = BoxFuture<'static, router::ServiceResult>,
    > + Send
    + 'static,
) -> (HttpServerHandle, Client) {
    let server_factory = AxumHttpServerFactory::new();
    let (service, mut handle) = tower_test::mock::spawn();

    tokio::spawn(async move {
        loop {
            while let Some((request, responder)) = handle.next_request().await {
                match mock.ready().await.unwrap().call(request).await {
                    Ok(response) => responder.send_response(response),
                    Err(err) => responder.send_error(err),
                }
            }
        }
    });
    let (all_connections_stopped_sender, _) = mpsc::channel::<()>(1);

    let server = server_factory
        .create(
            TestRouterFactory {
                inner: service.into_inner(),
                plugins: Default::default(),
            },
            Arc::new(
                Configuration::fake_builder()
                    .sandbox(
                        crate::configuration::Sandbox::fake_builder()
                            .enabled(true)
                            .build(),
                    )
                    .supergraph(
                        crate::configuration::Supergraph::fake_builder()
                            .introspection(true)
                            .build(),
                    )
                    .homepage(
                        crate::configuration::Homepage::fake_builder()
                            .enabled(false)
                            .build(),
                    )
                    .build()
                    .unwrap(),
            ),
            None,
            vec![],
            MultiMap::new(),
            Arc::new(LicenseState::Unlicensed),
            all_connections_stopped_sender,
        )
        .await
        .expect("Failed to create server factory");
    let mut default_headers = HeaderMap::new();
    default_headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(APPLICATION_JSON.essence_str()),
    );
    default_headers.insert(
        ACCEPT,
        HeaderValue::from_static(APPLICATION_JSON.essence_str()),
    );

    let client = reqwest::Client::builder()
        .no_gzip()
        .default_headers(default_headers)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    (server, client)
}

pub(super) async fn init_with_config(
    router_service: impl Service<
        router::Request,
        Response = router::Response,
        Error = BoxError,
        Future = BoxFuture<'static, router::ServiceResult>,
    > + Send
    + 'static,
    conf: Arc<Configuration>,
    web_endpoints: MultiMap<ListenAddr, Endpoint>,
) -> Result<(HttpServerHandle, Client), ApolloRouterError> {
    init_with_plugins(router_service, conf, web_endpoints, Default::default()).await
}

/// Like [`init_with_config`], with the plugin registry the server layers plugin endpoints from.
pub(super) async fn init_with_plugins(
    mut router_service: impl Service<
        router::Request,
        Response = router::Response,
        Error = BoxError,
        Future = BoxFuture<'static, router::ServiceResult>,
    > + Send
    + 'static,
    conf: Arc<Configuration>,
    web_endpoints: MultiMap<ListenAddr, Endpoint>,
    plugins: Arc<Plugins>,
) -> Result<(HttpServerHandle, Client), ApolloRouterError> {
    let server_factory = AxumHttpServerFactory::new();
    let (service, mut handle) = tower_test::mock::spawn();
    let (all_connections_stopped_sender, _) = mpsc::channel::<()>(1);

    tokio::spawn(async move {
        loop {
            while let Some((request, responder)) = handle.next_request().await {
                match router_service.ready().await.unwrap().call(request).await {
                    Ok(response) => responder.send_response(response),
                    Err(err) => responder.send_error(err),
                }
            }
        }
    });
    let server = server_factory
        .create(
            TestRouterFactory {
                inner: service.into_inner(),
                plugins,
            },
            conf,
            None,
            vec![],
            web_endpoints,
            Arc::new(LicenseState::Unlicensed),
            all_connections_stopped_sender,
        )
        .await?;
    let mut default_headers = HeaderMap::new();
    default_headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static(APPLICATION_JSON.essence_str()),
    );
    default_headers.insert(
        ACCEPT,
        HeaderValue::from_static(APPLICATION_JSON.essence_str()),
    );

    let client = reqwest::Client::builder()
        .no_gzip()
        .default_headers(default_headers)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    Ok((server, client))
}

#[cfg(unix)]
async fn init_unix(
    mut mock: impl Service<
        router::Request,
        Response = router::Response,
        Error = BoxError,
        Future = BoxFuture<'static, router::ServiceResult>,
    > + Send
    + 'static,
    temp_dir: &tempfile::TempDir,
) -> HttpServerHandle {
    let server_factory = AxumHttpServerFactory::new();
    let (service, mut handle) = tower_test::mock::spawn();
    let (all_connections_stopped_sender, _) = mpsc::channel::<()>(1);

    tokio::spawn(async move {
        loop {
            while let Some((request, responder)) = handle.next_request().await {
                match mock.ready().await.unwrap().call(request).await {
                    Ok(response) => responder.send_response(response),
                    Err(err) => responder.send_error(err),
                }
            }
        }
    });

    server_factory
        .create(
            TestRouterFactory {
                inner: service.into_inner(),
                plugins: Default::default(),
            },
            Arc::new(
                Configuration::fake_builder()
                    .supergraph(
                        crate::configuration::Supergraph::fake_builder()
                            .listen(ListenAddr::UnixSocket(temp_dir.as_ref().join("sock")))
                            .build(),
                    )
                    .build()
                    .unwrap(),
            ),
            None,
            vec![],
            MultiMap::new(),
            Arc::new(LicenseState::Unlicensed),
            all_connections_stopped_sender,
        )
        .await
        .expect("Failed to create server factory")
}

#[tokio::test]
async fn it_displays_sandbox() {
    let conf = Arc::new(
        Configuration::fake_builder()
            .sandbox(Sandbox::fake_builder().enabled(true).build())
            .homepage(Homepage::fake_builder().enabled(false).build())
            .supergraph(Supergraph::fake_builder().introspection(true).build())
            .build()
            .unwrap(),
    );

    let (mock, handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let router_service =
        crate::pipeline::from_supergraph_mock_with_configuration(mock, conf.clone()).await;

    let (server, client) = init_with_config(router_service, conf, MultiMap::new())
        .await
        .unwrap();

    // Regular studio redirect
    let response = client
        .get(format!(
            "{}/",
            server.graphql_listen_address().as_ref().unwrap()
        ))
        .header(ACCEPT, "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    assert_eq!(response.bytes().await.unwrap(), sandbox_page_content());
    crate::plugin::test::assert_no_mock_calls(handle).await;
}

#[tokio::test]
async fn it_displays_sandbox_with_different_supergraph_path() {
    let conf = Arc::new(
        Configuration::fake_builder()
            .sandbox(Sandbox::fake_builder().enabled(true).build())
            .homepage(Homepage::fake_builder().enabled(false).build())
            .supergraph(
                Supergraph::fake_builder()
                    .introspection(true)
                    .path("/custom")
                    .build(),
            )
            .build()
            .unwrap(),
    );

    let (mock, handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let router_service =
        crate::pipeline::from_supergraph_mock_with_configuration(mock, conf.clone()).await;
    let (server, client) = init_with_config(router_service, conf, MultiMap::new())
        .await
        .unwrap();

    // Regular studio redirect
    let response = client
        .get(format!(
            "{}/custom",
            server.graphql_listen_address().as_ref().unwrap()
        ))
        .header(ACCEPT, "text/html")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "{}",
        response.text().await.unwrap()
    );
    assert_eq!(response.bytes().await.unwrap(), sandbox_page_content());
    crate::plugin::test::assert_no_mock_calls(handle).await;
}

#[tokio::test]
async fn it_compress_response_body() -> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yayyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"})) // Body must be bigger than 32 to be compressed
        .build();
    let example_response = expected_response.clone();
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..2 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    // Post query
    let response = client
        .post(url.as_str())
        .header(ACCEPT_ENCODING, HeaderValue::from_static("gzip"))
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        response.headers().get(&CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );

    // Decompress body
    let body_bytes = response.bytes().await.unwrap();
    let mut decoder = GzipDecoder::new(Vec::new());
    decoder.write_all(&body_bytes).await.unwrap();
    decoder.shutdown().await.unwrap();
    let response = decoder.into_inner();
    let graphql_resp: graphql::Response = serde_json::from_slice(&response).unwrap();
    assert_eq!(graphql_resp, expected_response);

    // Get query
    let response = client
        .get(url.as_str())
        .header(ACCEPT_ENCODING, HeaderValue::from_static("gzip"))
        .query(&json!({ "query": "query { me { name } }" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static(APPLICATION_JSON.essence_str()))
    );
    assert_eq!(
        response.headers().get(&CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );

    // Decompress body
    let body_bytes = response.bytes().await.unwrap();
    let mut decoder = GzipDecoder::new(Vec::new());
    decoder.write_all(&body_bytes).await.unwrap();
    decoder.shutdown().await.unwrap();
    let response = decoder.into_inner();
    let graphql_resp: graphql::Response = serde_json::from_slice(&response).unwrap();
    assert_eq!(graphql_resp, expected_response);

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

async fn gzip(json: serde_json::Value) -> Vec<u8> {
    let mut encoder = GzipEncoder::new(Vec::new());
    encoder
        .write_all(json.to_string().as_bytes())
        .await
        .unwrap();
    encoder.shutdown().await.unwrap();
    encoder.into_inner()
}

#[tokio::test]
async fn it_decompress_request_body() -> Result<(), ApolloRouterError> {
    let original_body = json!({ "query": "query { me { name } }" });
    let compressed_body = gzip(original_body).await;
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yayyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy"})) // Body must be bigger than 32 to be compressed
        .build();
    let example_response = expected_response.clone();
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        assert_eq!(
            req.supergraph_request.into_body().query.unwrap(),
            "query { me { name } }"
        );
        responder.send_response(SupergraphResponse::new_from_graphql_response(
            example_response,
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    // Post query
    let response = client
        .post(url.as_str())
        .header(CONTENT_ENCODING, HeaderValue::from_static("gzip"))
        .body(compressed_body.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn unsupported_compression() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let original_body = json!({ "query": "query { me { name } }" });
    let compressed_body = gzip(original_body).await;

    let router_service = crate::pipeline::from_supergraph_mock(supergraph_mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = client
        .post(url.as_str())
        // Telling the router we used a compression algorithm it can't decompress
        .header(CONTENT_ENCODING, HeaderValue::from_static("unsupported"))
        .body(compressed_body.clone())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn mismatched_compression_header() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let original_body = json!({ "query": "query { me { name } }" });
    let compressed_body = gzip(original_body).await;

    let router_service = crate::pipeline::from_supergraph_mock(supergraph_mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = client
        .post(url.as_str())
        // Telling the router we used a different (valid) compression algorithm than the one we actually used
        .header(CONTENT_ENCODING, HeaderValue::from_static("br"))
        .body(compressed_body.clone())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn malformed_request() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let (server, client) = init(crate::pipeline::from_supergraph_mock(supergraph_mock).await).await;

    let response = client
        .post(format!(
            "{}/",
            server.graphql_listen_address().as_ref().unwrap()
        ))
        .body("Garbage")
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.headers().get(CONTENT_TYPE).unwrap(),
        &HeaderValue::from_static("application/json")
    );
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response_json: serde_json::Value = response.json().await.unwrap();

    assert_eq!(response_json.get("data"), None);
    let error = &response_json.get("errors").unwrap()[0];
    let error_message = error.get("message").unwrap().as_str().unwrap();
    let extensions = error.get("extensions").unwrap().as_object().unwrap();
    let error_code = extensions.get("code").unwrap().as_str().unwrap();
    let error_details = extensions.get("details").unwrap().as_str().unwrap();
    assert_eq!(error_code, "INVALID_GRAPHQL_REQUEST");
    assert_eq!(
        error_details,
        "failed to deserialize the request body into JSON: expected value at line 1 column 1"
    );
    assert_eq!(error_message, "Invalid GraphQL request");
    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn response() -> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yay"}))
        .build();
    let example_response = expected_response.clone();
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..2 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    // Post query
    let response = client
        .post(url.as_str())
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    // Get query
    let response = client
        .get(url.as_str())
        .query(&json!({ "query": "query { me { name } }" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static(APPLICATION_JSON.essence_str()))
    );

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn bad_response() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let (server, client) = init(crate::pipeline::from_supergraph_mock(supergraph_mock).await).await;
    let url = format!("{}/test", server.graphql_listen_address().as_ref().unwrap());

    // Post query
    let err = client
        .post(url.as_str())
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .expect_err("should be not found");

    assert!(err.is_status());
    assert_eq!(err.status(), Some(StatusCode::NOT_FOUND));

    // Get query
    let err = client
        .get(url.as_str())
        .query(&json!({ "query": "query { me { name } }" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .expect_err("should be not found");

    assert!(err.is_status());
    assert_eq!(err.status(), Some(StatusCode::NOT_FOUND));

    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn graphql_path_answers_other_methods_with_405() -> Result<(), ApolloRouterError> {
    let (pipeline, handle) = tower_test::mock::pair::<router::Request, router::Response>();
    let (server, client) = init(pipeline.boxed()).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = client
        .put(url.as_str())
        .body(json!({ "query": "query { __typename }" }).to_string())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_header!(response, header::ALLOW, vec!["GET,HEAD,POST".to_string()]);
    assert_header!(response, header::CONTENT_LENGTH, vec!["0".to_string()]);
    assert!(response.bytes().await.unwrap().is_empty());
    crate::plugin::test::assert_no_mock_calls(handle).await;

    server.shutdown().await
}

#[tokio::test]
async fn graphql_path_answers_head_without_a_body() -> Result<(), ApolloRouterError> {
    let (pipeline, mut handle) = tower_test::mock::pair::<router::Request, router::Response>();
    let driver = tokio::spawn(async move {
        for method in [Method::GET, Method::HEAD] {
            let (request, responder) = handle.next_request().await.unwrap();
            assert_eq!(request.router_request.method(), method);
            responder.send_response(
                router::Response::fake_builder()
                    .data(serde_json_bytes::json!({ "__typename": "Query" }))
                    .context(request.context)
                    .build()
                    .unwrap(),
            );
        }
    });
    let (server, client) = init(pipeline.boxed()).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let get = client.get(url.as_str()).send().await.unwrap();
    let expected = get.headers().get(header::CONTENT_LENGTH).cloned();
    assert!(expected.is_some());
    let head = client.head(url.as_str()).send().await.unwrap();

    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(
        head.headers().get(header::CONTENT_LENGTH).cloned(),
        expected
    );
    assert!(head.bytes().await.unwrap().is_empty());
    crate::plugin::test::await_mock_driver(driver).await;

    server.shutdown().await
}

#[tokio::test]
async fn graphql_path_sets_content_length_on_get() -> Result<(), ApolloRouterError> {
    let (pipeline, mut handle) = tower_test::mock::pair::<router::Request, router::Response>();
    let driver = tokio::spawn(async move {
        let (request, responder) = handle.next_request().await.unwrap();
        assert_eq!(request.router_request.method(), Method::GET);
        responder.send_response(
            router::Response::fake_builder()
                .data(serde_json_bytes::json!({ "__typename": "Query" }))
                .context(request.context)
                .build()
                .unwrap(),
        );
    });
    let (server, client) = init(pipeline.boxed()).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = client
        .get(url.as_str())
        .query(&json!({ "query": "query { __typename }" }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let content_length = response.headers().get(header::CONTENT_LENGTH).cloned();
    let body = response.bytes().await.unwrap();
    assert_eq!(content_length, Some(HeaderValue::from(body.len())));
    crate::plugin::test::await_mock_driver(driver).await;

    server.shutdown().await
}

#[tokio::test]
async fn response_with_root_wildcard() -> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yay"}))
        .build();
    let example_response = expected_response.clone();

    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..3 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let conf = Configuration::fake_builder()
        .supergraph(
            crate::configuration::Supergraph::fake_builder()
                .path(String::from("/{*rest}"))
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) =
        init_with_config(router_service, Arc::new(conf), MultiMap::new()).await?;
    let url = format!(
        "{}/graphql",
        server.graphql_listen_address().as_ref().unwrap()
    );

    // Post query
    let response = client
        .post(url.as_str())
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    // Post query without path
    let response = client
        .post(
            server
                .graphql_listen_address()
                .as_ref()
                .unwrap()
                .to_string(),
        )
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    // Get query
    let response = client
        .get(url.as_str())
        .query(&json!({ "query": "query { me { name } }" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn response_with_custom_endpoint() -> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yay"}))
        .build();
    let example_response = expected_response.clone();

    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..2 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let conf = Configuration::fake_builder()
        .supergraph(
            crate::configuration::Supergraph::fake_builder()
                .path(String::from("/graphql"))
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) =
        init_with_config(router_service, Arc::new(conf), MultiMap::new()).await?;
    let url = format!(
        "{}/graphql",
        server.graphql_listen_address().as_ref().unwrap()
    );

    // Post query
    let response = client
        .post(url.as_str())
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    // Get query
    let response = client
        .get(url.as_str())
        .query(&json!({ "query": "query { me { name } }" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn response_with_custom_prefix_endpoint() -> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yay"}))
        .build();
    let example_response = expected_response.clone();
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..2 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let conf = Configuration::fake_builder()
        .supergraph(
            crate::configuration::Supergraph::fake_builder()
                .path(String::from("/{my_prefix}/graphql"))
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) =
        init_with_config(router_service, Arc::new(conf), MultiMap::new()).await?;
    let url = format!(
        "{}/prefix/graphql",
        server.graphql_listen_address().as_ref().unwrap()
    );

    // Post query
    let response = client
        .post(url.as_str())
        .body(json!({ "query": "query { me { name } }" }).to_string())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    // Get query
    let response = client
        .get(url.as_str())
        .query(&json!({ "query": "query { me { name } }" }))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response,
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn response_with_custom_endpoint_wildcard() -> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yay"}))
        .build();
    let example_response = expected_response.clone();

    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..4 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let conf = Configuration::fake_builder()
        .supergraph(
            crate::configuration::Supergraph::fake_builder()
                .path(String::from("/graphql/{*rest}"))
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) =
        init_with_config(router_service, Arc::new(conf), MultiMap::new()).await?;
    for url in &[
        format!(
            "{}/graphql/test",
            server.graphql_listen_address().as_ref().unwrap()
        ),
        format!(
            "{}/graphql/anothertest",
            server.graphql_listen_address().as_ref().unwrap()
        ),
    ] {
        // Post query
        let response = client
            .post(url.as_str())
            .body(json!({ "query": "query { me { name } }" }).to_string())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        assert_eq!(
            response.json::<graphql::Response>().await.unwrap(),
            expected_response,
        );

        // Get query
        let response = client
            .get(url.as_str())
            .query(&json!({ "query": "query { me { name } }" }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();

        assert_eq!(
            response.json::<graphql::Response>().await.unwrap(),
            expected_response,
        );
    }

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn response_failure() -> Result<(), ApolloRouterError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        let example_response = crate::error::FetchError::SubrequestHttpError {
            status_code: Some(200),
            service: "Mock service".to_string(),
            reason: "Mock error".to_string(),
        }
        .to_response();
        responder.send_response(SupergraphResponse::new_from_graphql_response(
            example_response,
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;

    let response = client
        .post(format!(
            "{}/",
            server.graphql_listen_address().as_ref().unwrap()
        ))
        .body(
            json!(
            {
              "query": "query { me { name } }",
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap()
        .json::<graphql::Response>()
        .await
        .unwrap();

    assert_response_eq_ignoring_error_id!(
        response,
        crate::error::FetchError::SubrequestHttpError {
            status_code: Some(200),
            service: "Mock service".to_string(),
            reason: "Mock error".to_string(),
        }
        .to_response()
    );
    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn cors_preflight() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .cors(Cors::builder().build())
        .supergraph(
            crate::configuration::Supergraph::fake_builder()
                .path(String::from("/graphql"))
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await?;

    let response = client
        .request(
            Method::OPTIONS,
            format!(
                "{}/graphql",
                server.graphql_listen_address().as_ref().unwrap()
            ),
        )
        .header(ACCEPT, "text/html")
        .header(ORIGIN, "https://studio.apollographql.com")
        .header(ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .header(
            ACCESS_CONTROL_REQUEST_HEADERS,
            "content-type, x-an-other-test-header, apollo-require-preflight",
        )
        .send()
        .await
        .unwrap();

    assert_header!(
        &response,
        ACCESS_CONTROL_ALLOW_ORIGIN,
        vec!["https://studio.apollographql.com"],
        "Incorrect access control allow origin header"
    );
    let headers = response.headers().get_all(ACCESS_CONTROL_ALLOW_HEADERS);
    assert_header_contains!(
        &response,
        ACCESS_CONTROL_ALLOW_HEADERS,
        &[
            "content-type",
            "x-an-other-test-header",
            "apollo-require-preflight"
        ],
        "Incorrect access control allow header header {headers:?}"
    );
    assert_header_contains!(
        &response,
        ACCESS_CONTROL_ALLOW_METHODS,
        &["GET", "POST", "OPTIONS"],
        "Incorrect access control allow methods header"
    );

    assert_eq!(response.status(), StatusCode::OK);

    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn test_previous_health_check_returns_four_oh_four() {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let (server, client) = init(crate::pipeline::from_supergraph_mock(supergraph_mock).await).await;
    let url = format!(
        "{}/.well-known/apollo/server-health",
        server.graphql_listen_address().as_ref().unwrap()
    );

    let response = client.get(url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
}

#[test(tokio::test)]
async fn it_errors_on_bad_content_type_header() -> Result<(), ApolloRouterError> {
    let query = "query";
    let operation_name = "operationName";

    let (mock, handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let (server, client) = init(router_service).await;
    let url = format!("{}", server.graphql_listen_address().as_ref().unwrap());
    let response = client
        .post(url.as_str())
        .header(CONTENT_TYPE, "application/yaml")
        .body(json!({ "query": query, "operationName": operation_name }).to_string())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE,);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static(APPLICATION_JSON.essence_str()))
    );
    assert_eq!(
        response.text().await.unwrap(),
        r#"{"errors":[{"message":"'content-type' header must be one of: \"application/json\" or \"application/graphql-response+json\"","extensions":{"code":"INVALID_CONTENT_TYPE_HEADER"}}]}"#
    );

    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(handle).await;
    Ok(())
}

#[test(tokio::test)]
async fn it_validates_get_request_content_type() -> Result<(), ApolloRouterError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        // GET with no CT, GET with json, GET with json+charset, POST with json = 4 successful calls
        for _ in 0..4 {
            let (req, responder) = handle.next_request().await.unwrap();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                graphql::Response::builder()
                    .data(json!({"response": "hey"}))
                    .build(),
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let (server, client) = init(router_service).await;
    let url = format!("{}", server.graphql_listen_address().as_ref().unwrap());

    // GET with no Content-Type → allowed
    // A separate client is needed since the default client always sends Content-Type.
    // apollo-require-preflight is needed to pass the CSRF check when there's no Content-Type.
    let no_ct_client = reqwest::Client::builder()
        .no_gzip()
        .default_headers({
            let mut h = HeaderMap::new();
            h.insert(
                ACCEPT,
                HeaderValue::from_static(APPLICATION_JSON.essence_str()),
            );
            h
        })
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = no_ct_client
        .get(url.as_str())
        .header("apollo-require-preflight", "1")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET with no Content-Type should be allowed"
    );

    // GET with application/json → allowed
    let response = client
        .get(url.as_str())
        .header(CONTENT_TYPE, "application/json")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET with application/json should be allowed"
    );

    // GET with application/json; charset=utf-8 → allowed (parameters are fine)
    let response = client
        .get(url.as_str())
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET with application/json; charset=utf-8 should be allowed"
    );

    // GET with text/plain → 400
    // apollo-require-preflight bypasses the CSRF check so the content-type check can fire.
    let response = client
        .get(url.as_str())
        .header(CONTENT_TYPE, "text/plain")
        .header("apollo-require-preflight", "1")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "GET with text/plain should be rejected"
    );
    assert_eq!(
        response.text().await.unwrap(),
        r#"{"errors":[{"message":"GET request 'content-type' header may only contain: \"application/json\"","extensions":{"code":"INVALID_CONTENT_TYPE_HEADER"}}]}"#
    );

    // GET with multipart/form-data → 400
    // apollo-require-preflight bypasses the CSRF check so the content-type check can fire.
    let response = client
        .get(url.as_str())
        .header(CONTENT_TYPE, "multipart/form-data")
        .header("apollo-require-preflight", "1")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "GET with multipart/form-data should be rejected"
    );

    // GET with application/graphql → 400
    // application/graphql triggers CORS preflight so CSRF passes it through,
    // but the content-type check should reject it.
    let response = client
        .get(url.as_str())
        .header(CONTENT_TYPE, "application/graphql")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "GET with application/graphql should be rejected"
    );

    // GET with malformed/unparseable Content-Type → 400
    // apollo-require-preflight bypasses the CSRF check so the content-type check can fire.
    let response = client
        .get(url.as_str())
        .header(CONTENT_TYPE, "invalid")
        .header("apollo-require-preflight", "1")
        .query(&[("query", "{ __typename }")])
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "GET with malformed Content-Type should be rejected"
    );

    // POST with application/json → unaffected by the GET-specific check
    let response = client
        .post(url.as_str())
        .header(CONTENT_TYPE, "application/json")
        .body(json!({ "query": "{ __typename }" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "POST with application/json should still work"
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[test(tokio::test)]
async fn it_errors_on_bad_accept_header() -> Result<(), ApolloRouterError> {
    let query = "query";
    let operation_name = "operationName";

    let (mock, handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;

    let (server, client) = init(router_service).await;
    let url = format!("{}", server.graphql_listen_address().as_ref().unwrap());
    let response = client
        .post(url.as_str())
        .header(ACCEPT, "foo/bar")
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .body(json!({ "query": query, "operationName": operation_name }).to_string())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static(APPLICATION_JSON.essence_str()))
    );
    assert_eq!(
        response.text().await.unwrap(),
        r#"{"errors":[{"message":"'accept' header must be one of: \\\"*/*\\\", \"application/json\", \"application/graphql-response+json\", \"multipart/mixed;subscriptionSpec=1.0\" or \"multipart/mixed;deferSpec=20220824\"","extensions":{"code":"INVALID_ACCEPT_HEADER"}}]}"#
    );

    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(handle).await;
    Ok(())
}

#[test(tokio::test)]
async fn it_returns_graphql_response_json_content_type_when_accepted()
-> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"__typename": "Query"}))
        .build();
    let example_response = expected_response.clone();
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        responder.send_response(SupergraphResponse::new_from_graphql_response(
            example_response,
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}", server.graphql_listen_address().as_ref().unwrap());

    let response = client
        .post(url.as_str())
        .header(ACCEPT, "application/graphql-response+json")
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .body(json!({ "query": "{ __typename }" }).to_string())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static(
            "application/graphql-response+json"
        ))
    );
    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response
    );

    server.shutdown().await?;
    driver.await.unwrap();
    Ok(())
}

#[test(tokio::test)]
async fn it_prefers_graphql_response_json_when_accepted_alongside_lower_priority_json()
-> Result<(), ApolloRouterError> {
    let expected_response = graphql::Response::builder()
        .data(json!({"__typename": "Query"}))
        .build();
    let example_response = expected_response.clone();
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        responder.send_response(SupergraphResponse::new_from_graphql_response(
            example_response,
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let url = format!("{}", server.graphql_listen_address().as_ref().unwrap());

    // The recommended Accept header for a spec-compliant GraphQL-over-HTTP client: prefer
    // application/graphql-response+json, but still accept application/json as a fallback.
    let response = client
        .post(url.as_str())
        .header(
            ACCEPT,
            "application/graphql-response+json, application/json;q=0.9",
        )
        .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
        .body(json!({ "query": "{ __typename }" }).to_string())
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE),
        Some(&HeaderValue::from_static(
            "application/graphql-response+json"
        ))
    );
    assert_eq!(
        response.json::<graphql::Response>().await.unwrap(),
        expected_response
    );

    server.shutdown().await?;
    driver.await.unwrap();
    Ok(())
}

#[test(tokio::test)]
async fn it_displays_homepage() {
    let conf = Arc::new(Configuration::fake_builder().build().unwrap());

    let (mock, handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let router_service =
        crate::pipeline::from_supergraph_mock_with_configuration(mock, conf.clone()).await;

    let (server, client) = init_with_config(router_service, conf, MultiMap::new())
        .await
        .unwrap();
    let response = client
        .get(format!(
            "{}/",
            server.graphql_listen_address().as_ref().unwrap()
        ))
        .header(ACCEPT, "text/html")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.bytes().await.unwrap(),
        home_page_content(&Homepage::fake_builder().enabled(false).build())
    );
    server.shutdown().await.unwrap();
    crate::plugin::test::assert_no_mock_calls(handle).await;
}

#[test(tokio::test)]
async fn it_doesnt_display_disabled_homepage() {
    let conf = Arc::new(
        Configuration::fake_builder()
            .homepage(
                crate::configuration::Homepage::fake_builder()
                    .enabled(false)
                    .build(),
            )
            .build()
            .unwrap(),
    );

    let (mock, handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let router_service =
        crate::pipeline::from_supergraph_mock_with_configuration(mock, conf.clone()).await;

    let (server, client) = init_with_config(router_service, conf, MultiMap::new())
        .await
        .unwrap();
    let response = client
        .get(format!(
            "{}/",
            server.graphql_listen_address().as_ref().unwrap()
        ))
        .header(ACCEPT, "text/html")
        .header(ACCEPT, "*/*")
        .send()
        .await
        .unwrap();

    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "{:?}",
        response.text().await
    );

    server.shutdown().await.unwrap();
    crate::plugin::test::assert_no_mock_calls(handle).await;
}

#[test(tokio::test)]
async fn it_answers_to_custom_endpoint() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let endpoint = service_fn(|req: router::Request| async move {
        Ok::<_, BoxError>(
            http::Response::builder()
                .status(StatusCode::OK)
                .body(format!(
                    "{} + {}",
                    req.router_request.method(),
                    req.router_request.uri().path()
                ))
                .unwrap()
                .into(),
        )
    })
    .boxed_clone();
    let mut web_endpoints = MultiMap::new();
    web_endpoints.insert(
        ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()),
        Endpoint::from_router_service("/a-custom-path".to_string(), endpoint.clone().boxed_clone()),
    );
    web_endpoints.insert(
        ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()),
        Endpoint::from_router_service("/an-other-custom-path".to_string(), endpoint.boxed_clone()),
    );

    let conf = Configuration::fake_builder().build().unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        web_endpoints,
    )
    .await?;

    for path in &["/a-custom-path", "/an-other-custom-path"] {
        let response = client
            .get(format!(
                "{}{}",
                server.graphql_listen_address().as_ref().unwrap(),
                path
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), format!("GET + {path}"));
    }

    for path in &["/a-custom-path", "/an-other-custom-path"] {
        let response = client
            .post(format!(
                "{}{}",
                server.graphql_listen_address().as_ref().unwrap(),
                path
            ))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), format!("POST + {path}"));
    }
    server.shutdown().await?;
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[test(tokio::test)]
async fn it_refuses_to_start_if_homepage_and_sandbox_are_enabled() {
    let error = Configuration::fake_builder()
        .homepage(crate::configuration::Homepage::fake_builder().build())
        .sandbox(
            crate::configuration::Sandbox::fake_builder()
                .enabled(true)
                .build(),
        )
        .build()
        .unwrap_err();

    assert_eq!(
        "sandbox and homepage cannot be enabled at the same time: disable the homepage if you want to enable sandbox",
        error.to_string()
    )
}

#[test(tokio::test)]
async fn it_refuses_to_start_if_sandbox_is_enabled_and_introspection_is_not() {
    let error = Configuration::fake_builder()
        .homepage(crate::configuration::Homepage::fake_builder().build())
        .sandbox(
            crate::configuration::Sandbox::fake_builder()
                .enabled(true)
                .build(),
        )
        .supergraph(
            crate::configuration::Supergraph::fake_builder()
                .introspection(false)
                .build(),
        )
        .build()
        .unwrap_err();

    assert_eq!(
        "sandbox and homepage cannot be enabled at the same time: disable the homepage if you want to enable sandbox",
        error.to_string()
    )
}

#[test(tokio::test)]
async fn it_refuses_to_bind_two_extra_endpoints_on_the_same_path() {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let endpoint = service_fn(|req: router::Request| async move {
        Ok::<_, BoxError>(
            http::Response::builder()
                .status(StatusCode::OK)
                .body(format!(
                    "{} + {}",
                    req.router_request.method(),
                    req.router_request.uri().path()
                ))
                .unwrap()
                .into(),
        )
    })
    .boxed_clone();

    let mut web_endpoints = MultiMap::new();
    web_endpoints.insert(
        ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()),
        Endpoint::from_router_service("/a-custom-path".to_string(), endpoint.clone().boxed_clone()),
    );
    web_endpoints.insert(
        ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()),
        Endpoint::from_router_service("/a-custom-path".to_string(), endpoint.boxed_clone()),
    );

    let conf = Configuration::fake_builder().build().unwrap();
    let error = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        web_endpoints,
    )
    .await
    .unwrap_err();

    assert_eq!(
        "tried to register two endpoints on `127.0.0.1:0/a-custom-path`",
        error.to_string()
    );
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
}

#[tokio::test]
async fn cors_origin_default() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let (server, client) = init(crate::pipeline::from_supergraph_mock(supergraph_mock).await).await;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response =
        request_cors_with_origin(&client, url.as_str(), "https://studio.apollographql.com").await;
    assert_cors_origin(response, "https://studio.apollographql.com").await;

    let response =
        request_cors_with_origin(&client, url.as_str(), "https://this.wont.work.com").await;
    assert_not_cors_origin(response, "https://this.wont.work.com");
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn cors_max_age() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .cors(Cors::builder().max_age(Duration::from_secs(100)).build())
        .build()
        .unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await?;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = request_cors_with_origin(&client, url.as_str(), "https://thisisatest.com").await;
    assert_cors_max_age(response, "100");

    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn cors_allow_any_origin() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .cors(Cors::builder().allow_any_origin(true).build())
        .build()
        .unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await?;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = request_cors_with_origin(&client, url.as_str(), "https://thisisatest.com").await;
    assert_cors_origin(response, "*").await;

    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn cors_allow_any_origin_but_no_origin_header() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .cors(Cors::builder().allow_any_origin(true).build())
        .build()
        .unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await?;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = client
        .request(Method::OPTIONS, url)
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type")
        .send()
        .await
        .unwrap();
    assert_not_cors_origin(response, "*");

    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn cors_origin_list() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let valid_origin = "https://thisoriginisallowed.com";

    let conf = Configuration::fake_builder()
        .cors(
            Cors::builder()
                .policies(vec![
                    Policy::builder()
                        .origins(vec![valid_origin.to_string()])
                        .build(),
                ])
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await?;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    let response = request_cors_with_origin(&client, url.as_str(), valid_origin).await;
    assert_cors_origin(response, valid_origin).await;

    let response =
        request_cors_with_origin(&client, url.as_str(), "https://thisoriginisinvalid").await;
    assert_not_cors_origin(response, "https://thisoriginisinvalid");

    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

#[tokio::test]
async fn cors_origin_regex() -> Result<(), ApolloRouterError> {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let apollo_subdomains = "https://([a-z0-9]+[.])*apollographql[.]com";

    let conf = Configuration::fake_builder()
        .cors(
            Cors::builder()
                .policies(vec![
                    Policy::builder()
                        .origins(vec!["https://anexactmatchorigin.com".to_string()])
                        .match_origins(vec![regex::Regex::new(apollo_subdomains).unwrap()])
                        .allow_headers(vec![
                            "content-type".into(),
                            "x-an-other-test-header".into(),
                            "apollo-require-preflight".into(),
                        ])
                        .build(),
                ])
                .build(),
        )
        .build()
        .unwrap();
    let (server, client) = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await?;
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());

    // regex tests
    let response =
        request_cors_with_origin(&client, url.as_str(), "https://www.apollographql.com").await;
    assert_cors_origin(response, "https://www.apollographql.com").await;
    let response =
        request_cors_with_origin(&client, url.as_str(), "https://staging.apollographql.com").await;
    assert_cors_origin(response, "https://staging.apollographql.com").await;
    let response =
        request_cors_with_origin(&client, url.as_str(), "https://thisshouldnotwork.com").await;
    assert_not_cors_origin(response, "https://thisshouldnotwork.com");

    // exact match tests
    let response =
        request_cors_with_origin(&client, url.as_str(), "https://anexactmatchorigin.com").await;
    assert_cors_origin(response, "https://anexactmatchorigin.com").await;

    // won't match
    let response =
        request_cors_with_origin(&client, url.as_str(), "https://thisshouldnotwork.com").await;
    assert_not_cors_origin(response, "https://thisshouldnotwork.com");

    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
    Ok(())
}

async fn request_cors_with_origin(client: &Client, url: &str, origin: &str) -> reqwest::Response {
    client
        .request(Method::OPTIONS, url)
        .header("Origin", origin)
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type")
        .send()
        .await
        .unwrap()
}

async fn assert_cors_origin(response: reqwest::Response, origin: &str) {
    if !response.status().is_success() {
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "Failed to get response body".to_string());
        println!("Response status: {status}");
        println!("Response headers: {headers:?}");
        println!("Response body: {body}");
        panic!("Response status is not success: {status}");
    }
    let headers = response.headers();
    assert_headers_valid(&response);
    assert!(origin_valid(headers, origin));
}

fn assert_not_cors_origin(response: reqwest::Response, origin: &str) {
    assert!(response.status().is_success());
    let headers = response.headers();
    assert!(!origin_valid(headers, origin));
}

fn assert_cors_max_age(response: reqwest::Response, max_age: &str) {
    assert!(response.status().is_success());
    assert_headers_valid(&response);
    assert_header_contains!(response, ACCESS_CONTROL_MAX_AGE, &[max_age]);
}

fn assert_headers_valid(response: &reqwest::Response) {
    assert_header_contains!(response, ACCESS_CONTROL_ALLOW_METHODS, &["POST"]);
    assert_header_contains!(response, ACCESS_CONTROL_ALLOW_HEADERS, &["content-type"]);
}

fn origin_valid(headers: &HeaderMap, origin: &str) -> bool {
    headers
        .get("access-control-allow-origin")
        .map(|h| h.to_str().map(|o| o == origin).unwrap_or_default())
        .unwrap_or_default()
}

#[test(tokio::test)]
async fn response_shape() -> Result<(), ApolloRouterError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        responder.send_response(SupergraphResponse::new_from_graphql_response(
            graphql::Response::builder()
                .data(json!({
                    "test": "hello"
                }))
                .build(),
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let query = json!(
    {
      "query": "query { me { name } }",
    });
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());
    let response = client
        .post(&url)
        .body(query.to_string())
        .send()
        .await
        .unwrap();

    println!("response: {response:?}");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static(APPLICATION_JSON.essence_str()))
    );

    assert_eq!(
        response.text().await.unwrap(),
        serde_json::to_string(&json!({
            "data": {
                "test": "hello"
            },
        }))
        .unwrap()
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[test(tokio::test)]
async fn deferred_response_shape() -> Result<(), ApolloRouterError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        let body = stream::iter(vec![
            graphql::Response::builder()
                .data(json!({
                    "me": "id",
                }))
                .has_next(true)
                .build(),
            graphql::Response::builder()
                .incremental(vec![
                    graphql::IncrementalResponse::builder()
                        .data(json!({
                            "name": "Ada"
                        }))
                        .path(Path::from("me"))
                        .build(),
                ])
                .has_next(true)
                .build(),
            graphql::Response::builder().has_next(false).build(),
        ])
        .boxed();
        responder.send_response(SupergraphResponse::new_from_response(
            http::Response::builder().status(200).body(body).unwrap(),
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let query = json!(
    {
      "query": "query { me { id ... @defer { name } } }",
    });
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());
    let mut response = client
        .post(&url)
        .body(query.to_string())
        .header(ACCEPT, HeaderValue::from_static(MULTIPART_DEFER_ACCEPT))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static(MULTIPART_DEFER_CONTENT_TYPE))
    );

    let first = response.chunk().await.unwrap().unwrap();
    assert_eq!(
        std::str::from_utf8(&first).unwrap(),
        "\r\n--graphql\r\ncontent-type: application/json\r\n\r\n{\"data\":{\"me\":\"id\"},\"hasNext\":true}\r\n--graphql"
    );

    let second = response.chunk().await.unwrap().unwrap();
    assert_eq!(
        std::str::from_utf8(&second).unwrap(),
        "\r\ncontent-type: application/json\r\n\r\n{\"hasNext\":true,\"incremental\":[{\"data\":{\"name\":\"Ada\"},\"path\":[\"me\"]}]}\r\n--graphql"
    );

    let third = response.chunk().await.unwrap().unwrap();
    assert_eq!(
        std::str::from_utf8(&third).unwrap(),
        "\r\ncontent-type: application/json\r\n\r\n{\"hasNext\":false}\r\n--graphql--\r\n"
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[test(tokio::test)]
async fn multipart_response_shape_with_one_chunk() -> Result<(), ApolloRouterError> {
    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        let (req, responder) = handle.next_request().await.unwrap();
        let body = stream::iter(vec![
            graphql::Response::builder()
                .data(json!({
                    "me": "name",
                }))
                .has_next(false)
                .build(),
        ])
        .boxed();
        responder.send_response(SupergraphResponse::new_from_response(
            http::Response::builder().status(200).body(body).unwrap(),
            req.context,
        ));
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let (server, client) = init(router_service).await;
    let query = json!(
    {
      "query": "query { me { name } }",
    });
    let url = format!("{}/", server.graphql_listen_address().as_ref().unwrap());
    let mut response = client
        .post(&url)
        .body(query.to_string())
        .header(ACCEPT, HeaderValue::from_static(MULTIPART_DEFER_ACCEPT))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static(MULTIPART_DEFER_CONTENT_TYPE))
    );

    let first = response.chunk().await.unwrap().unwrap();
    assert_eq!(
        std::str::from_utf8(&first).unwrap(),
        "\r\n--graphql\r\ncontent-type: application/json\r\n\r\n{\"data\":{\"me\":\"name\"},\"hasNext\":false}\r\n--graphql--\r\n"
    );

    server.shutdown().await?;
    crate::plugin::test::await_mock_driver(driver).await;
    Ok(())
}

#[tokio::test]
async fn it_supports_server_restart() {
    let configuration = Arc::new(
        Configuration::fake_builder()
            .supergraph(
                Supergraph::fake_builder()
                    .listen(SocketAddr::from_str("127.0.0.1:4010").unwrap())
                    .build(),
            )
            .build()
            .unwrap(),
    );

    let server_factory = AxumHttpServerFactory::new();
    let (service, _) = tower_test::mock::spawn();

    let supergraph_service_factory = TestRouterFactory {
        inner: service.into_inner(),
        plugins: Default::default(),
    };

    let (all_connections_stopped_sender, _) = mpsc::channel::<()>(1);

    let server = server_factory
        .create(
            supergraph_service_factory.clone(),
            configuration,
            None,
            vec![],
            MultiMap::new(),
            Arc::new(LicenseState::default()),
            all_connections_stopped_sender,
        )
        .await
        .expect("Failed to create server factory");

    assert_eq!(
        ListenAddr::SocketAddr(SocketAddr::from_str("127.0.0.1:4010").unwrap()),
        server.graphql_listen_address().clone().unwrap()
    );

    // change the listenaddr
    let new_configuration = Arc::new(
        Configuration::fake_builder()
            .supergraph(
                Supergraph::fake_builder()
                    .listen(SocketAddr::from_str("127.0.0.1:4020").unwrap())
                    .build(),
            )
            .build()
            .unwrap(),
    );

    let new_server = server
        .restart(
            &server_factory,
            supergraph_service_factory,
            new_configuration,
            MultiMap::new(),
            Arc::new(LicenseState::default()),
        )
        .await
        .unwrap();

    assert_eq!(
        ListenAddr::SocketAddr(SocketAddr::from_str("127.0.0.1:4020").unwrap()),
        new_server.graphql_listen_address().clone().unwrap()
    );
}

#[tokio::test]
async fn it_keeps_the_pipeline_of_a_connection_accepted_before_a_reload() {
    let (old_pipeline, mut old_handle) =
        tower_test::mock::pair::<router::Request, router::Response>();
    let (new_pipeline, mut new_handle) =
        tower_test::mock::pair::<router::Request, router::Response>();
    let server_factory = AxumHttpServerFactory::new();
    let (all_connections_stopped_sender, _) = mpsc::channel::<()>(1);

    let server = server_factory
        .create(
            TestRouterFactory {
                inner: old_pipeline,
                plugins: Default::default(),
            },
            Arc::new(Configuration::fake_builder().build().unwrap()),
            None,
            vec![],
            MultiMap::new(),
            Arc::new(LicenseState::Unlicensed),
            all_connections_stopped_sender,
        )
        .await
        .expect("failed to create server");
    let listen = server.graphql_listen_address().clone().unwrap();
    let url = listen.to_string();

    let in_flight = tokio::spawn(
        Client::new()
            .post(&url)
            .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
            .body(json!({ "query": "query { old }" }).to_string())
            .send(),
    );
    let (request, responder) = old_handle
        .next_request()
        .await
        .expect("the request reaches the pipeline it was accepted with");

    let server = server
        .restart(
            &server_factory,
            TestRouterFactory {
                inner: new_pipeline,
                plugins: Default::default(),
            },
            // Reloading onto the address the server bound keeps its listener.
            Arc::new(
                Configuration::fake_builder()
                    .supergraph(Supergraph::fake_builder().listen(listen).build())
                    .build()
                    .unwrap(),
            ),
            MultiMap::new(),
            Arc::new(LicenseState::Unlicensed),
        )
        .await
        .expect("failed to restart server");

    responder.send_response(
        router::Response::http_response_builder()
            .response(
                http::Response::builder()
                    .body(router::body::from_bytes(r#"{"data":{"old":true}}"#))
                    .unwrap(),
            )
            .context(request.context)
            .build()
            .unwrap(),
    );
    let response = in_flight.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), r#"{"data":{"old":true}}"#);

    let mut after_reload = tokio::spawn(
        Client::new()
            .post(&url)
            .header(CONTENT_TYPE, APPLICATION_JSON.essence_str())
            .body(json!({ "query": "query { new }" }).to_string())
            .send(),
    );
    tokio::select! {
        Some(_) = old_handle.next_request() => {
            panic!("a connection accepted after the reload reached the old pipeline")
        }
        response = &mut after_reload => {
            panic!("the request after the reload reached no pipeline: {response:?}")
        }
        Some((request, responder)) = new_handle.next_request() => {
            responder.send_response(
                router::Response::http_response_builder()
                    .response(
                        http::Response::builder()
                            .body(router::body::from_bytes(r#"{"data":{"new":true}}"#))
                            .unwrap(),
                    )
                    .context(request.context)
                    .build()
                    .unwrap(),
            );
        }
    }
    let response = after_reload.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), r#"{"data":{"new":true}}"#);

    server.shutdown().await.unwrap();
}

/// A counter of how many GraphQL responses have been sent by an Apollo Router
///
/// When `@defer` is used, it should increment multiple times for a single HTTP request.
#[derive(Clone, Default)]
struct GraphQLResponseCounter(Arc<AtomicU32>);

impl GraphQLResponseCounter {
    fn increment(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn get(&self) -> u32 {
        self.0.load(Ordering::SeqCst)
    }
}

enum RequestType {
    Compressed,
    Deferred,
}

async fn http_compressed_service() -> impl Service<
    http::Request<serde_json::Value>,
    Response = http::Response<MaybeMultipart<serde_json::Value>>,
    Error = BoxError,
> {
    let counter = GraphQLResponseCounter::default();
    let service = TestHarness::builder()
        .configuration_json(json!({
            "include_subgraph_errors": {
                "all": true
            },
        }))
        .unwrap()
        .supergraph_hook(move |service| {
            let counter = counter.clone();
            service
                .map_response(move |mut response| {
                    response.response.extensions_mut().insert(counter.clone());
                    response.map_stream(move |graphql_response| {
                        counter.increment();
                        graphql_response
                    })
                })
                .boxed_clone()
        })
        .build_http_service()
        .await
        .unwrap()
        .map_err(Into::into);

    let service = http_client::response_decompression(service)
        .map_request(|mut req: http::Request<crate::services::router::Body>| {
            req.headers_mut().append(
                ACCEPT,
                HeaderValue::from_static(APPLICATION_JSON.essence_str()),
            );
            req
        })
        .map_future(|future| async {
            let response: http::Response<Pin<Box<dyn AsyncRead + Send>>> = future.await?;
            let (parts, mut body) = response.into_parts();

            let mut vec = Vec::new();
            body.read_to_end(&mut vec).await.unwrap();
            let body = MaybeMultipart::NotMultipart(vec);
            Ok(http::Response::from_parts(parts, body))
        });
    http_client::json(service)
}

async fn http_deferred_service() -> impl Service<
    http::Request<serde_json::Value>,
    Response = http::Response<MaybeMultipart<serde_json::Value>>,
    Error = BoxError,
> {
    let counter = GraphQLResponseCounter::default();
    let service = TestHarness::builder()
        .configuration_json(json!({
            "include_subgraph_errors": {
                "all": true
            }
        }))
        .unwrap()
        .supergraph_hook(move |service| {
            let counter = counter.clone();
            service
                .map_response(move |mut response| {
                    response.response.extensions_mut().insert(counter.clone());
                    response.map_stream(move |graphql_response| {
                        counter.increment();
                        graphql_response
                    })
                })
                .boxed_clone()
        })
        .build_http_service()
        .await
        .unwrap()
        .map_err(Into::into)
        .map_response(|response: http::Response<axum::body::Body>| {
            let response = response.map(|body| {
                // Convert from axum's BoxBody to AsyncBufRead
                let mut body = body.into_data_stream();
                let stream = poll_fn(move |ctx| body.poll_next_unpin(ctx))
                    .map(|result| result.map_err(io::Error::other));
                StreamReader::new(stream)
            });
            response.map(|body| Box::pin(body) as _)
        });

    let service = http_client::defer_spec_20220824_multipart(service);

    http_client::json(service)
}

/// Creates an Apollo Router as an HTTP-level Tower service and makes one request.
async fn make_request(
    request_body: serde_json::Value,
    request_type: RequestType,
) -> http::Response<MaybeMultipart<serde_json::Value>> {
    let request = http::Request::builder()
        .method(http::Method::POST)
        .header("host", "127.0.0.1")
        .body(request_body)
        .unwrap();
    match request_type {
        RequestType::Compressed => http_compressed_service()
            .await
            .oneshot(request)
            .await
            .unwrap(),
        RequestType::Deferred => http_deferred_service()
            .await
            .oneshot(request)
            .await
            .unwrap(),
    }
}

fn assert_compressed<B>(response: &http::Response<B>, expected: bool) {
    assert_eq!(
        response
            .extensions()
            .get::<http_client::ResponseBodyWasCompressed>()
            .map(|e| e.0)
            .unwrap_or_default(),
        expected
    )
}

#[tokio::test]
async fn test_compressed_response() {
    let response = make_request(
        json!({
            "query": "
                query TopProducts($first: Int) { 
                    topProducts(first: $first) { 
                        upc 
                        name 
                        reviews { 
                            id 
                            product { name } 
                            author { id name } 
                        } 
                    } 
                }
            ",
            "variables": {"first": 2_u32},
        }),
        RequestType::Compressed,
    )
    .await;
    assert_compressed(&response, true);
    let status = response.status().as_u16();
    let graphql_response = response.into_body().expect_not_multipart();
    assert_eq!(graphql_response["errors"], json!(null));
    assert_eq!(status, 200);
}

#[tokio::test]
async fn test_defer_is_not_buffered() {
    let mut response = make_request(
        json!({
            "query": "
                query TopProducts($first: Int) { 
                    topProducts(first: $first) { 
                        upc 
                        name 
                        reviews { 
                            id 
                            product { name } 
                            ... @defer { author { id name } }
                        } 
                    } 
                }
            ",
            "variables": {"first": 2_u32},
        }),
        RequestType::Deferred,
    )
    .await;
    assert_compressed(&response, false);
    let status = response.status().as_u16();
    assert_eq!(status, 200);
    let counter: GraphQLResponseCounter = response.extensions_mut().remove().unwrap();
    let parts = response.into_body().expect_multipart();

    let (parts, counts): (Vec<_>, Vec<_>) = parts.map(|part| (part, counter.get())).unzip().await;
    let parts = serde_json::Value::Array(parts);
    insta::assert_json_snapshot!(parts);

    // Non-regression test for https://github.com/apollographql/router/issues/1572
    //
    // With unpatched async-compression 0.3.14 as used by tower-http 0.3.4,
    // `counts` is `[2, 2]` since both parts have to be generated on the server side
    // before the first one reaches the client.
    //
    // Conversely, observing the value `1` after receiving the first part
    // means the didn't wait for all parts to be in the compression buffer
    // before sending any.
    assert_eq!(counts, [1, 2]);
}

/// Verifies that compression does not buffer `@defer` parts by gating the deferred subgraph
/// ("accounts", which is only called for the deferred `author` field) until after the first part is
/// read. If compression buffered across chunks, `count_after_first` would be 2.
#[tokio::test]
async fn test_defer_is_not_buffered_with_compression() {
    // The "accounts" subgraph is only called for the deferred `author` field. Block it until
    // we've confirmed the first part arrived with count=1.
    let (unblock_tx, unblock_rx) = tokio::sync::oneshot::channel::<()>();
    let users_gate = Arc::new(std::sync::Mutex::new(Some(unblock_rx)));

    let counter = GraphQLResponseCounter::default();
    let counter_for_hook = counter.clone();
    let gate_for_hook = Arc::clone(&users_gate);

    let service = TestHarness::builder()
        .configuration_json(json!({"include_subgraph_errors": {"all": true}}))
        .unwrap()
        .supergraph_hook(move |service| {
            let counter = counter_for_hook.clone();
            service
                .map_response(move |mut response| {
                    response.response.extensions_mut().insert(counter.clone());
                    response.map_stream(move |graphql_response| {
                        counter.increment();
                        graphql_response
                    })
                })
                .boxed_clone()
        })
        .subgraph_hook(move |name, service| {
            if name != "accounts" {
                return service;
            }
            let gate = Arc::clone(&gate_for_hook);
            service
                .map_future(move |future| {
                    let gate = Arc::clone(&gate);
                    async move {
                        let rx = gate.lock().unwrap().take();
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                        future.await
                    }
                })
                .boxed_clone()
        })
        .build_http_service()
        .await
        .unwrap()
        .map_err(Into::into);

    let service = http_client::response_decompression(service);
    let service = http_client::defer_spec_20220824_multipart(service);
    let service = http_client::json(service);

    let request = http::Request::builder()
        .method(http::Method::POST)
        .header("host", "127.0.0.1")
        .body(json!({
            "query": "query TopProducts($first: Int) { topProducts(first: $first) { upc name reviews { id product { name } ... @defer { author { id name } } } } }",
            "variables": {"first": 2_u32},
        }))
        .unwrap();

    let mut response = service.oneshot(request).await.unwrap();
    assert_compressed(&response, true);
    assert_eq!(response.status().as_u16(), 200);

    let counter: GraphQLResponseCounter = response.extensions_mut().remove().unwrap();
    let mut parts = response.into_body().expect_multipart();

    let first_part: serde_json::Value = parts.next().await.expect("first part");
    let count_after_first = counter.get();

    // Release the deferred subgraph now that the first part is in hand.
    let _ = unblock_tx.send(());

    let second_part: serde_json::Value = parts.next().await.expect("second part");
    let count_after_second = counter.get();

    let all_parts = serde_json::Value::Array(vec![first_part, second_part]);
    insta::assert_json_snapshot!(all_parts);

    assert_eq!(
        count_after_first, 1,
        "first part arrived before deferred fragment was generated"
    );
    assert_eq!(
        count_after_second, 2,
        "second part arrived after deferred fragment was generated"
    );
}

#[tokio::test]
#[cfg(unix)]
async fn listening_to_unix_socket() {
    let temp_dir = tempfile::tempdir().unwrap();
    let expected_response = graphql::Response::builder()
        .data(json!({"response": "yay"}))
        .build();
    let example_response = expected_response.clone();

    let (mock, mut handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let driver = tokio::spawn(async move {
        for _ in 0..2 {
            let (req, responder) = handle.next_request().await.unwrap();
            let example_response = example_response.clone();
            responder.send_response(SupergraphResponse::new_from_graphql_response(
                example_response,
                req.context,
            ));
        }
    });
    let router_service = crate::pipeline::from_supergraph_mock(mock).await;
    let server = init_unix(router_service, &temp_dir).await;

    let output = send_to_unix_socket(
        server.graphql_listen_address().as_ref().unwrap(),
        Method::POST,
        r#"{"query":"query { me { name } }"}"#,
    )
    .await;

    assert_eq!(
        serde_json::from_str::<graphql::Response>(&output).unwrap(),
        expected_response,
    );

    // Get query
    let output = send_to_unix_socket(
        server.graphql_listen_address().as_ref().unwrap(),
        Method::GET,
        r#"/?query=query%7Bme%7Bname%7D%7D"#,
    )
    .await;

    assert_eq!(
        serde_json::from_str::<graphql::Response>(&output).unwrap(),
        expected_response,
    );

    server.shutdown().await.unwrap();
    crate::plugin::test::await_mock_driver(driver).await;
}

#[cfg(unix)]
pin_project! {
    /// Wrapper around [`tokio::net::UnixStream`].
    #[derive(Debug)]
    struct UnixStream {
        #[pin]
        unix_stream: tokio::net::UnixStream,
    }
}

#[cfg(unix)]
impl UnixStream {
    async fn connect(path: impl AsRef<std::path::Path>) -> io::Result<Self> {
        let unix_stream = tokio::net::UnixStream::connect(path).await?;
        Ok(Self { unix_stream })
    }
}

#[cfg(unix)]
impl AsyncWrite for UnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        self.project().unix_stream.poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        self.project().unix_stream.poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        self.project().unix_stream.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<Result<usize, std::io::Error>> {
        self.project().unix_stream.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.unix_stream.is_write_vectored()
    }
}

#[cfg(unix)]
impl hyper::rt::Write for UnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize, io::Error>> {
        self.project().unix_stream.poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        self.project().unix_stream.poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), io::Error>> {
        self.project().unix_stream.poll_shutdown(cx)
    }
}

#[cfg(unix)]
impl AsyncRead for UnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.project().unix_stream.poll_read(cx, buf)
    }
}

#[cfg(unix)]
impl hyper::rt::Read for UnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: ReadBufCursor<'_>,
    ) -> Poll<Result<(), io::Error>> {
        let mut t = TokioIo::new(self.project().unix_stream);
        Pin::new(&mut t).poll_read(cx, buf)
    }
}

#[cfg(unix)]
async fn send_to_unix_socket(addr: &ListenAddr, method: Method, body: &str) -> String {
    let stream = UnixStream::connect(addr.to_string()).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(stream).await.unwrap();
    tokio::task::spawn(async move {
        if let Err(err) = conn.await {
            println!("Connection failed: {err:?}");
        }
    });

    let mut request = http::Request::builder()
        .method(method.clone())
        .header("Host", "localhost:4100")
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .body(body.to_string())
        .unwrap();
    if method == Method::GET {
        *request.uri_mut() = body.parse().unwrap();
    }

    let response = sender.send_request(request).await.unwrap();
    let body = response.collect().await.unwrap().to_bytes();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn test_sneaky_supergraph_and_health_check_configuration() {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .health_check(
            HealthCheck::builder()
                .listen(ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()))
                .enabled(true)
                .build(),
        )
        .supergraph(Supergraph::fake_builder().path("/health").build()) // here be dragons
        .build()
        .unwrap();

    // Manually add the endpoints, since they are only created if the health-check plugin is
    // enabled and that won't happen in init_with_config()
    let endpoint = service_fn(|req: router::Request| async move {
        Ok::<_, BoxError>(
            http::Response::builder()
                .status(StatusCode::OK)
                .body(format!(
                    "{} + {}",
                    req.router_request.method(),
                    req.router_request.uri().path()
                ))
                .unwrap()
                .into(),
        )
    })
    .boxed_clone();
    let mut web_endpoints = MultiMap::new();
    web_endpoints.insert(
        ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()),
        Endpoint::from_router_service("/health".to_string(), endpoint.boxed_clone()),
    );

    let error = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        web_endpoints,
    )
    .await
    .unwrap_err();

    assert_eq!(
        "tried to register two endpoints on `127.0.0.1:0/health`",
        error.to_string()
    );
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
}

#[tokio::test]
async fn test_sneaky_supergraph_and_disabled_health_check_configuration() {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .health_check(
            HealthCheck::builder()
                .listen(ListenAddr::SocketAddr("127.0.0.1:0".parse().unwrap()))
                .enabled(false)
                .build(),
        )
        .supergraph(Supergraph::fake_builder().path("/health").build())
        .build()
        .unwrap();
    let _ = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await
    .unwrap();
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
}

#[tokio::test]
async fn test_supergraph_and_health_check_same_port_different_listener() {
    let (supergraph_mock, supergraph_handle) = tower_test::mock::pair::<
        crate::services::supergraph::Request,
        crate::services::supergraph::Response,
    >();
    let conf = Configuration::fake_builder()
        .health_check(
            HealthCheck::builder()
                .listen(ListenAddr::SocketAddr("127.0.0.1:4013".parse().unwrap()))
                .enabled(true)
                .build(),
        )
        .supergraph(
            Supergraph::fake_builder()
                .listen(ListenAddr::SocketAddr("0.0.0.0:4013".parse().unwrap()))
                .build(),
        )
        .build()
        .unwrap();
    let error = init_with_config(
        crate::pipeline::from_supergraph_mock(supergraph_mock).await,
        Arc::new(conf),
        MultiMap::new(),
    )
    .await
    .unwrap_err();

    assert_eq!(
        "tried to bind 0.0.0.0 and 127.0.0.1 on port 4013",
        error.to_string()
    );
    crate::plugin::test::assert_no_mock_calls(supergraph_handle).await;
}
