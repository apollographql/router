//! Subgraph and connector source traffic shaping as their stages place it.
//!
//! Each test builds the real stack with the stage builders, through [`stage_stack`], which puts a
//! [`tower_test::mock`] beneath traffic shaping, so the tests see what the target actually
//! receives. Timeout and rate refill tests pause Tokio's clock, which apollo-qos reads too.

use std::sync::Arc;
use std::time::Duration;

use apollo_federation::connectors::runtime::errors::Error;
use http::HeaderValue;
use http::StatusCode;
use http::header::CONTENT_ENCODING;
use indexmap::IndexMap;
use tower::BoxError;
use tower::Service;
use tower::ServiceExt;

use super::stage_stack;
use super::stage_stack::Handle;
use super::stage_stack::SourceHandle;
use crate::metrics::FutureMetricsExt;
use crate::pipeline::build_connector_request_services;
use crate::pipeline::stages::wrap_subgraph_service;
use crate::plugin::test::assert_no_mock_calls;
use crate::plugins::traffic_shaping::APOLLO_TRAFFIC_SHAPING;
use crate::plugins::traffic_shaping::assert_gradual_refill;
use crate::services::SubgraphRequest;
use crate::services::SubgraphResponse;
use crate::services::SubgraphServices;
use crate::services::connector::request_service;
use crate::services::http::HttpRequest;
use crate::services::http::HttpResponse;
use crate::services::router;
use crate::services::subgraph;

const SUBGRAPH: &str = "test";
/// A connector source key, `<subgraph name>.<source name>`, matching
/// [`request_service::Request::test_new`].
const SOURCE: &str = "test_subgraph.test_sourcename";

/// The subgraph services built with `traffic_shaping` config, and the handle of the mock that
/// stands in for the subgraph.
async fn subgraph_services(traffic_shaping: serde_json::Value) -> (SubgraphServices, Handle) {
    stage_stack::subgraph_services(SUBGRAPH, &[(APOLLO_TRAFFIC_SHAPING, traffic_shaping)]).await
}

/// Like [`subgraph_services`], for one clone of the test subgraph's service.
async fn subgraph_service(
    traffic_shaping: serde_json::Value,
) -> (subgraph::BoxCloneService, Handle) {
    let (services, handle) = subgraph_services(traffic_shaping).await;
    (
        services.get(SUBGRAPH).expect("the subgraph has a service"),
        handle,
    )
}

/// Answers the next request the subgraph receives successfully, and returns that request.
async fn answer_next(handle: &mut Handle) -> SubgraphRequest {
    let (request, response) = handle
        .next_request()
        .await
        .expect("the subgraph receives a request");
    response.send_response(
        SubgraphResponse::fake_builder()
            .context(request.context.clone())
            .build(),
    );
    request
}

async fn send(service: &mut subgraph::BoxCloneService) -> SubgraphResponse {
    service
        .ready()
        .await
        .unwrap()
        .call(SubgraphRequest::fake_builder().build())
        .await
        .expect("traffic shaping answers with a response, not an error")
}

fn error_code(response: &SubgraphResponse) -> Option<String> {
    response.response.body().errors.first()?.extension_code()
}

#[tokio::test(start_paused = true)]
async fn timeout_is_answered_with_gateway_timeout() {
    let (mut service, mut handle) =
        subgraph_service(serde_json::json!({ "subgraphs": { SUBGRAPH: { "timeout": "100ms" } } }))
            .await;

    // The subgraph never answers.
    let response = send(&mut service).await;
    assert_eq!(response.response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(error_code(&response).as_deref(), Some("GATEWAY_TIMEOUT"));
    assert!(handle.next_request().await.is_some());
}

#[rstest::rstest]
#[case::shaped(serde_json::json!({ "all": {} }))]
#[case::rate_limited(serde_json::json!({
    "all": { "global_rate_limit": { "capacity": 10, "interval": "1s" } }
}))]
#[tokio::test(start_paused = true)]
async fn shaped_subgraph_waits_for_an_unready_service(#[case] traffic_shaping: serde_json::Value) {
    let (mut service, mut handle) = subgraph_service(traffic_shaping).await;
    handle.allow(0);

    let (response, ()) = tokio::join!(send(&mut service), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        handle.allow(1);
        // Bounded, so a request rejected before reaching the subgraph fails the assertion below
        // instead of hanging the test.
        let _ = tokio::time::timeout(Duration::from_secs(5), answer_next(&mut handle)).await;
    });
    assert_eq!(response.response.status(), StatusCode::OK);
    assert!(response.response.body().errors.is_empty());
}

#[tokio::test(start_paused = true)]
async fn subgraph_without_shaping_config_is_not_shaped() {
    let (mut service, mut handle) = subgraph_service(serde_json::json!({})).await;

    // With no `all` or subgraph block, not even the 30 second default timeout applies.
    let (response, ()) = tokio::join!(send(&mut service), async {
        let (request, response) = handle.next_request().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        response.send_response(
            SubgraphResponse::fake_builder()
                .context(request.context)
                .build(),
        );
    });
    assert_eq!(response.response.status(), StatusCode::OK);
    assert!(response.response.body().errors.is_empty());
}

#[tokio::test(start_paused = true)]
async fn rate_limited_request_never_reaches_the_subgraph() -> Result<(), BoxError> {
    let (mut service, mut handle) = subgraph_service(serde_json::json!({
        "all": { "global_rate_limit": { "capacity": 2, "interval": "4s" } }
    }))
    .await;
    let driver = tokio::spawn(async move {
        for _ in 0..3 {
            answer_next(&mut handle).await;
        }
        assert_no_mock_calls(handle).await;
    });
    assert_gradual_refill(async || {
        let response = send(&mut service).await;
        if response.response.status() == StatusCode::OK {
            return Ok(true);
        }
        assert_eq!(response.response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            error_code(&response).as_deref(),
            Some("REQUEST_RATE_LIMITED")
        );
        Ok(false)
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(2), driver).await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn clones_of_the_service_share_one_rate_limit() -> Result<(), BoxError> {
    let plugins = Arc::new(
        stage_stack::stage_plugins(&[(
            APOLLO_TRAFFIC_SHAPING,
            serde_json::json!({
                "all": { "global_rate_limit": { "capacity": 1, "interval": "1min" } },
                "subgraphs": {
                    SUBGRAPH: { "deduplicate_query": false },
                    "named": { "global_rate_limit": { "capacity": 2, "interval": "1min" } }
                }
            }),
        )])
        .await,
    );
    let (mock, mut handle) = tower_test::mock::pair();
    // Every service shares the mock, so one handle sees what any of them sends.
    let build = || SubgraphServices {
        services: Arc::new(
            [SUBGRAPH, "other", "named"]
                .into_iter()
                .map(|name| {
                    (
                        name.to_string(),
                        wrap_subgraph_service(name, mock.clone(), &plugins),
                    )
                })
                .collect(),
        ),
    };
    let services = build();
    let rebuilt = build();
    let mut first = services.get(SUBGRAPH).ok_or("missing subgraph service")?;
    let (ok, _) = tokio::join!(send(&mut first), answer_next(&mut handle));
    assert_eq!(ok.response.status(), StatusCode::OK);
    for stack in [&services, &rebuilt] {
        let mut service = stack.get(SUBGRAPH).ok_or("missing subgraph service")?;
        let limited = send(&mut service).await;
        assert_eq!(limited.response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            error_code(&limited).as_deref(),
            Some("REQUEST_RATE_LIMITED")
        );
    }
    for (name, burst) in [("other", 1), ("named", 2)] {
        let mut service = services.get(name).ok_or("missing subgraph service")?;
        for _ in 0..burst {
            let (ok, _) = tokio::join!(send(&mut service), answer_next(&mut handle));
            assert_eq!(ok.response.status(), StatusCode::OK, "{name}");
        }
        assert_eq!(
            error_code(&send(&mut service).await).as_deref(),
            Some("REQUEST_RATE_LIMITED"),
            "{name}"
        );
    }
    assert_no_mock_calls(handle).await;
    Ok(())
}

/// Two handles ready at once each hold their own instance from the subgraph's pool, so this
/// checks that cloned instances share the limit, where sequential requests reuse one instance.
#[tokio::test(start_paused = true)]
async fn concurrent_instances_share_one_rate_limit() -> Result<(), BoxError> {
    let (services, mut handle) = subgraph_services(serde_json::json!({
        "all": { "global_rate_limit": { "capacity": 1, "interval": "1min" } }
    }))
    .await;
    let mut first = services.get(SUBGRAPH).ok_or("missing subgraph service")?;
    let mut second = services.get(SUBGRAPH).ok_or("missing subgraph service")?;
    first.ready().await?;
    second.ready().await?;

    let (first, second, _) = tokio::join!(
        first.call(SubgraphRequest::fake_builder().build()),
        second.call(SubgraphRequest::fake_builder().build()),
        answer_next(&mut handle),
    );
    let mut statuses = [first?.response.status(), second?.response.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE]);
    assert_no_mock_calls(handle).await;
    Ok(())
}

/// Sends two identical requests concurrently, and checks that `expected` of them reach the
/// subgraph.
async fn identical_requests_reach_the_subgraph(deduplicate_query: bool, expected: usize) {
    let (service, mut handle) = subgraph_service(
        serde_json::json!({ "subgraphs": { SUBGRAPH: { "deduplicate_query": deduplicate_query } } }),
    )
    .await;

    let answer = async {
        let mut received = Vec::new();
        for _ in 0..expected {
            received.push(handle.next_request().await.unwrap());
        }
        // Paused time only advances once every task is idle, so the other request has reached
        // deduplication before the subgraph answers.
        tokio::time::sleep(Duration::from_millis(1)).await;
        for (request, response) in received {
            response.send_response(
                SubgraphResponse::fake_builder()
                    .context(request.context)
                    .build(),
            );
        }
    };
    let (first, second, ()) = tokio::join!(
        service
            .clone()
            .oneshot(SubgraphRequest::fake_builder().build()),
        service.oneshot(SubgraphRequest::fake_builder().build()),
        answer,
    );
    assert_eq!(first.unwrap().response.status(), StatusCode::OK);
    assert_eq!(second.unwrap().response.status(), StatusCode::OK);
    assert_no_mock_calls(handle).await;
}

#[tokio::test(start_paused = true)]
async fn deduplication_shares_one_in_flight_request() {
    identical_requests_reach_the_subgraph(true, 1).await;
    identical_requests_reach_the_subgraph(false, 2).await;
}

#[tokio::test(start_paused = true)]
async fn deduplication_requests_are_only_counted_where_enabled() {
    async {
        for (subgraph, deduplicate_query) in [("deduplicated", true), ("not_deduplicated", false)] {
            let (services, mut handle) = stage_stack::subgraph_services(
                subgraph,
                &[(
                    APOLLO_TRAFFIC_SHAPING,
                    serde_json::json!({ "subgraphs": { subgraph: {
                        "deduplicate_query": deduplicate_query
                    } } }),
                )],
            )
            .await;
            let mut service = services.get(subgraph).expect("the subgraph has a service");
            let (response, _) = tokio::join!(send(&mut service), answer_next(&mut handle));
            assert_eq!(response.response.status(), StatusCode::OK);
        }

        assert_counter!(
            "apollo.router.subgraph_deduplication.requests",
            1,
            "subgraph.name" = "deduplicated",
            "apollo.router.subgraph_deduplication.outcome" = "leader"
        );
        assert_counter_not_exists!(
            "apollo.router.subgraph_deduplication.requests",
            u64,
            "subgraph.name" = "not_deduplicated",
            "apollo.router.subgraph_deduplication.outcome" = "leader"
        );
    }
    .with_metrics()
    .await;
}

/// The timeout sits above deduplication, so each joined request is answered by its own timeout,
/// and the subgraph still receives one request.
#[tokio::test(start_paused = true)]
async fn deduplicated_requests_each_time_out() {
    let (service, mut handle) = subgraph_service(serde_json::json!({ "subgraphs": { SUBGRAPH: {
        "deduplicate_query": true,
        "timeout": "100ms",
    } } }))
    .await;

    // The subgraph never answers.
    let (first, second, received) = tokio::join!(
        service
            .clone()
            .oneshot(SubgraphRequest::fake_builder().build()),
        service.oneshot(SubgraphRequest::fake_builder().build()),
        handle.next_request(),
    );
    assert!(received.is_some());
    for response in [first.unwrap(), second.unwrap()] {
        assert_eq!(response.response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(error_code(&response).as_deref(), Some("GATEWAY_TIMEOUT"));
    }
    drop(received);
    assert_no_mock_calls(handle).await;
}

#[tokio::test(start_paused = true)]
async fn compression_sets_content_encoding() {
    let (mut service, mut handle) = subgraph_service(
        serde_json::json!({ "subgraphs": { SUBGRAPH: { "compression": "gzip" } } }),
    )
    .await;

    let (response, request) = tokio::join!(send(&mut service), answer_next(&mut handle));
    assert_eq!(response.response.status(), StatusCode::OK);
    assert_eq!(
        request.subgraph_request.headers().get(CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );
}

/// A function that hands out clones of [`SOURCE`]'s request service, built with
/// `traffic_shaping` config, and the handle of the mock that stands in for the source.
async fn source_services(
    traffic_shaping: serde_json::Value,
) -> (impl Fn() -> request_service::BoxCloneService, SourceHandle) {
    stage_stack::source_services(SOURCE, &[(APOLLO_TRAFFIC_SHAPING, traffic_shaping)]).await
}

async fn answer_next_source(handle: &mut SourceHandle) -> HttpRequest {
    let (request, response) = handle
        .next_request()
        .await
        .expect("the connector source receives a request");
    response.send_response(source_response(&request));
    request
}

fn source_response(request: &HttpRequest) -> HttpResponse {
    HttpResponse {
        http_response: http::Response::new(router::body::empty()),
        context: request.context.clone(),
    }
}

async fn send_to_source(service: &mut request_service::BoxCloneService) -> Result<(), Error> {
    let response = service
        .ready()
        .await
        .unwrap()
        .call(request_service::Request::test_new())
        .await
        .expect("traffic shaping answers with a response, not an error");
    match response.transport_outcome {
        request_service::TransportOutcome::Error(error) => Err(error),
        _ => Ok(()),
    }
}

#[tokio::test(start_paused = true)]
async fn source_timeout_is_answered_with_gateway_timeout() {
    let (service, mut handle) = source_services(
        serde_json::json!({ "connector": { "sources": { SOURCE: { "timeout": "100ms" } } } }),
    )
    .await;

    // The source never answers.
    assert!(matches!(
        send_to_source(&mut service()).await,
        Err(Error::GatewayTimeout)
    ));
    assert!(handle.next_request().await.is_some());
}

#[tokio::test(start_paused = true)]
async fn source_without_shaping_config_is_not_shaped() {
    let (service, mut handle) = source_services(serde_json::json!({})).await;
    let mut service = service();

    // With no `connector.all` or source block, not even the 30 second default timeout applies.
    let (result, ()) = tokio::join!(send_to_source(&mut service), async {
        let (request, response) = handle.next_request().await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        response.send_response(source_response(&request));
    });
    assert!(result.is_ok());
}

#[tokio::test(start_paused = true)]
async fn rate_limited_request_never_reaches_the_source() -> Result<(), BoxError> {
    let (service, mut handle) = source_services(serde_json::json!({
        "connector": { "all": { "global_rate_limit": { "capacity": 2, "interval": "4s" } } }
    }))
    .await;
    let mut service = service();
    let driver = tokio::spawn(async move {
        for _ in 0..3 {
            answer_next_source(&mut handle).await;
        }
        assert_no_mock_calls(handle).await;
    });
    assert_gradual_refill(async || {
        let result = send_to_source(&mut service).await;
        assert!(result.is_ok() || matches!(result, Err(Error::RateLimited)));
        Ok(result.is_ok())
    })
    .await?;
    tokio::time::timeout(Duration::from_secs(2), driver).await??;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn clones_of_the_source_service_share_one_rate_limit() -> Result<(), BoxError> {
    let other = "other.test_sourcename";
    let named = "test_subgraph.named";
    let plugins = Arc::new(
        stage_stack::stage_plugins(&[(
            APOLLO_TRAFFIC_SHAPING,
            serde_json::json!({
                "connector": {
                    "all": { "global_rate_limit": { "capacity": 1, "interval": "1min" } },
                    "sources": {
                        (named): { "global_rate_limit": { "capacity": 2, "interval": "1min" } }
                    }
                }
            }),
        )])
        .await,
    );
    let (mock, mut handle) = tower_test::mock::pair();
    let clients: IndexMap<_, _> = [SOURCE, other, named]
        .into_iter()
        .map(|source| (source.to_string(), mock.clone().boxed_clone()))
        .collect();
    let services = build_connector_request_services(clients.clone(), &plugins);
    let rebuilt = build_connector_request_services(clients, &plugins);
    let mut first = services.get(SOURCE.to_string());
    let (ok, _) = tokio::join!(send_to_source(&mut first), answer_next_source(&mut handle));
    assert!(ok.is_ok());
    for stack in [&services, &rebuilt] {
        assert!(matches!(
            send_to_source(&mut stack.get(SOURCE.to_string())).await,
            Err(Error::RateLimited)
        ));
    }
    for (source, burst) in [(other, 1), (named, 2)] {
        let mut service = services.get(source.to_string());
        for _ in 0..burst {
            let (ok, _) = tokio::join!(
                send_to_source(&mut service),
                answer_next_source(&mut handle)
            );
            assert!(ok.is_ok(), "{source}");
        }
        assert!(
            matches!(send_to_source(&mut service).await, Err(Error::RateLimited)),
            "{source}"
        );
    }
    assert_no_mock_calls(handle).await;
    Ok(())
}

/// Like [`concurrent_instances_share_one_rate_limit`], for a connector source's pool.
#[tokio::test(start_paused = true)]
async fn concurrent_source_instances_share_one_rate_limit() -> Result<(), BoxError> {
    let (service, mut handle) = source_services(serde_json::json!({
        "connector": { "all": { "global_rate_limit": { "capacity": 1, "interval": "1min" } } }
    }))
    .await;
    let mut first = service();
    let mut second = service();
    first.ready().await?;
    second.ready().await?;

    let (first, second, _) = tokio::join!(
        first.call(request_service::Request::test_new()),
        second.call(request_service::Request::test_new()),
        answer_next_source(&mut handle),
    );
    let mut limited = 0;
    for response in [first?, second?] {
        match response.transport_outcome {
            request_service::TransportOutcome::Error(Error::RateLimited) => limited += 1,
            request_service::TransportOutcome::Error(error) => return Err(error.into()),
            _ => {}
        }
    }
    assert_eq!(limited, 1);
    assert_no_mock_calls(handle).await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn source_compression_sets_content_encoding() {
    let (service, mut handle) = source_services(
        serde_json::json!({ "connector": { "sources": { SOURCE: { "compression": "gzip" } } } }),
    )
    .await;
    let mut service = service();

    let (result, request) = tokio::join!(
        send_to_source(&mut service),
        answer_next_source(&mut handle)
    );
    assert!(result.is_ok());
    assert_eq!(
        request.http_request.headers().get(CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );
}
