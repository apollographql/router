//! Tests for the pools around each subgraph's and connector source's stack, and around plugin endpoints.
//!
//! Each test builds the real stack with the stage builders, through [`stage_stack`], and holds
//! several handles ready at once, which makes the pool create an instance of the stack for each.

use apollo_federation::connectors::runtime::errors::Error;
use futures::future::join_all;
use http::StatusCode;
use tower::Service;
use tower::ServiceExt;

use super::stage_stack;
use super::stage_stack::Handle;
use super::stage_stack::SourceHandle;
use crate::metrics::FutureMetricsExt;
use crate::plugins::traffic_shaping::APOLLO_TRAFFIC_SHAPING;
use crate::services::SubgraphRequest;
use crate::services::SubgraphResponse;
use crate::services::SubgraphServices;
use crate::services::connector::request_service;
use crate::services::router;
use crate::services::subgraph;

const SUBGRAPH: &str = "pooled";
const POOL: &str = "subgraph:pooled";

async fn subgraph_services(traffic_shaping: serde_json::Value) -> (SubgraphServices, Handle) {
    stage_stack::subgraph_services(SUBGRAPH, &[(APOLLO_TRAFFIC_SHAPING, traffic_shaping)]).await
}

/// `count` handles to the subgraph's pool, each ready, so each holds its own instance.
async fn ready_handles(
    services: &SubgraphServices,
    count: usize,
) -> Vec<subgraph::BoxCloneService> {
    let mut handles: Vec<_> = (0..count)
        .map(|_| services.get(SUBGRAPH).expect("the subgraph has a service"))
        .collect();
    for handle in &mut handles {
        handle.ready().await.expect("the stack becomes ready");
    }
    handles
}

/// Sends a request through each ready handle at once, answering every request that reaches the
/// subgraph, and returns the status of each response.
async fn send_all(handles: &mut [subgraph::BoxCloneService], mock: &mut Handle) -> Vec<StatusCode> {
    let responses = join_all(
        handles
            .iter_mut()
            .map(|handle| handle.call(SubgraphRequest::fake_builder().build())),
    );
    let answer = async {
        while let Some((request, response)) = mock.next_request().await {
            response.send_response(
                SubgraphResponse::fake_builder()
                    .context(request.context)
                    .build(),
            );
        }
    };
    tokio::select! {
        responses = responses => responses
            .into_iter()
            .map(|response| response.expect("the stack answers").response.status())
            .collect(),
        () = answer => unreachable!("the services hold the mock open"),
    }
}

#[tokio::test]
async fn each_ready_handle_holds_its_own_instance() {
    async {
        let (services, mut mock) = subgraph_services(serde_json::json!({})).await;
        let mut handles = ready_handles(&services, 3).await;

        assert_up_down_counter!(
            "apollo.service_pool.instance.count",
            3,
            "apollo.service_pool.name" = POOL,
            "apollo.service_pool.instance.state" = "in_use"
        );

        let statuses = send_all(&mut handles, &mut mock).await;
        assert_eq!(statuses, [StatusCode::OK; 3]);

        // Sending returns each instance to the pool for the next request.
        assert_up_down_counter!(
            "apollo.service_pool.instance.count",
            3,
            "apollo.service_pool.name" = POOL,
            "apollo.service_pool.instance.state" = "idle"
        );
    }
    .with_metrics()
    .await;
}

#[tokio::test]
async fn instances_share_one_rate_limit() {
    let (services, mut mock) = subgraph_services(serde_json::json!({ "all": {
        "global_rate_limit": { "capacity": 1, "interval": "1h" }
    } }))
    .await;
    let mut handles = ready_handles(&services, 3).await;

    // The subgraph answers every request it receives with 200, so each 503 is the rate limit's.
    let mut statuses = send_all(&mut handles, &mut mock).await;
    statuses.sort();
    assert_eq!(
        statuses,
        [
            StatusCode::OK,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::SERVICE_UNAVAILABLE
        ]
    );
}

#[tokio::test]
async fn a_ready_handle_dropped_unsent_discards_its_instance() {
    async {
        let (services, _mock) = subgraph_services(serde_json::json!({})).await;
        drop(ready_handles(&services, 1).await);

        assert_counter!(
            "apollo.service_pool.instance.dropped",
            1,
            "apollo.service_pool.name" = POOL,
            "apollo.service_pool.instance.drop_reason" = "abandoned"
        );
    }
    .with_metrics()
    .await;
}

/// A connector source key, `<subgraph name>.<source name>`, matching
/// [`request_service::Request::test_new`].
const SOURCE: &str = "test_subgraph.test_sourcename";

/// `count` ready handles to [`SOURCE`]'s pool, built with `traffic_shaping` config, and the
/// handle of the mock that stands in for the source.
async fn ready_source_handles(
    traffic_shaping: serde_json::Value,
    count: usize,
) -> (Vec<request_service::BoxCloneService>, SourceHandle) {
    let (service, mock) =
        stage_stack::source_services(SOURCE, &[(APOLLO_TRAFFIC_SHAPING, traffic_shaping)]).await;
    let mut handles: Vec<_> = (0..count).map(|_| service()).collect();
    for handle in &mut handles {
        handle.ready().await.expect("the stack becomes ready");
    }
    (handles, mock)
}

/// Like [`send_all`], for connector source handles, returning the error each request ended with,
/// if any.
async fn send_all_to_source(
    handles: &mut [request_service::BoxCloneService],
    mock: &mut SourceHandle,
) -> Vec<Option<Error>> {
    let responses = join_all(
        handles
            .iter_mut()
            .map(|handle| handle.call(request_service::Request::test_new())),
    );
    let answer = async {
        while let Some((request, response)) = mock.next_request().await {
            response.send_response(crate::services::http::HttpResponse {
                http_response: http::Response::new(router::body::empty()),
                context: request.context,
            });
        }
    };
    tokio::select! {
        responses = responses => responses
            .into_iter()
            .map(|response| match response.expect("the stack answers").transport_outcome {
                request_service::TransportOutcome::Error(error) => Some(error),
                _ => None,
            })
            .collect(),
        () = answer => unreachable!("the services hold the mock open"),
    }
}

#[tokio::test]
async fn source_instances_share_one_rate_limit() {
    async {
        let (mut handles, mut mock) = ready_source_handles(
            serde_json::json!({ "connector": { "all": {
                "global_rate_limit": { "capacity": 1, "interval": "1h" }
            } } }),
            3,
        )
        .await;

        assert_up_down_counter!(
            "apollo.service_pool.instance.count",
            3,
            "apollo.service_pool.name" = "connector_source:test_subgraph.test_sourcename",
            "apollo.service_pool.instance.state" = "in_use"
        );

        let outcomes = send_all_to_source(&mut handles, &mut mock).await;
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_none()).count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| matches!(outcome, Some(Error::RateLimited)))
                .count(),
            2
        );
    }
    .with_metrics()
    .await;
}

#[tokio::test]
async fn endpoint_clones_ready_at_once_each_get_an_instance() {
    async {
        let service = tower::service_fn(|request: router::Request| async move {
            router::Response::fake_builder()
                .context(request.context)
                .build()
        });
        let handler = crate::plugin::Handler::new(service.boxed_clone());
        let mut handlers = [handler.clone(), handler.clone(), handler];
        for handler in &mut handlers {
            handler.ready().await.expect("the endpoint becomes ready");
        }

        assert_up_down_counter!(
            "apollo.service_pool.instance.count",
            3,
            "apollo.service_pool.name" = "plugin_endpoint",
            "apollo.service_pool.instance.state" = "in_use"
        );

        for handler in &mut handlers {
            let request = router::Request::fake_builder()
                .build()
                .expect("a fake request builds");
            handler.call(request).await.expect("the endpoint answers");
        }
    }
    .with_metrics()
    .await;
}
