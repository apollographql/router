//! End-to-end tests through the telemetry router layer: the body is wrapped by telemetry and
//! read by an inner service, the way the RouterRequest coprocessor stage or `translate_request`
//! read it.

use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::Stream;
use http_body::Frame;
use http_body_util::StreamBody;
use opentelemetry_sdk::metrics::data::AggregatedMetrics;
use opentelemetry_sdk::metrics::data::MetricData;
use parking_lot::Mutex;
use serde_json_bytes::Value;
use tower::BoxError;
use tower::Service;
use tower::ServiceBuilder;
use tower::ServiceExt;
use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::instrument::WithSubscriber;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;

use super::body::RECEIVE_BODY_SCHEDULING_DELAY_ATTRIBUTE;
use super::body::RECEIVE_BODY_SIZE_ATTRIBUTE;
use super::body::RECEIVE_BODY_SPAN_NAME;
use super::instruments::REQUEST_BODY_RECEIVE_DURATION_METRIC;
use crate::Context;
use crate::metrics::FutureMetricsExt;
use crate::plugins::telemetry::Telemetry;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE_ERROR;
use crate::plugins::test::PluginTestHarness;
use crate::services::router;

const CONFIG_WITH_SPAN_AND_METRIC: &str = r#"
telemetry:
  instrumentation:
    spans:
      router:
        receive_body: true
    instruments:
      router:
        apollo.router.request.body.receive.duration: true
"#;

const CONFIG_WITH_METRIC_ONLY: &str = r#"
telemetry:
  instrumentation:
    instruments:
      router:
        apollo.router.request.body.receive.duration: true
"#;

const SLOW_BODY_DELAY: Duration = Duration::from_millis(150);
const FIRST_CHUNK: &[u8] = br#"{"query":"#;
const SECOND_CHUNK: &[u8] = br#""{ me }"}"#;

async fn telemetry(config: &str) -> PluginTestHarness<Telemetry> {
    PluginTestHarness::<Telemetry>::builder()
        .config(config)
        .build()
        .await
        .expect("test harness")
}

/// The telemetry router layer in front of `inner`, the way `build_router_service` stacks it in
/// front of the plugins and the stages that read the body.
fn with_router_layer(
    telemetry: &PluginTestHarness<Telemetry>,
    inner: router::BoxCloneService,
) -> router::BoxCloneService {
    ServiceBuilder::new()
        .layer(telemetry.instrument_router_layer())
        .service(inner)
}

/// A request whose body arrives in two chunks, `SLOW_BODY_DELAY` apart. The delay only starts
/// once the first chunk has been read, so all of it falls inside the measured time.
fn slow_body_request() -> router::Request {
    let chunks = futures::stream::unfold(0, |sent| async move {
        let chunk = match sent {
            0 => FIRST_CHUNK,
            1 => {
                tokio::time::sleep(SLOW_BODY_DELAY).await;
                SECOND_CHUNK
            }
            _ => return None,
        };
        Some((Ok(Frame::data(Bytes::from_static(chunk))), sent + 1))
    });
    request_with_body(chunks)
}

/// A request whose body fails after its first chunk, like a client that disconnects mid-upload.
fn failing_body_request() -> router::Request {
    request_with_body(futures::stream::iter([
        Ok(Frame::data(Bytes::from_static(FIRST_CHUNK))),
        Err(axum::Error::new("client disconnected")),
    ]))
}

fn request_with_body<S>(chunks: S) -> router::Request
where
    S: Stream<Item = Result<Frame<Bytes>, axum::Error>> + Send + 'static,
{
    let http_request = http::Request::post("http://localhost/graphql")
        .header("content-type", "application/json")
        .body(router::Body::new(StreamBody::new(chunks)))
        .unwrap();
    router::Request::from((http_request, Context::new()))
}

/// Reads the body like the RouterRequest coprocessor stage does, then rebuilds the request with
/// the buffered bytes and reads it again, like `translate_request` does after the coprocessor.
fn body_reading_service() -> router::BoxCloneService {
    tower::service_fn(|request: router::Request| async move {
        let router::Request {
            router_request,
            context,
        } = request;
        let (parts, body) = router_request.into_parts();
        let bytes = router::body::into_bytes(body).await?;
        let rebuilt = http::Request::from_parts(parts, router::body::from_bytes(bytes));
        router::body::into_bytes(rebuilt.into_body()).await?;
        router::Response::fake_builder()
            .context(context)
            .data(Value::Null)
            .build()
    })
    .map_err(BoxError::from)
    .boxed_clone()
}

fn histogram_sum_and_count(name: &str) -> Option<(f64, u64)> {
    let metrics = crate::metrics::collect_metrics();
    let metric = metrics.find(name)?;
    match metric.data() {
        AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
            .data_points()
            .next()
            .map(|point| (point.sum(), point.count())),
        _ => None,
    }
}

/// A span's name and its parent's name.
type SpanWithParent = (String, Option<String>);

/// Records each created span's name with its parent's name, and the fields recorded on
/// `receive_body` spans after they were created.
#[derive(Clone, Default)]
struct SpanTree {
    spans: Arc<Mutex<Vec<SpanWithParent>>>,
    receive_body_fields: Arc<Mutex<HashMap<String, String>>>,
}

impl SpanTree {
    fn receive_body_field(&self, name: &str) -> Option<String> {
        self.receive_body_fields.lock().get(name).cloned()
    }

    fn spans_named(&self, name: &str) -> Vec<Option<String>> {
        self.spans
            .lock()
            .iter()
            .filter(|(span, _)| span == name)
            .map(|(_, parent)| parent.clone())
            .collect()
    }
}

impl<S> Layer<S> for SpanTree
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, _attrs: &Attributes<'_>, id: &Id, ctx: LayerContext<'_, S>) {
        let span = ctx.span(id).expect("span exists");
        let parent = span.parent().map(|parent| parent.name().to_string());
        self.spans.lock().push((span.name().to_string(), parent));
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: LayerContext<'_, S>) {
        if ctx
            .span(id)
            .is_some_and(|span| span.name() == RECEIVE_BODY_SPAN_NAME)
        {
            values.record(&mut FieldRecorder(&mut self.receive_body_fields.lock()));
        }
    }
}

struct FieldRecorder<'a>(&'a mut HashMap<String, String>);

impl Visit for FieldRecorder<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_string(), value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0
            .insert(field.name().to_string(), format!("{value:?}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn records_body_receive_duration_and_span_when_body_is_read_by_an_inner_stage() {
    let spans = SpanTree::default();
    let subscriber = tracing_subscriber::registry().with(spans.clone());

    async {
        let telemetry = telemetry(CONFIG_WITH_SPAN_AND_METRIC).await;
        let mut service = with_router_layer(&telemetry, body_reading_service());

        service
            .ready()
            .await
            .unwrap()
            .call(slow_body_request())
            .await
            .unwrap();

        let (sum, count) = histogram_sum_and_count(REQUEST_BODY_RECEIVE_DURATION_METRIC)
            .expect("request body receive duration was recorded");
        assert_eq!(count, 1, "the body is measured once, even when re-read");
        assert!(
            sum >= SLOW_BODY_DELAY.as_secs_f64(),
            "receive duration {sum}s should include the {SLOW_BODY_DELAY:?} the client took"
        );
    }
    .with_subscriber(subscriber)
    .with_metrics()
    .await;

    assert_eq!(
        spans.spans_named(RECEIVE_BODY_SPAN_NAME),
        vec![Some("router".to_string())],
        "one receive_body span, child of the router span"
    );
    assert_eq!(
        spans.receive_body_field(RECEIVE_BODY_SIZE_ATTRIBUTE),
        Some((FIRST_CHUNK.len() + SECOND_CHUNK.len()).to_string())
    );
    let scheduling_delay = spans
        .receive_body_field(RECEIVE_BODY_SCHEDULING_DELAY_ATTRIBUTE)
        .expect("scheduling delay is recorded");
    assert!(
        scheduling_delay.parse::<u64>().is_ok(),
        "{scheduling_delay}"
    );
    assert_eq!(spans.receive_body_field(OTEL_STATUS_CODE), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_body_read_marks_the_span_as_an_error_and_records_no_duration() {
    let spans = SpanTree::default();
    let subscriber = tracing_subscriber::registry().with(spans.clone());

    async {
        let telemetry = telemetry(CONFIG_WITH_SPAN_AND_METRIC).await;
        let mut service = with_router_layer(&telemetry, body_reading_service());

        let result = service
            .ready()
            .await
            .unwrap()
            .call(failing_body_request())
            .await;
        assert!(result.is_err(), "the inner stage fails to read the body");

        assert!(histogram_sum_and_count(REQUEST_BODY_RECEIVE_DURATION_METRIC).is_none());
    }
    .with_subscriber(subscriber)
    .with_metrics()
    .await;

    assert_eq!(spans.spans_named(RECEIVE_BODY_SPAN_NAME).len(), 1);
    assert_eq!(
        spans.receive_body_field(OTEL_STATUS_CODE).as_deref(),
        Some(OTEL_STATUS_CODE_ERROR)
    );
    assert_eq!(spans.receive_body_field(RECEIVE_BODY_SIZE_ATTRIBUTE), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn receive_body_span_is_opt_in() {
    let spans = SpanTree::default();
    let subscriber = tracing_subscriber::registry().with(spans.clone());

    async {
        let telemetry = telemetry(CONFIG_WITH_METRIC_ONLY).await;
        let mut service = with_router_layer(&telemetry, body_reading_service());

        service
            .ready()
            .await
            .unwrap()
            .call(slow_body_request())
            .await
            .unwrap();

        let (_, count) = histogram_sum_and_count(REQUEST_BODY_RECEIVE_DURATION_METRIC)
            .expect("request body receive duration was recorded");
        assert_eq!(count, 1);
    }
    .with_subscriber(subscriber)
    .with_metrics()
    .await;

    assert!(spans.spans_named(RECEIVE_BODY_SPAN_NAME).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_recorded_for_an_empty_body() {
    // Like a `GET` request read by a `RouterRequest` coprocessor stage: the body is read, but it
    // ends right away, and it doesn't report that in advance.
    let spans = SpanTree::default();
    let subscriber = tracing_subscriber::registry().with(spans.clone());

    async {
        let telemetry = telemetry(CONFIG_WITH_SPAN_AND_METRIC).await;
        let mut service = with_router_layer(&telemetry, body_reading_service());

        service
            .ready()
            .await
            .unwrap()
            .call(request_with_body(futures::stream::empty()))
            .await
            .unwrap();

        assert!(histogram_sum_and_count(REQUEST_BODY_RECEIVE_DURATION_METRIC).is_none());
    }
    .with_subscriber(subscriber)
    .with_metrics()
    .await;

    assert!(spans.spans_named(RECEIVE_BODY_SPAN_NAME).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_recorded_when_no_stage_reads_the_body() {
    async {
        let telemetry = telemetry(CONFIG_WITH_SPAN_AND_METRIC).await;
        let ignoring_body = tower::service_fn(|request: router::Request| async move {
            router::Response::fake_builder()
                .context(request.context)
                .data(Value::Null)
                .build()
        })
        .boxed_clone();
        let mut service = with_router_layer(&telemetry, ignoring_body);

        service
            .ready()
            .await
            .unwrap()
            .call(slow_body_request())
            .await
            .unwrap();

        assert!(histogram_sum_and_count(REQUEST_BODY_RECEIVE_DURATION_METRIC).is_none());
    }
    .with_metrics()
    .await;
}
