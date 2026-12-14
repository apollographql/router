use derivative::Derivative;
use opentelemetry::InstrumentationScope;
use opentelemetry::Key;
use opentelemetry::KeyValue;
use opentelemetry::trace::Event;
use opentelemetry::trace::SpanContext;
use opentelemetry::trace::Status;
use opentelemetry::trace::TraceFlags;
use opentelemetry::trace::TraceState;
use opentelemetry_otlp::SpanExporterBuilder;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_otlp::WithTonicConfig;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanEvents;
use opentelemetry_sdk::trace::SpanExporter;
use opentelemetry_sdk::trace::SpanLinks;
use sys_info::hostname;
use tonic::metadata::MetadataMap;
use tonic::metadata::MetadataValue;
use tonic::transport::ClientTlsConfig;
use tower::BoxError;
use url::Url;

use super::apollo::ErrorRedactionPolicy;
use super::apollo::ErrorsConfiguration;
use super::config_new::subgraph::attributes::SUBGRAPH_NAME;
use super::otlp::Protocol;
use super::otlp::TelemetryDataKind;
use super::otlp::process_endpoint;
use super::tracing::apollo_telemetry::APOLLO_PRIVATE_FTV1;
use super::tracing::apollo_telemetry::GRAPHQL_ERROR_EXT_CODE;
use super::tracing::apollo_telemetry::GRAPHQL_ERROR_SERVICE;
use super::tracing::apollo_telemetry::LightSpanData;
use super::tracing::apollo_telemetry::LightSpanEventData;
use super::tracing::apollo_telemetry::encode_ftv1_trace;
use super::tracing::apollo_telemetry::extract_ftv1_trace_with_error_count;
use super::tracing::apollo_telemetry::extract_string;
use crate::plugins::telemetry::GLOBAL_TRACER_NAME;
use crate::plugins::telemetry::apollo::router_id;
use crate::plugins::telemetry::apollo_exporter::ROUTER_REPORT_TYPE_TRACES;
use crate::plugins::telemetry::apollo_exporter::ROUTER_TRACING_PROTOCOL_OTLP;
use crate::plugins::telemetry::apollo_exporter::get_uname;
use crate::plugins::telemetry::consts::FIELD_EXCEPTION_MESSAGE;
use crate::plugins::telemetry::consts::SUBGRAPH_SPAN_NAME;
use crate::plugins::telemetry::consts::SUPERGRAPH_SPAN_NAME;
use crate::plugins::telemetry::tracing::BatchProcessorConfig;
use crate::plugins::telemetry::tracing::apollo_telemetry::APOLLO_PRIVATE_OPERATION_SIGNATURE;

/// The Apollo Otlp exporter is a thin wrapper around the OTLP SpanExporter.
#[derive(Derivative)]
#[derivative(Debug)]
pub(crate) struct ApolloOtlpExporter {
    instrumentation_scope: InstrumentationScope,
    #[derivative(Debug = "ignore")]
    otlp_exporter: opentelemetry_otlp::SpanExporter,
    errors_configuration: ErrorsConfiguration,
}

impl ApolloOtlpExporter {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        endpoint: &Url,
        protocol: &Protocol,
        batch_config: &BatchProcessorConfig,
        apollo_key: &str,
        apollo_graph_ref: &str,
        schema_id: &str,
        errors_configuration: &ErrorsConfiguration,
    ) -> Result<ApolloOtlpExporter, BoxError> {
        tracing::debug!(endpoint = %endpoint, "creating Apollo OTLP traces exporter");

        let mut otlp_exporter = match protocol {
            Protocol::Grpc => {
                let mut metadata = MetadataMap::new();
                metadata.insert("apollo.api.key", MetadataValue::try_from(apollo_key)?);
                SpanExporterBuilder::new()
                    .with_tonic()
                    .with_tls_config(ClientTlsConfig::new().with_native_roots())
                    .with_timeout(batch_config.max_export_timeout)
                    .with_endpoint(endpoint.to_string())
                    .with_metadata(metadata)
                    .with_compression(opentelemetry_otlp::Compression::Gzip)
                    .build()?
            }
            Protocol::Http => {
                let endpoint_str = process_endpoint(
                    &Some(endpoint.to_string()),
                    &TelemetryDataKind::Traces,
                    &Protocol::Http,
                )?
                .ok_or("A valid HTTP OTLP endpoint is required when using the HTTP protocol")?;
                let mut headers = std::collections::HashMap::new();
                headers.insert("x-api-key".to_string(), apollo_key.to_string());
                SpanExporterBuilder::new()
                    .with_http()
                    .with_timeout(batch_config.max_export_timeout)
                    .with_compression(opentelemetry_otlp::Compression::Gzip)
                    .with_headers(headers)
                    .with_endpoint(endpoint_str)
                    .build()?
            }
        };

        otlp_exporter.set_resource(
            &Resource::builder_empty()
                .with_attributes([
                    KeyValue::new("apollo.router.id", router_id()),
                    KeyValue::new("apollo.graph.ref", apollo_graph_ref.to_string()),
                    KeyValue::new("apollo.schema.id", schema_id.to_string()),
                    KeyValue::new(
                        "apollo.user.agent",
                        format!(
                            "{}@{}",
                            std::env!("CARGO_PKG_NAME"),
                            std::env!("CARGO_PKG_VERSION")
                        ),
                    ),
                    KeyValue::new("apollo.client.host", hostname()?),
                    KeyValue::new("apollo.client.uname", get_uname()?),
                ])
                .build(),
        );

        Ok(Self {
            instrumentation_scope: InstrumentationScope::builder(GLOBAL_TRACER_NAME)
                .with_version(format!(
                    "{}@{}",
                    std::env!("CARGO_PKG_NAME"),
                    std::env!("CARGO_PKG_VERSION")
                ))
                .build(),
            otlp_exporter,
            errors_configuration: errors_configuration.clone(),
        })
    }

    pub(crate) fn prepare_for_export(
        &self,
        trace_spans: Vec<LightSpanData>,
    ) -> Option<Vec<SpanData>> {
        let mut export_spans: Vec<SpanData> = Vec::new();
        let mut send_trace: bool = false;

        trace_spans.into_iter().for_each(|span| {
            tracing::debug!("apollo otlp: preparing span '{}'", span.name);
            match span.name.as_ref() {
                SUPERGRAPH_SPAN_NAME => {
                    if span
                        .attributes
                        .contains_key(&APOLLO_PRIVATE_OPERATION_SIGNATURE)
                    {
                        export_spans.push(self.base_prepare_span(span));
                        // Mirrors the existing implementation in apollo_telemetry
                        // which filters out traces that are missing the signature attribute.
                        // In practice, this results in excluding introspection queries.
                        send_trace = true
                    }
                }
                SUBGRAPH_SPAN_NAME => export_spans.push(self.prepare_subgraph_span(span)),
                _ => export_spans.push(self.base_prepare_span(span)),
            };
        });
        if send_trace {
            tracing::debug!("apollo otlp: sending trace");
            Some(export_spans)
        } else {
            tracing::debug!("apollo otlp: dropping trace");
            None
        }
    }

    /// Build the events to send to Apollo for a span, applying `telemetry.apollo.errors`.
    ///
    /// An error event carries the error's message as `exception.message`, and for a subgraph or
    /// connector error that message can be text an upstream service wrote. This is the only
    /// place such an event passes on its way to Apollo,
    /// so the subgraph's `send` and `redact` settings are applied here. Applying them where the
    /// event is emitted would also strip the message from the operator's own trace exporters.
    fn extract_span_events(&self, span: &LightSpanData) -> SpanEvents {
        let mut span_events = SpanEvents::default();
        span_events.events = span
            .events
            .iter()
            .filter_map(|light_event| prepare_span_event(light_event, &self.errors_configuration))
            .collect();
        span_events
    }

    fn base_prepare_span(&self, span: LightSpanData) -> SpanData {
        SpanData {
            span_context: SpanContext::new(
                span.trace_id,
                span.span_id,
                TraceFlags::default().with_sampled(true),
                true,
                TraceState::default(),
            ),
            parent_span_id: span.parent_span_id,
            parent_span_is_remote: false,
            span_kind: span.span_kind.clone(),
            name: span.name.clone(),
            start_time: span.start_time,
            end_time: span.end_time,
            attributes: span
                .attributes
                .iter()
                .map(|(k, v)| KeyValue::new(k.clone(), v.clone()))
                .collect(),
            events: self.extract_span_events(&span),
            links: SpanLinks::default(),
            status: span.status,
            instrumentation_scope: self.instrumentation_scope.clone(),
            dropped_attributes_count: span.droppped_attribute_count,
        }
    }

    /// Parses and redacts errors from ftv1 traces.
    /// Sets the span status to error if there are any errors.
    fn prepare_subgraph_span(&self, mut span: LightSpanData) -> SpanData {
        let mut status = Status::Unset;

        // If there is an FTV1 attribute, process it for error redaction and replace it
        if let Some(ftv1) = span.attributes.get(&APOLLO_PRIVATE_FTV1) {
            let subgraph_name = span
                .attributes
                .get(&SUBGRAPH_NAME)
                .and_then(extract_string)
                .unwrap_or_default();
            let subgraph_error_config = self
                .errors_configuration
                .subgraph
                .get_error_config(&subgraph_name);
            if let Some(Ok((trace_result, error_count))) =
                extract_ftv1_trace_with_error_count(ftv1, subgraph_error_config)
            {
                if error_count > 0 {
                    status = Status::error("ftv1")
                }
                let encoded = encode_ftv1_trace(&trace_result);
                span.attributes.insert(APOLLO_PRIVATE_FTV1, encoded.into());
            }
        }

        SpanData {
            span_context: SpanContext::new(
                span.trace_id,
                span.span_id,
                TraceFlags::default().with_sampled(true),
                true,
                TraceState::default(),
            ),
            parent_span_id: span.parent_span_id,
            parent_span_is_remote: false,
            span_kind: span.span_kind.clone(),
            name: span.name.clone(),
            start_time: span.start_time,
            end_time: span.end_time,
            attributes: span
                .attributes
                .iter()
                .map(|(k, v)| KeyValue::new(k.clone(), v.clone()))
                .collect(),
            events: self.extract_span_events(&span),
            links: SpanLinks::default(),
            status,
            instrumentation_scope: self.instrumentation_scope.clone(),
            dropped_attributes_count: span.droppped_attribute_count,
        }
    }
}

/// What replaces an error's message when the subgraph's errors are redacted. The same text the
/// FTV1 path uses.
const REDACTED: &str = "<redacted>";

/// Apply `telemetry.apollo.errors` to one span event, returning `None` if the event must not be
/// sent to Apollo at all.
///
/// The subgraph is named by the event's `GRAPHQL_ERROR_SERVICE` attribute, which is consumed here
/// and never exported. An event without one did not come from a subgraph and is passed through.
///
/// This mirrors what `preprocess_errors` does to the errors of an FTV1 trace:
/// - `send: false` drops the event;
/// - `redact: true` replaces the message and removes the error code, unless `redaction_policy`
///   is `extended`.
///
/// `emit_error_event` leaves the event's name empty. A name is redacted too if there is one, so
/// that giving these events a descriptive name later cannot reopen the leak.
fn prepare_span_event(
    light_event: &LightSpanEventData,
    errors_configuration: &ErrorsConfiguration,
) -> Option<Event> {
    let error_config = light_event
        .attributes
        .get(&Key::from_static_str(GRAPHQL_ERROR_SERVICE))
        .map(|service| {
            errors_configuration
                .subgraph
                .get_error_config(service.as_str().as_ref())
        });

    if error_config.is_some_and(|config| !config.send) {
        return None;
    }
    let redact = error_config.is_some_and(|config| config.redact);
    let redact_code = error_config.is_some_and(|config| {
        config.redact && !matches!(config.redaction_policy, ErrorRedactionPolicy::Extended)
    });

    let attributes = light_event
        .attributes
        .iter()
        .filter_map(|(key, value)| match key.as_str() {
            GRAPHQL_ERROR_SERVICE => None,
            GRAPHQL_ERROR_EXT_CODE if redact_code => None,
            FIELD_EXCEPTION_MESSAGE if redact => Some(KeyValue::new(key.clone(), REDACTED)),
            _ => Some(KeyValue::new(key.clone(), value.clone())),
        })
        .collect();

    let name = if redact && !light_event.name.is_empty() {
        REDACTED.into()
    } else {
        light_event.name.clone()
    };

    Some(Event::new(name, light_event.timestamp, attributes, 0))
}

impl SpanExporter for ApolloOtlpExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.otlp_exporter.export(batch).await?;
        // re-use the metric we already have in apollo_exporter but attach the protocol
        u64_counter!(
            "apollo.router.telemetry.studio.reports",
            "The number of reports submitted to Studio by the Router",
            1,
            report.type = ROUTER_REPORT_TYPE_TRACES,
            report.protocol = ROUTER_TRACING_PROTOCOL_OTLP
        );
        Ok(())
    }

    fn shutdown_with_timeout(&mut self, timeout: std::time::Duration) -> OTelSdkResult {
        self.otlp_exporter.shutdown_with_timeout(timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::SystemTime;

    use opentelemetry::Value;

    use super::*;
    use crate::plugins::telemetry::apollo::ErrorConfiguration;
    use crate::plugins::telemetry::apollo::SubgraphErrorConfig;
    use crate::plugins::telemetry::tracing::apollo_telemetry::GRAPHQL_ERROR_PATH;

    const UPSTREAM_MESSAGE: &str = "no account for jane@example.com";

    /// An error event, with the attributes of one from `emit_error_event` that survive the
    /// filtering done by `LightSpanData`. Unlike a real one it is named after its message, so
    /// that the tests cover the name as well.
    fn error_event(service: Option<&'static str>) -> LightSpanEventData {
        let mut attributes: HashMap<Key, Value> = HashMap::from([
            (
                Key::from_static_str(GRAPHQL_ERROR_EXT_CODE),
                "UPSTREAM_ERROR".into(),
            ),
            (
                Key::from_static_str(FIELD_EXCEPTION_MESSAGE),
                UPSTREAM_MESSAGE.into(),
            ),
            (Key::from_static_str(GRAPHQL_ERROR_PATH), "/user".into()),
        ]);
        if let Some(service) = service {
            attributes.insert(Key::from_static_str(GRAPHQL_ERROR_SERVICE), service.into());
        }
        LightSpanEventData {
            timestamp: SystemTime::now(),
            name: UPSTREAM_MESSAGE.into(),
            attributes,
        }
    }

    fn errors_configuration(all: ErrorConfiguration) -> ErrorsConfiguration {
        ErrorsConfiguration {
            subgraph: SubgraphErrorConfig {
                all,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The event's name and attributes, with the attributes keyed so that the assertions do not
    /// depend on their order.
    fn prepared(
        event: &LightSpanEventData,
        errors_configuration: &ErrorsConfiguration,
    ) -> Option<(String, HashMap<String, String>)> {
        prepare_span_event(event, errors_configuration).map(|event| {
            (
                event.name.to_string(),
                event
                    .attributes
                    .into_iter()
                    .map(|kv| (kv.key.to_string(), kv.value.as_str().to_string()))
                    .collect(),
            )
        })
    }

    fn attributes<const N: usize>(pairs: [(&str, &str); N]) -> HashMap<String, String> {
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn subgraph_error_event_is_redacted_by_default() {
        let (name, attrs) = prepared(
            &error_event(Some("connectors")),
            &ErrorsConfiguration::default(),
        )
        .expect("errors are sent by default");

        assert_eq!(name, REDACTED);
        assert_eq!(
            attrs,
            attributes([
                (FIELD_EXCEPTION_MESSAGE, REDACTED),
                (GRAPHQL_ERROR_PATH, "/user"),
            ])
        );
    }

    #[test]
    fn subgraph_error_event_keeps_its_message_when_redact_is_false() {
        let (name, attrs) = prepared(
            &error_event(Some("connectors")),
            &errors_configuration(ErrorConfiguration {
                redact: false,
                ..Default::default()
            }),
        )
        .expect("errors are sent by default");

        assert_eq!(name, UPSTREAM_MESSAGE);
        assert_eq!(
            attrs,
            attributes([
                (GRAPHQL_ERROR_EXT_CODE, "UPSTREAM_ERROR"),
                (FIELD_EXCEPTION_MESSAGE, UPSTREAM_MESSAGE),
                (GRAPHQL_ERROR_PATH, "/user"),
            ])
        );
    }

    #[test]
    fn extended_redaction_policy_keeps_the_error_code() {
        let (name, attrs) = prepared(
            &error_event(Some("connectors")),
            &errors_configuration(ErrorConfiguration {
                redaction_policy: ErrorRedactionPolicy::Extended,
                ..Default::default()
            }),
        )
        .expect("errors are sent by default");

        assert_eq!(name, REDACTED);
        assert_eq!(
            attrs,
            attributes([
                (GRAPHQL_ERROR_EXT_CODE, "UPSTREAM_ERROR"),
                (FIELD_EXCEPTION_MESSAGE, REDACTED),
                (GRAPHQL_ERROR_PATH, "/user"),
            ])
        );
    }

    #[test]
    fn subgraph_error_event_is_dropped_when_send_is_false() {
        let event = prepared(
            &error_event(Some("connectors")),
            &errors_configuration(ErrorConfiguration {
                send: false,
                // `send` decides on its own: nothing is sent, redacted or not
                redact: false,
                ..Default::default()
            }),
        );

        assert_eq!(event, None);
    }

    #[test]
    fn a_subgraph_can_override_the_setting_for_all_subgraphs() {
        let errors_configuration = ErrorsConfiguration {
            subgraph: SubgraphErrorConfig {
                all: ErrorConfiguration::default(),
                subgraphs: [(
                    "connectors".to_string(),
                    ErrorConfiguration {
                        redact: false,
                        ..Default::default()
                    },
                )]
                .into(),
            },
            ..Default::default()
        };

        let (overridden, _) = prepared(&error_event(Some("connectors")), &errors_configuration)
            .expect("errors are sent by default");
        let (other, _) = prepared(&error_event(Some("accounts")), &errors_configuration)
            .expect("errors are sent by default");

        assert_eq!(overridden, UPSTREAM_MESSAGE);
        assert_eq!(other, REDACTED);
    }

    /// This is the shape of the events sent today, and their empty name must stay empty.
    #[test]
    fn unnamed_event_stays_unnamed_when_redacted() {
        let mut event = error_event(Some("connectors"));
        event.name = "".into();

        let (name, attrs) =
            prepared(&event, &ErrorsConfiguration::default()).expect("errors are sent by default");

        assert_eq!(name, "");
        assert_eq!(attrs[FIELD_EXCEPTION_MESSAGE], REDACTED);
    }

    /// An event that names no subgraph was produced by the router itself, and the subgraph
    /// settings do not apply to it, however strict they are.
    #[test]
    fn event_without_a_service_is_left_alone() {
        let (name, attrs) = prepared(
            &error_event(None),
            &errors_configuration(ErrorConfiguration {
                send: false,
                ..Default::default()
            }),
        )
        .expect("the subgraph settings do not apply");

        assert_eq!(name, UPSTREAM_MESSAGE);
        assert_eq!(
            attrs,
            attributes([
                (GRAPHQL_ERROR_EXT_CODE, "UPSTREAM_ERROR"),
                (FIELD_EXCEPTION_MESSAGE, UPSTREAM_MESSAGE),
                (GRAPHQL_ERROR_PATH, "/user"),
            ])
        );
    }
}
