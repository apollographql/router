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
use crate::metrics::FutureMetricsExt;
use crate::metrics::aggregation::MeterProviderType;
use crate::metrics::filter::FilterMeterProvider;
use crate::metrics::meter_provider_internal;
use crate::metrics::test_utils::ClonableManualReader;
use crate::metrics::test_utils::MetricType;
use crate::metrics::test_utils::Metrics;
use crate::plugin::PluginInit;
use crate::plugin::PluginPrivate;
use crate::plugins::circuit_breaker::CircuitStore;
use crate::services::router;
use crate::services::supergraph;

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

/// Installs a new meter provider when it is activated, as telemetry does on a reload that changes
/// its metrics exporters.
struct InstallsMeterProvider {
    reader: ClonableManualReader,
}

/// `test.installs_meter_provider` takes no settings.
#[apollo_configuration::configuration]
struct InstallsMeterProviderConfig {}

register_private_plugin!("test", "installs_meter_provider", InstallsMeterProvider);

#[async_trait::async_trait]
impl PluginPrivate for InstallsMeterProvider {
    type Config = InstallsMeterProviderConfig;
    type State = ();

    async fn new(_: PluginInit<Self::Config>, _: Arc<()>) -> Result<Self, BoxError> {
        Ok(Self {
            reader: ClonableManualReader::default(),
        })
    }

    fn activate(&self) {
        meter_provider_internal().set(
            MeterProviderType::Public,
            FilterMeterProvider::all(
                opentelemetry_sdk::metrics::SdkMeterProvider::builder()
                    .with_reader(self.reader.clone())
                    .build(),
            ),
        );
    }
}

/// A kept circuit reports through the meter provider a reload installs: the new pipeline builds
/// each circuit's layer, and with it the layer's instruments, after its plugins are activated.
/// The subgraph answers, so a circuit the reload failed to keep would let the fetch through.
#[tokio::test]
async fn a_kept_circuit_reports_through_the_reloaded_meter_provider() {
    async {
        let products = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "data": { "topProducts": [] } })),
            )
            .mount(&products)
            .await;
        let configuration = format!(
            "{CIRCUIT_BREAKING}override_subgraph_url:\n  products: {}\n",
            products.uri()
        );
        let first = pipeline(&configuration, None).await;
        send_failing_request(&first).await;
        let second = pipeline(
            &format!("{configuration}plugins:\n  test.installs_meter_provider: {{}}\n"),
            Some(&first),
        )
        .await;

        let request = supergraph::Request::fake_builder()
            .query("{ topProducts { upc } }")
            .build()
            .expect("valid request");
        second
            .create()
            .oneshot(router::Request::try_from(request).expect("valid request"))
            .await
            .expect("the router answers");

        let installed = second
            .plugins
            .get("test.installs_meter_provider")
            .and_then(|plugin| plugin.as_any().downcast_ref::<InstallsMeterProvider>())
            .expect("the reload builds test.installs_meter_provider");
        let metrics = Metrics::collect_from(&installed.reader);
        let products = opentelemetry::KeyValue::new("apollo.qos.circuit_breaker.name", "products");
        assert!(
            metrics.assert(
                "apollo.qos.circuit_breaker.requests",
                MetricType::Counter,
                1,
                false,
                &[
                    products.clone(),
                    opentelemetry::KeyValue::new("apollo.qos.circuit_breaker.mode", "enforce"),
                    opentelemetry::KeyValue::new("apollo.qos.circuit_breaker.status", "rejected"),
                ],
            ),
            "the new provider counts the fetch the kept, open circuit rejected"
        );
        assert!(
            metrics.assert(
                "apollo.qos.circuit_breaker.state",
                MetricType::UpDownCounter,
                1,
                false,
                &[
                    products,
                    opentelemetry::KeyValue::new("apollo.qos.circuit_breaker.mode", "enforce"),
                    opentelemetry::KeyValue::new("apollo.qos.circuit_breaker.state", "open"),
                ],
            ),
            "the new provider reads the kept circuit as open, once"
        );
    }
    .with_metrics()
    .await;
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
