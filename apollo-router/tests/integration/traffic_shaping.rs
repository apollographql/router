use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use bytes::Bytes;
use http::StatusCode;
use http::header::CONNECTION;
use http::header::CONTENT_TYPE;
use http::header::HOST;
use http::header::RETRY_AFTER;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper_util::rt::TokioIo;
use insta::assert_yaml_snapshot;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as OtlpValue;
use parking_lot::Mutex;
use prost::Message;
use rstest::rstest;
use serde_json::Value;
use serde_json::json;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::BoxError;
use wiremock::MockServer;
use wiremock::ResponseTemplate;

use crate::integration::IntegrationTest;
use crate::integration::common::Query;
use crate::integration::common::Telemetry;
use crate::integration::common::graph_os_enabled;
use crate::integration::telemetry::otlp::mock_otlp_server;

const PRODUCT_QUERY: &[u8] = br#"{"query":"{ topProducts { name } }"}"#;
const LOCAL_QUERY: &[u8] = br#"{"query":"{ __typename }"}"#;

const QOS_TELEMETRY: &str = r#"
            telemetry:
                exporters:
                    metrics:
                        prometheus:
                            enabled: true
                            path: /metrics
                    tracing:
                        common:
                            sampler: always_on
                        otlp:
                            enabled: true
                            protocol: http
                            endpoint: ${env.TEST_CONFIG_COLLECTOR_ENDPOINT}
                            batch_processor:
                                scheduled_delay: 10ms
"#;

async fn assert_qos_telemetry(
    router: &IntegrationTest,
    collector: &MockServer,
    label: &str,
    accepted: usize,
    rejected: usize,
) -> Result<(), BoxError> {
    let metrics = router
        .get_metrics_response()
        .await?
        .error_for_status()?
        .text()
        .await?;
    for (status, count) in [("accepted", accepted), ("rejected", rejected)] {
        let name = format!(r#"limit_name="{label}""#);
        let status = format!(r#"limit_status="{status}""#);
        let samples: Vec<_> = metrics
            .lines()
            .filter_map(|line| line.strip_prefix("apollo_platform_qos_limits_requests_total{"))
            .filter_map(|line| line.rsplit_once("} "))
            .filter(|(labels, _)| {
                labels.contains(r#"limit_kind="rate""#)
                    && labels.contains(&name)
                    && labels.contains(&status)
            })
            .map(|(_, value)| value)
            .collect();
        assert_eq!(samples, [count.to_string()], "{name}, {status}");
    }

    timeout(Duration::from_secs(10), async {
        loop {
            let requests = collector.received_requests().await.ok_or("missing OTLP requests")?;
            let mut spans = Vec::new();
            for request in requests.iter().filter(|request| request.url.path() == "/v1/traces") {
                let batch = ExportTraceServiceRequest::decode(request.body.as_slice())?;
                for span in batch.resource_spans.into_iter()
                    .flat_map(|resource| resource.scope_spans)
                    .flat_map(|scope| scope.spans)
                    .filter(|span| span.name == "apollo.qos.rate_limit")
                {
                    let attribute = |key| {
                        span.attributes.iter().find(|attribute| attribute.key == key)
                            .and_then(|attribute| attribute.value.as_ref()?.value.as_ref())
                    };
                    if matches!(attribute("apollo.qos.rate_limit.name"), Some(OtlpValue::StringValue(name)) if name == label) {
                        let exceeded = attribute("apollo.qos.rate_limit.exceeded");
                        assert!(matches!(exceeded, None | Some(OtlpValue::BoolValue(true))), "{span:?}");
                        spans.push(exceeded.is_some());
                    }
                }
            }
            if spans.len() >= accepted + rejected {
                assert_eq!(spans.len(), accepted + rejected, "{label}");
                assert_eq!(spans.into_iter().filter(|exceeded| *exceeded).count(), rejected, "{label}");
                return Ok::<_, BoxError>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_router_timeout() -> Result<(), BoxError> {
    let mut router = IntegrationTest::builder()
        .config(
            r#"
            telemetry:
                exporters:
                    metrics:
                        prometheus:
                            enabled: true
                            path: /metrics
            traffic_shaping:
                router:
                    timeout: 1ns
            "#,
        )
        .responder(ResponseTemplate::new(500).set_delay(Duration::from_millis(20)))
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_trace_id, response) = router.execute_default_query().await;
    assert_eq!(response.status(), 504);
    let response = response.text().await?;
    let body: Value = serde_json::from_str(&response)?;
    assert_eq!(body["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT");
    assert_yaml_snapshot!(response);

    router.assert_metrics_contains(r#"http_server_request_duration_seconds_count{error_type="Gateway Timeout",http_request_method="POST",http_response_status_code="504""#, None).await;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_subgraph_timeout() -> Result<(), BoxError> {
    let mut router = IntegrationTest::builder()
        .config(
            r#"
            telemetry:
                exporters:
                    metrics:
                        prometheus:
                            enabled: true
                            path: /metrics
            include_subgraph_errors:
                all: true
            traffic_shaping:
                all:
                    timeout: 1ns
            "#,
        )
        .responder(ResponseTemplate::new(500).set_delay(Duration::from_millis(20)))
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_trace_id, response) = router.execute_default_query().await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    assert!(response.contains("GATEWAY_TIMEOUT"));
    assert_yaml_snapshot!(response);

    // We need to add support for http.client metrics ROUTER-991
    //router.assert_metrics_contains(r#"apollo_router_graphql_error_total{code="REQUEST_TIMEOUT",otel_scope_name="apollo/router"} 1"#, None).await;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_connector_timeout() -> Result<(), BoxError> {
    let mut router = IntegrationTest::builder()
        .config(
            r#"
            telemetry:
                exporters:
                    metrics:
                        prometheus:
                            enabled: true
                            path: /metrics
            traffic_shaping:
                connector:
                    sources:
                        connectors.jsonPlaceholder:
                            timeout: 1ns
            include_subgraph_errors:
                all: true
            "#,
        )
        .supergraph(PathBuf::from_iter([
            "..",
            "apollo-router",
            "tests",
            "fixtures",
            "connectors",
            "quickstart.graphql",
        ]))
        .responder(ResponseTemplate::new(500).set_delay(Duration::from_millis(20)))
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_trace_id, response) = router
        .execute_query(
            Query::builder()
                .body(json!({"query":"query ExampleQuery {posts{id}}","variables":{}}))
                .build(),
        )
        .await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    assert!(response.contains("GATEWAY_TIMEOUT"));
    assert_yaml_snapshot!(response);

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_router_timeout_operation_name_in_tracing() -> Result<(), BoxError> {
    let subgraph_calls = Arc::new(AtomicUsize::new(0));
    let mut router = IntegrationTest::builder()
        .config(
            r#"
            traffic_shaping:
                router:
                    # The operation name only reaches the span once the query is parsed, so
                    # the timeout must leave time for the first parse, which also starts the
                    # compute job thread pool, and for the subgraph call counted below.
                    timeout: 2s
            "#,
        )
        .subgraph_callback(Box::new({
            let subgraph_calls = subgraph_calls.clone();
            move || {
                subgraph_calls.fetch_add(1, Ordering::Relaxed);
            }
        }))
        .responder(ResponseTemplate::new(500).set_delay(Duration::from_secs(5)))
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_trace_id, response) = router
        .execute_query(
            Query::builder()
                .body(json!({
                    "query": "query UniqueName { topProducts { name } }"
                }))
                .build(),
        )
        .await;
    assert_eq!(subgraph_calls.load(Ordering::Relaxed), 1);
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let body: Value = response.json().await?;
    assert_eq!(body["errors"][0]["extensions"]["code"], "GATEWAY_TIMEOUT");

    router
        .wait_for_log_message(r#""otel.name":"query UniqueName""#)
        .await;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_router_custom_metric() -> Result<(), BoxError> {
    if !graph_os_enabled() {
        return Ok(());
    }

    let mut router = IntegrationTest::builder()
        .telemetry(Telemetry::Otlp { endpoint: None })
        .config(
            r#"
            telemetry:
                exporters:
                    metrics:
                        prometheus:
                            enabled: true
                            path: /metrics
                instrumentation:
                    instruments:
                        router:
                            http.server.request.duration:
                                attributes:
                                    # Standard attributes
                                    http.response.status_code: true
                                    graphql.error:
                                        on_graphql_error: true
            traffic_shaping:
                router:
                    timeout: 1ns
            "#,
        )
        .responder(ResponseTemplate::new(500).set_delay(Duration::from_millis(20)))
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_trace_id, response) = router
        .execute_query(Query::default().with_bad_query())
        .await;
    let response = response.text().await?;
    assert!(response.contains("MISSING_QUERY_STRING"));
    router.assert_metrics_contains(r#"http_server_request_duration_seconds_count{error_type="Bad Request",graphql_error="true",http_request_method="POST",http_response_status_code="400""#, None).await;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_router_rate_limit() -> Result<(), BoxError> {
    let mut router = IntegrationTest::builder()
        .config(
            r#"
            telemetry:
                exporters:
                    metrics:
                        prometheus:
                            enabled: true
                            path: /metrics
            traffic_shaping:
                router:
                    global_rate_limit:
                        capacity: 1
                        interval: 10min
            "#,
        )
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_, response) = router.execute_default_query().await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    assert!(!response.contains("REQUEST_RATE_LIMITED"));
    assert_yaml_snapshot!(response);

    let (_, response) = router.execute_default_query().await;
    assert_eq!(response.status(), 503);
    assert!(response.headers().get(RETRY_AFTER).is_none());
    let response = response.text().await?;
    assert_rate_rejection(
        StatusCode::SERVICE_UNAVAILABLE,
        &serde_json::from_str(&response)?,
    );
    assert_yaml_snapshot!(response);

    router.assert_metrics_contains(r#"http_server_request_duration_seconds_count{error_type="Service Unavailable",http_request_method="POST",http_response_status_code="503""#, None).await;

    router.graceful_shutdown().await;
    Ok(())
}

async fn query_on_fresh_socket(
    address: SocketAddr,
    query: &'static [u8],
) -> Result<(u16, StatusCode, Value), BoxError> {
    timeout(Duration::from_secs(10), async {
        let stream = TcpStream::connect(address).await?;
        let port = stream.local_addr()?.port();
        let (mut sender, connection) =
            hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
        let request = http::Request::post("/")
            .header(HOST, address.to_string())
            .header(CONTENT_TYPE, "application/json")
            .header(CONNECTION, "close")
            .body(Full::new(Bytes::from_static(query)))?;
        let response = async move {
            let response = sender.send_request(request).await?;
            let status = response.status();
            let body = serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
            Ok::<_, BoxError>((port, status, body))
        };
        // Drive the connection in this future so aborting the query closes its socket.
        let (response, ()) =
            tokio::try_join!(response, async { connection.await.map_err(BoxError::from) })?;
        Ok(response)
    })
    .await?
}

fn assert_rate_rejection(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["errors"][0]["extensions"]["code"],
        "REQUEST_RATE_LIMITED"
    );
    assert_eq!(
        body["errors"][0]["message"],
        "Your request has been rate limited"
    );
}

fn assert_concurrency_rejection(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        body["errors"][0]["extensions"]["code"],
        "REQUEST_CONCURRENCY_LIMITED"
    );
    assert_eq!(
        body["errors"][0]["message"],
        "Your request has been concurrency limited"
    );
}

fn hold_first_subgraph_call(
    calls: Arc<AtomicUsize>,
    arrived: Arc<Notify>,
    hold: Receiver<()>,
) -> impl Fn() + Send + Sync {
    let hold = Mutex::new(Some(hold));
    move || {
        calls.fetch_add(1, Ordering::Relaxed);
        if let Some(hold) = hold.lock().take() {
            arrived.notify_one();
            // Wiremock responds synchronously. Bound the hold if the test fails.
            let _ = hold.recv_timeout(Duration::from_secs(15));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_router_shared_admission() -> Result<(), BoxError> {
    let calls = Arc::new(AtomicUsize::new(0));
    let arrived = Arc::new(Notify::new());
    let (release, hold) = std::sync::mpsc::channel();
    let collector = mock_otlp_server(..).await;
    let mut router = IntegrationTest::builder()
        .config(format!(
            r#"
            {QOS_TELEMETRY}
            traffic_shaping:
                router:
                    concurrency_limit: 1
                    global_rate_limit:
                        capacity: 2
                        interval: 10min
            "#,
        ))
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", collector.uri())
        .subgraph_callback(Box::new(hold_first_subgraph_call(
            calls.clone(),
            arrived.clone(),
            hold,
        )))
        .build()
        .await;
    router.start().await;
    router.assert_started().await;
    let address = router.bind_address();

    let first = tokio::spawn(query_on_fresh_socket(address, PRODUCT_QUERY));
    timeout(Duration::from_secs(5), arrived.notified()).await?;
    let (second_port, status, body) = query_on_fresh_socket(address, PRODUCT_QUERY).await?;
    assert_concurrency_rejection(status, &body);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    release.send(())?;

    let (first_port, status, body) = first.await??;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["topProducts"][0]["name"], "Table");
    let (third_port, status, body) = query_on_fresh_socket(address, PRODUCT_QUERY).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["topProducts"][0]["name"], "Table");
    let (fourth_port, status, body) = query_on_fresh_socket(address, PRODUCT_QUERY).await?;
    assert_rate_rejection(status, &body);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(
        std::collections::BTreeSet::from([first_port, second_port, third_port, fourth_port]).len(),
        4
    );
    assert_qos_telemetry(&router, &collector, "router", 2, 1).await?;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_router_rate_limit_reload() -> Result<(), BoxError> {
    let config = |capacity, interval| {
        format!(
            "traffic_shaping: {{router: {{concurrency_limit: 1, global_rate_limit: {{capacity: {capacity}, interval: {interval}}}}}}}"
        )
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let arrived = Arc::new(Notify::new());
    let (release, hold) = std::sync::mpsc::channel();
    let mut router = IntegrationTest::builder()
        .config(config(1, "10min"))
        .env_entry("APOLLO_ROUTER_IO_THREADS", "1")
        .subgraph_callback(Box::new(hold_first_subgraph_call(
            calls.clone(),
            arrived.clone(),
            hold,
        )))
        .build()
        .await;
    router.start().await;
    router.assert_started().await;
    let address = router.bind_address();

    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["__typename"], "Query");
    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_rate_rejection(status, &body);

    router.update_config(&config(2, "1ns")).await;
    router
        .wait_for_log_message("interval must be at least 2ns for this capacity")
        .await;
    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_rate_rejection(status, &body);

    router.update_config(&config(2, "10min")).await;
    router.assert_reloaded().await;
    let address = router.bind_address();
    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["__typename"], "Query");
    let draining = tokio::spawn(query_on_fresh_socket(address, PRODUCT_QUERY));
    timeout(Duration::from_secs(5), arrived.notified()).await?;
    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_concurrency_rejection(status, &body);

    router.update_config(&config(1, "10min")).await;
    router.assert_reloaded().await;
    let address = router.bind_address();
    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["__typename"], "Query");
    release.send(())?;
    let (_, status, body) = draining.await??;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["topProducts"][0]["name"], "Table");
    let (_, status, body) = query_on_fresh_socket(address, PRODUCT_QUERY).await?;
    assert_rate_rejection(status, &body);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    router.graceful_shutdown().await;
    Ok(())
}

#[rstest]
#[case::early_cancel(true)]
#[case::finish_initial_response(false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_router_disconnect_releases_admission(
    #[case] early_cancel: bool,
) -> Result<(), BoxError> {
    let calls = Arc::new(AtomicUsize::new(0));
    let arrived = Arc::new(Notify::new());
    let (release, hold) = std::sync::mpsc::channel();
    let mut router = IntegrationTest::builder()
        .config(format!(
            r#"
            supergraph:
                early_cancel: {early_cancel}
                log_on_broken_pipe: true
            traffic_shaping:
                router:
                    concurrency_limit: 1
                    global_rate_limit:
                        capacity: 2
                        interval: 10min
            "#
        ))
        .env_entry("APOLLO_ROUTER_IO_THREADS", "1")
        .subgraph_callback(Box::new(hold_first_subgraph_call(
            calls.clone(),
            arrived.clone(),
            hold,
        )))
        .build()
        .await;
    router.start().await;
    router.assert_started().await;
    let address = router.bind_address();

    let request = tokio::spawn(query_on_fresh_socket(address, PRODUCT_QUERY));
    timeout(Duration::from_secs(5), arrived.notified()).await?;
    let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
    assert_concurrency_rejection(status, &body);
    request.abort();
    assert!(request.await.is_err_and(|error| error.is_cancelled()));

    if !early_cancel {
        timeout(
            Duration::from_secs(5),
            router.wait_for_log_message("broken pipe: the client closed the connection"),
        )
        .await?;
        let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
        assert_concurrency_rejection(status, &body);
        release.send(())?;
    }

    // A local query can proceed even while Wiremock is blocked on the first request.
    timeout(Duration::from_secs(5), async {
        loop {
            let (_, status, body) = query_on_fresh_socket(address, LOCAL_QUERY).await?;
            if status == StatusCode::OK {
                assert_eq!(body["data"]["__typename"], "Query");
                return Ok::<_, BoxError>(());
            }
            assert_concurrency_rejection(status, &body);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    if early_cancel {
        release.send(())?;
    }
    let (_, status, body) = query_on_fresh_socket(address, PRODUCT_QUERY).await?;
    assert_rate_rejection(status, &body);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    router.graceful_shutdown().await;
    Ok(())
}

const ONE_REQUEST_BURST: &str =
    "traffic_shaping: {router: {global_rate_limit: {capacity: 1, interval: 10min}}}";

async fn check_transport_rate_limit(client: reqwest::Client, url: &str) -> Result<(), BoxError> {
    let query = || {
        client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .body(PRODUCT_QUERY)
            .send()
    };
    let response = query().await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), http::Version::HTTP_11);
    let body: Value = response.json().await?;
    assert_eq!(body["data"]["topProducts"][0]["name"], "Table");

    let response = query().await?;
    assert_eq!(response.version(), http::Version::HTTP_11);
    assert!(response.headers().get(RETRY_AFTER).is_none());
    assert_rate_rejection(response.status(), &response.json().await?);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_router_rate_limit_tls() -> Result<(), BoxError> {
    let tls = include_str!("fixtures/tls.router.yml");
    let certificate = reqwest::Certificate::from_pem(include_bytes!(
        "../../src/services/http/testdata/server_self_signed.crt"
    ))?;
    let client = reqwest::Client::builder()
        .tls_certs_only([certificate])
        .no_proxy()
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut router = IntegrationTest::builder()
        .config(format!("{tls}\n{ONE_REQUEST_BURST}"))
        .build()
        .await;
    router.start().await;
    router.assert_started().await;
    let url = format!("https://localhost:{}/", router.bind_address().port());
    check_transport_rate_limit(client, &url).await?;

    router.graceful_shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn test_router_rate_limit_unix_socket() -> Result<(), BoxError> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let socket = dir.path().join("router.sock");
    let client = reqwest::Client::builder()
        .unix_socket(socket.clone())
        .pool_max_idle_per_host(0)
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut router = IntegrationTest::builder()
        .config(format!(
            "supergraph:\n  listen: {}\n{ONE_REQUEST_BURST}",
            serde_json::to_string(&socket)?
        ))
        .build()
        .await;
    router.start().await;
    router.assert_started().await;
    check_transport_rate_limit(client, "http://localhost/").await?;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_subgraph_rate_limit() -> Result<(), BoxError> {
    let collector = mock_otlp_server(..).await;
    let mut router = IntegrationTest::builder()
        .config(format!(
            r#"
            {QOS_TELEMETRY}
            include_subgraph_errors:
                all: true
            traffic_shaping:
                all:
                    global_rate_limit:
                        capacity: 1
                        interval: 10min
            "#,
        ))
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", collector.uri())
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_, response) = router.execute_default_query().await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    assert!(!response.contains("REQUEST_RATE_LIMITED"));
    assert_yaml_snapshot!(response);

    let (_, response) = router.execute_default_query().await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    let body: Value = serde_json::from_str(&response)?;
    assert_eq!(
        body["errors"][0]["extensions"]["code"],
        "REQUEST_RATE_LIMITED"
    );
    assert_eq!(body["errors"][0]["extensions"]["service"], "products");
    assert_yaml_snapshot!(response);

    router.assert_metrics_contains(r#"apollo_router_graphql_error_total{code="REQUEST_RATE_LIMITED",otel_scope_name="apollo/router"} 1"#, None).await;
    assert_qos_telemetry(&router, &collector, "subgraph:products", 1, 1).await?;

    router.graceful_shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_connector_rate_limit() -> Result<(), BoxError> {
    let collector = mock_otlp_server(..).await;
    let mut router = IntegrationTest::builder()
        .config(format!(
            r#"
            {QOS_TELEMETRY}
            include_subgraph_errors:
                all: true
            traffic_shaping:
                connector:
                    sources:
                        connectors.jsonPlaceholder:
                            global_rate_limit:
                                capacity: 1
                                interval: 10min
            connectors:
                sources:
                    connectors.jsonPlaceholder:
                        $config:
                            my.config.value: true
            "#,
        ))
        .env_entry("TEST_CONFIG_COLLECTOR_ENDPOINT", collector.uri())
        .supergraph(PathBuf::from_iter([
            "..",
            "apollo-router",
            "tests",
            "fixtures",
            "connectors",
            "quickstart.graphql",
        ]))
        .responder(ResponseTemplate::new(200).set_body_json(json!([{
            "id": 1,
            "title": "Awesome post",
            "body:": "This is a really great post",
            "userId": 1
        }])))
        .http_method("GET")
        .build()
        .await;

    router.start().await;
    router.assert_started().await;

    let (_, response) = router
        .execute_query(
            Query::builder()
                .body(json!({"query":"query ExampleQuery {posts{id}}","variables":{}}))
                .build(),
        )
        .await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    assert!(!response.contains("REQUEST_RATE_LIMITED"));
    assert_yaml_snapshot!(response);

    let (_, response) = router
        .execute_query(
            Query::builder()
                .body(json!({"query":"query ExampleQuery {posts{id}}","variables":{}}))
                .build(),
        )
        .await;
    assert_eq!(response.status(), 200);
    let response = response.text().await?;
    let body: Value = serde_json::from_str(&response)?;
    assert_eq!(
        body["errors"][0]["extensions"]["code"],
        "REQUEST_RATE_LIMITED"
    );
    assert_eq!(body["errors"][0]["path"], json!(["posts"]));
    assert_yaml_snapshot!(response);

    router.assert_metrics_contains(r#"apollo_router_graphql_error_total{code="REQUEST_RATE_LIMITED",otel_scope_name="apollo/router"} 1"#, None).await;
    assert_qos_telemetry(
        &router,
        &collector,
        "connector:connectors.jsonPlaceholder",
        1,
        1,
    )
    .await?;

    router.graceful_shutdown().await;
    Ok(())
}
