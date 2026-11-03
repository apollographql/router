use std::sync::Arc;

use indexmap::IndexMap;
use serde_json_bytes::json;

use super::acquire::maybe_bootstrap_telemetry;
use super::*;
use crate::configuration::Configuration;
use crate::pipeline::tests::stage_stack::required_stage_plugins;
use crate::services::SupergraphRequest;
use crate::services::layers::apq::ApqStep;
use crate::spec::Schema;

mod circuit_breaker;
mod plugin_instantiation;
mod plugin_state;
mod query_parsing;
mod service_pool;
pub(crate) mod stage_stack;
mod subgraph_apq;
mod traffic_shaping;

/// Subgraph names in `testdata/supergraph.graphql`, sorted.
const FIXTURE_SUBGRAPHS: [&str; 4] = ["accounts", "inventory", "products", "reviews"];

fn test_configuration() -> Arc<Configuration> {
    Arc::new(Configuration::builder().build().unwrap())
}

fn test_schema(configuration: &Configuration) -> Arc<Schema> {
    Arc::new(
        Schema::parse(
            include_str!("../testdata/supergraph.graphql"),
            configuration,
        )
        .unwrap(),
    )
}

fn sorted_keys<V>(map: &IndexMap<String, V>) -> Vec<&str> {
    let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys
}

/// A request carrying a persisted-query hash and no query string. An enabled APQ
/// expander answers it from its cache; a disabled one rejects it. The two error
/// messages tell the paths apart.
fn hash_only_apq_request() -> SupergraphRequest {
    SupergraphRequest::fake_builder()
        .extension(
            "persistedQuery",
            json!({
                "version": 1,
                "sha256Hash": "ecf4edb46db40b5132295c0291d62fb65d6759a9eedfa4d5d612dd5ec54a6b38"
            }),
        )
        .build()
        .expect("valid request")
}

#[test]
fn create_query_planner_extracts_a_schema_per_subgraph() {
    let configuration = test_configuration();
    let schema = test_schema(&configuration);

    let (_planner, subgraph_schemas) = create_query_planner(&schema, &configuration).unwrap();

    let mut names: Vec<&str> = subgraph_schemas.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, FIXTURE_SUBGRAPHS);
}

#[tokio::test]
async fn parse_http_client_inputs_covers_every_subgraph() {
    let configuration = test_configuration();
    let schema = test_schema(&configuration);
    let plugins = required_stage_plugins().await;

    let client_inputs = parse_http_client_inputs(&plugins, &schema, &configuration).unwrap();

    assert_eq!(sorted_keys(&client_inputs.subgraphs), FIXTURE_SUBGRAPHS);
    assert!(client_inputs.connectors.is_empty());
}

#[tokio::test]
async fn parse_http_client_inputs_skips_connector_subgraphs() {
    let configuration = test_configuration();
    let schema = Schema::parse(
        include_str!("../plugins/connectors/testdata/steelthread.graphql"),
        &configuration,
    )
    .unwrap();
    let plugins = required_stage_plugins().await;

    let client_inputs = parse_http_client_inputs(&plugins, &schema, &configuration).unwrap();

    assert_eq!(sorted_keys(&client_inputs.subgraphs), ["graphql"]);
    assert!(!client_inputs.connectors.is_empty());
}

#[tokio::test]
async fn build_http_services_builds_a_client_per_subgraph() {
    let configuration = test_configuration();
    let schema = test_schema(&configuration);
    let plugins = required_stage_plugins().await;
    let client_inputs = parse_http_client_inputs(&plugins, &schema, &configuration).unwrap();

    let (subgraph_services, connector_services) =
        build_http_services(client_inputs, &plugins, &configuration);

    assert_eq!(sorted_keys(&subgraph_services), FIXTURE_SUBGRAPHS);
    assert!(connector_services.is_empty());
}

#[tokio::test]
async fn init_telemetry_returns_no_plugin_on_hot_reload() {
    let configuration = test_configuration();
    let schema = test_schema(&configuration);
    let plugin = maybe_bootstrap_telemetry(&configuration, &schema, Some(&configuration))
        .await
        .unwrap();

    assert!(plugin.is_none());
}

#[tokio::test]
async fn create_plugins_instantiates_mandatory_plugins() {
    let configuration = test_configuration();
    let schema = test_schema(&configuration);
    let (_planner, subgraph_schemas) = create_query_planner(&schema, &configuration).unwrap();

    let (plugins, _) = create_plugins(
        &configuration,
        &schema,
        subgraph_schemas,
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    assert!(plugins.contains_key("apollo.include_subgraph_errors"));
    assert!(plugins.contains_key("apollo.traffic_shaping"));
}

#[tokio::test]
async fn build_query_plan_cache_without_redis_uses_the_configured_capacity() {
    let configuration: Configuration = yaml_serde::from_str(
        r#"
        supergraph:
          query_planning:
            cache:
              in_memory:
                limit: 42
        "#,
    )
    .unwrap();

    let cache = build_query_plan_cache(&configuration, None);

    assert_eq!(cache.in_memory_cache().lock().await.cap().get(), 42);
}

#[tokio::test]
async fn apq_expander_enabled_reports_an_unknown_hash_as_not_found() {
    let configuration = test_configuration();
    assert!(configuration.apq.enabled);

    let expander = build_apq_expander(&configuration, None);
    let ApqStep::Lookup(lookup) = expander.supergraph_request(hash_only_apq_request()) else {
        panic!("a hash-only request reads the cache");
    };
    let mut response = lookup
        .resolve()
        .await
        .expect_err("a cache miss short-circuits the request");

    let graphql = response.next_response().await.expect("one response");
    assert_eq!(graphql.errors[0].message, "PersistedQueryNotFound");
}

#[tokio::test]
async fn apq_expander_disabled_rejects_persisted_query_requests() {
    let mut configuration = Configuration::default();
    configuration.apq.enabled = false;

    let expander = build_apq_expander(&configuration, None);
    let ApqStep::Ready(Err(mut response)) = expander.supergraph_request(hash_only_apq_request())
    else {
        panic!("persisted queries are rejected when APQ is disabled");
    };

    let graphql = response.next_response().await.expect("one response");
    assert_eq!(graphql.errors[0].message, "PersistedQueryNotSupported");
}

#[tokio::test]
async fn connect_query_plan_redis_is_none_without_redis_config() {
    let configuration = test_configuration();

    let redis = connect_query_plan_redis(&configuration).await.unwrap();

    assert!(redis.is_none());
}

#[tokio::test]
async fn connect_apq_redis_is_none_without_redis_config() {
    let configuration = test_configuration();

    let redis = connect_apq_redis(&configuration).await.unwrap();

    assert!(redis.is_none());
}

/// Records every span created under the test subscriber, with its parent, so the
/// construction span tree can be rendered and snapshotted.
#[derive(Default, Clone)]
struct SpanTreeLayer {
    spans: Arc<parking_lot::Mutex<Vec<SpanRecord>>>,
}

struct SpanRecord {
    id: tracing::span::Id,
    parent: Option<tracing::span::Id>,
    name: String,
}

impl<S> tracing_subscriber::Layer<S> for SpanTreeLayer
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        id: &tracing::span::Id,
        ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        // Per-plugin spans are all named "plugin"; their otel.name field carries the
        // plugin name, so prefer it when present.
        struct OtelName(Option<String>);
        impl tracing::field::Visit for OtelName {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "otel.name" {
                    self.0 = Some(format!("{value:?}").trim_matches('"').to_string());
                }
            }
        }
        let mut otel_name = OtelName(None);
        attrs.record(&mut otel_name);
        let name = otel_name
            .0
            .unwrap_or_else(|| attrs.metadata().name().to_string());
        let parent = attrs
            .parent()
            .cloned()
            .or_else(|| ctx.current_span().id().cloned());
        self.spans.lock().push(SpanRecord {
            id: id.clone(),
            parent,
            name,
        });
    }
}

impl SpanTreeLayer {
    /// Renders the spans reachable from `roots` as an indented tree, in creation order.
    fn render(&self, roots: &[&str]) -> String {
        let spans = self.spans.lock();
        let mut out = String::new();
        fn visit(spans: &[SpanRecord], parent: &tracing::span::Id, depth: usize, out: &mut String) {
            for span in spans.iter().filter(|s| s.parent.as_ref() == Some(parent)) {
                out.push_str(&"  ".repeat(depth));
                out.push_str(&span.name);
                out.push('\n');
                visit(spans, &span.id, depth + 1, out);
            }
        }
        for span in spans
            .iter()
            .filter(|s| s.parent.is_none() && roots.contains(&s.name.as_str()))
        {
            out.push_str(&span.name);
            out.push('\n');
            visit(&spans, &span.id, 1, &mut out);
        }
        out
    }
}

/// Pins the construction span tree: `prepare_pipeline` covers everything before plugin
/// activation, `apply_pipeline` everything after. A change to this snapshot is a change
/// to the startup/reload traces operators see.
#[tokio::test]
async fn construction_spans_form_the_documented_tree() {
    use tracing_subscriber::layer::SubscriberExt;

    let layer = SpanTreeLayer::default();
    let subscriber = tracing_subscriber::registry().with(layer.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let configuration = test_configuration();
    let schema = test_schema(&configuration);
    build_pipeline(configuration, schema, None, None, None, None)
        .await
        .expect("pipeline builds");

    insta::assert_snapshot!(layer.render(&["prepare_pipeline", "activate", "apply_pipeline"]));
}
