//! Trace provider construction
//!
//! This module provides tools for building OpenTelemetry tracer providers from router configuration.
//!
//! ## Purpose
//!
//! The [`TracingBuilder`] constructs a tracer provider that handles distributed tracing across
//! multiple backends (OTLP, Datadog, Apollo). It also configures trace propagation to
//! ensure trace context is properly propagated across service boundaries.
//!
//! ## Configurator Pattern
//!
//! The [`TracingConfigurator`] trait allows different trace exporters to contribute span processors
//! to the builder. Each exporter (OTLP, Datadog, Apollo) implements this trait to add its
//! specific span processing logic.
//!
//! ## Propagation
//!
//! The [`create_propagator`] function builds a composite propagator supporting multiple trace
//! context formats (W3C Trace Context, Datadog, AWS X-Ray). This allows the router
//! to interoperate with services using different tracing systems.

use std::time::Duration;

use opentelemetry::Context;
use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::Span;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanProcessor;
use tokio::runtime::Handle;
use tokio::runtime::RuntimeFlavor;
use tokio::task::block_in_place;
use tower::BoxError;

use crate::plugins::telemetry::CustomTraceIdPropagator;
use crate::plugins::telemetry::config::Conf;
use crate::plugins::telemetry::config::Propagation;
use crate::plugins::telemetry::config::Tracing;
use crate::plugins::telemetry::config::TracingCommon;

/// Builder for constructing OpenTelemetry tracer providers with multiple exporters
pub(crate) struct TracingBuilder<'a> {
    common: &'a TracingCommon,
    builder: opentelemetry_sdk::trace::TracerProviderBuilder,
}

impl<'a> TracingBuilder<'a> {
    pub(crate) fn new(config: &'a Conf) -> Self {
        let common = &config.exporters.tracing.common;
        Self {
            common,
            builder: common.configure_tracer_provider_builder(
                opentelemetry_sdk::trace::SdkTracerProvider::builder(),
            ),
        }
    }

    pub(crate) fn configure<T: TracingConfigurator>(&mut self, config: &T) -> Result<(), BoxError> {
        if config.is_enabled() {
            return config.configure(self);
        }
        Ok(())
    }

    pub(crate) fn tracing_common(&self) -> &TracingCommon {
        self.common
    }

    pub(crate) fn with_span_processor<T: SpanProcessor + 'static>(&mut self, span_processor: T) {
        let builder = std::mem::take(&mut self.builder);
        self.builder = builder.with_span_processor(BlockingLifecycleSpanProcessor(span_processor));
    }

    pub(crate) fn build(self) -> SdkTracerProvider {
        self.builder.build()
    }
}

/// Lets the async export loop run while the SDK waits for flush or shutdown.
#[derive(Debug)]
struct BlockingLifecycleSpanProcessor<T>(T);

impl<T: SpanProcessor> SpanProcessor for BlockingLifecycleSpanProcessor<T> {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        self.0.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        self.0.on_end(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        block_for_export(|| self.0.force_flush())
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        block_for_export(|| self.0.shutdown_with_timeout(timeout))
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.0.set_resource(resource);
    }
}

fn block_for_export(operation: impl FnOnce() -> OTelSdkResult) -> OTelSdkResult {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            block_in_place(operation)
        }
        // A current-thread caller is separate from the Router runtime polling export.
        _ => operation(),
    }
}

pub(crate) fn create_propagator(
    propagation: &Propagation,
    tracing: &Tracing,
) -> TextMapCompositePropagator {
    let mut propagators: Vec<Box<dyn TextMapPropagator + Send + Sync + 'static>> = Vec::new();

    if tracing.is_baggage_propagation_enabled() {
        propagators.push(Box::<opentelemetry_sdk::propagation::BaggagePropagator>::default());
    }
    if tracing.is_trace_context_propagation_enabled() {
        propagators.push(Box::<opentelemetry_sdk::propagation::TraceContextPropagator>::default());
    }
    if tracing.is_datadog_propagation_enabled() {
        if tracing.is_trace_context_propagation_enabled()
            || tracing.is_aws_xray_propagation_enabled()
        {
            if tracing.datadog.enabled && propagation.datadog.unwrap_or(false) {
                tracing::warn!(
                    "if the datadog exporter is enabled and any other propagator except for baggage is enabled, the datadog propagator should be disabled to avoid trace id conflicts"
                );
            } else if let Some(true) = propagation.datadog {
                tracing::warn!(
                    "datadog propagation should not be used with any other propagator except for baggage to avoid trace id conflicts"
                );
            } else if propagation.datadog.is_none() {
                tracing::warn!(
                    "datadog propagation should be explicitly disabled if the datadog exporter is enabled and any propagator other than baggage is enabled to avoid trace id conflicts"
                );
            }
        }

        propagators.push(Box::<
            crate::plugins::telemetry::tracing::datadog_exporter::DatadogPropagator,
        >::default());
    }
    if propagation.aws_xray {
        propagators.push(Box::<opentelemetry_aws::trace::XrayPropagator>::default());
    }

    // This propagator MUST come last because the user is trying to override the default behavior of the
    // other propagators.
    if let Some(from_request_header) = &propagation.request.header_name {
        propagators.push(Box::new(CustomTraceIdPropagator::new(
            from_request_header.to_string(),
            propagation.request.format.clone(),
        )));
    }
    TextMapCompositePropagator::new(propagators)
}

/// Trait for trace exporters to contribute to tracer provider construction
pub(crate) trait TracingConfigurator {
    fn config(conf: &Conf) -> &Self;
    fn is_enabled(&self) -> bool;
    fn configure(&self, builder: &mut TracingBuilder) -> Result<(), BoxError>;
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::sync::mpsc;

    use opentelemetry::trace::Span as _;
    use opentelemetry::trace::SpanId;
    use opentelemetry::trace::Tracer as _;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::error::OTelSdkError;
    use opentelemetry_sdk::trace::Sampler;

    use super::*;

    #[derive(Debug, PartialEq)]
    enum ProcessorCall {
        Resource(Resource),
        Start(SpanId, Option<&'static str>),
        End(SpanId, Cow<'static, str>),
        Flush,
        Shutdown(Duration),
    }

    #[derive(Debug)]
    struct RecordingProcessor(mpsc::Sender<ProcessorCall>);

    impl SpanProcessor for RecordingProcessor {
        fn on_start(&self, span: &mut Span, cx: &Context) {
            let _ = self.0.send(ProcessorCall::Start(
                span.span_context().span_id(),
                cx.get::<&'static str>().copied(),
            ));
        }

        fn on_end(&self, span: SpanData) {
            let _ = self
                .0
                .send(ProcessorCall::End(span.span_context.span_id(), span.name));
        }

        fn force_flush(&self) -> OTelSdkResult {
            let _ = self.0.send(ProcessorCall::Flush);
            Err(OTelSdkError::Timeout(Duration::from_secs(1)))
        }

        fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
            let _ = self.0.send(ProcessorCall::Shutdown(timeout));
            Err(OTelSdkError::Timeout(timeout))
        }

        fn set_resource(&mut self, resource: &Resource) {
            let _ = self.0.send(ProcessorCall::Resource(resource.clone()));
        }
    }

    #[test]
    fn span_processor_guard_preserves_hooks_and_results() -> Result<(), BoxError> {
        let (observed, calls) = mpsc::channel();
        let mut guarded = BlockingLifecycleSpanProcessor(RecordingProcessor(observed));
        let resource = Resource::builder_empty()
            .with_service_name("guard test")
            .build();
        let cx = Context::new().with_value("parent marker");
        let provider = SdkTracerProvider::builder()
            .with_sampler(Sampler::AlwaysOn)
            .build();
        let mut span = provider.tracer("test").start_with_context("test span", &cx);
        let id = span.span_context().span_id();
        guarded.set_resource(&resource);
        guarded.on_start(&mut span, &cx);
        guarded.on_end(
            span.exported_data()
                .ok_or("SDK did not record the test span")?,
        );

        assert!(matches!(
            guarded.force_flush(),
            Err(OTelSdkError::Timeout(duration)) if duration == Duration::from_secs(1)
        ));
        let nondefault_timeout = Duration::from_millis(125);
        for timeout in [Duration::ZERO, nondefault_timeout] {
            assert!(matches!(
                guarded.shutdown_with_timeout(timeout),
                Err(OTelSdkError::Timeout(duration)) if duration == timeout
            ));
        }
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [
                ProcessorCall::Resource(resource),
                ProcessorCall::Start(id, Some("parent marker")),
                ProcessorCall::End(id, "test span".into()),
                ProcessorCall::Flush,
                ProcessorCall::Shutdown(Duration::ZERO),
                ProcessorCall::Shutdown(nondefault_timeout),
            ]
        );
        Ok(())
    }
}
