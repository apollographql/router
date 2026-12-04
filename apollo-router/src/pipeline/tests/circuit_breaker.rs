//! Circuits the circuit breaking plugin keeps from one pipeline to the next.

use std::sync::Arc;

use apollo_qos::circuit_breaker::CircuitBreakerLayer;
use apollo_qos::circuit_breaker::Outcome;
use apollo_qos::circuit_breaker::is_circuit_open;
use tower::BoxError;
use tower::Layer;
use tower::ServiceExt;

use super::super::*;
use super::test_schema;
use crate::configuration::Configuration;
use crate::plugins::circuit_breaker::CircuitStore;

const CIRCUIT_BREAKING: &str = r#"
circuit_breaker:
  all:
    consecutive_failures: 1
    open_duration: 60s
"#;

async fn try_pipeline(
    configuration: &str,
    previous: Option<&Pipeline>,
) -> Result<Pipeline, BoxError> {
    let configuration: Arc<Configuration> = Arc::new(configuration.parse().unwrap());
    let schema = test_schema(&configuration);
    build_pipeline(
        configuration,
        schema,
        previous.map(|p| p.configuration.clone()),
        previous.map(Pipeline::previous_cache),
        previous.map(|p| p.plugin_states.clone()),
        None,
    )
    .await
}

async fn pipeline(configuration: &str, previous: Option<&Pipeline>) -> Pipeline {
    try_pipeline(configuration, previous)
        .await
        .expect("pipeline builds")
}

/// The circuits the next reload copies from `pipeline`, empty when it has no circuit breaking.
fn circuits(pipeline: &Pipeline) -> CircuitStore {
    pipeline
        .plugin_states
        .get("apollo.circuit_breaker")
        .map(|state| {
            state
                .downcast_ref::<CircuitStore>()
                .expect("the circuit breaker's state is its CircuitStore")
                .clone()
        })
        .unwrap_or_default()
}

/// Sends one request through `pipeline`'s circuit for subgraph `products`, which fails it, and
/// returns the error the request ended with.
async fn send_failing_request(pipeline: &Pipeline) -> BoxError {
    let circuit = circuits(pipeline)
        .subgraph("products")
        .expect("products is protected");
    CircuitBreakerLayer::new("products", circuit, |_: &()| Outcome::Success)
        .layer(tower::service_fn(|()| async {
            Err::<(), BoxError>("the subgraph is down".into())
        }))
        .oneshot(())
        .await
        .expect_err("every request fails")
}

#[tokio::test]
async fn a_reload_builds_on_the_previous_pipelines_circuits() {
    let first = pipeline(CIRCUIT_BREAKING, None).await;
    let error = send_failing_request(&first).await;
    assert!(
        !is_circuit_open(&*error),
        "the first failure reaches the target"
    );

    let second = pipeline(CIRCUIT_BREAKING, Some(&first)).await;

    let error = send_failing_request(&second).await;
    assert!(
        is_circuit_open(&*error),
        "the circuit opened before the reload"
    );
}

/// A reload that fails changes no circuit, though it would have changed the circuit's mode.
#[tokio::test]
async fn a_failed_reload_changes_no_circuit() {
    let first = pipeline(CIRCUIT_BREAKING, None).await;
    send_failing_request(&first).await;

    let reload = try_pipeline(
        r#"
circuit_breaker:
  all:
    consecutive_failures: 1
    open_duration: 60s
    mode: measure
plugins:
  test.always_fails_to_start:
    name: fails
"#,
        Some(&first),
    )
    .await;
    assert!(reload.is_err(), "the reload fails");

    let error = send_failing_request(&first).await;
    assert!(
        is_circuit_open(&*error),
        "the circuit is still open and still enforcing"
    );
}

#[tokio::test]
async fn a_reload_without_circuit_breaking_drops_every_circuit() {
    let first = pipeline(CIRCUIT_BREAKING, None).await;
    send_failing_request(&first).await;

    let without = pipeline("{}", Some(&first)).await;
    assert!(circuits(&without).subgraph("products").is_none());

    let third = pipeline(CIRCUIT_BREAKING, Some(&without)).await;
    let error = send_failing_request(&third).await;
    assert!(!is_circuit_open(&*error), "the circuit starts closed");
}

#[tokio::test]
async fn top_level_enabled_false_builds_no_plugin() {
    let first = pipeline(CIRCUIT_BREAKING, None).await;

    let turned_off = pipeline(
        r#"
circuit_breaker:
  enabled: false
  all:
    consecutive_failures: 1
"#,
        Some(&first),
    )
    .await;

    assert!(
        !turned_off.plugins.contains_key("apollo.circuit_breaker"),
        "no circuit breaker plugin"
    );
    assert!(circuits(&turned_off).subgraph("products").is_none());
}
