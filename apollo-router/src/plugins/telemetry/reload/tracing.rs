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

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use opentelemetry::Context;
use opentelemetry::propagation::TextMapCompositePropagator;
use opentelemetry::propagation::TextMapPropagator;
use opentelemetry::trace::SpanId;
use opentelemetry::trace::TraceContextExt;
use opentelemetry::trace::TraceId;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkError;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::IdGenerator;
use opentelemetry_sdk::trace::RandomIdGenerator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::Span;
use opentelemetry_sdk::trace::SpanData;
use opentelemetry_sdk::trace::SpanProcessor;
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
                opentelemetry_sdk::trace::SdkTracerProvider::builder()
                    .with_id_generator(PropagatedTraceIdGenerator::default()),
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
        self.builder =
            builder.with_span_processor(BlockingLifecycleSpanProcessor(Arc::new(span_processor)));
    }

    pub(crate) fn build(self) -> SdkTracerProvider {
        self.builder.build()
    }
}

/// Lets the async export loop run while the SDK waits for flush or shutdown.
///
/// Both wait in `block_in_place`, which panics on a current-thread runtime, where the waiting
/// thread may be the one that has to run the export loop: a panic is easier to find than a hang.
/// That includes the shutdown when the last provider clone is dropped, which aborts the process
/// if the thread is already unwinding. The Router binary always builds a multi-thread runtime.
///
/// The SDK's async batch processor ignores the shutdown timeout and waits for its export loop
/// with no limit, and a runtime that is shutting down can stop polling that loop before the last
/// provider clone is dropped. So shutdown runs on a thread of its own, which shares the processor
/// so that it can outlive the wait.
#[derive(Debug)]
struct BlockingLifecycleSpanProcessor<T>(Arc<T>);

impl<T: SpanProcessor + 'static> SpanProcessor for BlockingLifecycleSpanProcessor<T> {
    fn on_start(&self, span: &mut Span, cx: &Context) {
        self.0.on_start(span, cx);
    }

    fn on_end(&self, span: SpanData) {
        self.0.on_end(span);
    }

    fn force_flush(&self) -> OTelSdkResult {
        // Flush takes no timeout, so it waits for as long as nothing polls the export loop.
        block_in_place(|| self.0.force_flush())
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let processor = Arc::clone(&self.0);
        block_in_place(move || {
            let (sender, outcome) = mpsc::channel();
            std::thread::Builder::new()
                .name("span-processor-shutdown".to_string())
                .spawn(move || {
                    let _ = sender.send(processor.shutdown_with_timeout(timeout));
                })
                .map_err(|error| {
                    OTelSdkError::InternalFailure(format!(
                        "failed to start span processor shutdown: {error}"
                    ))
                })?;
            match outcome.recv_timeout(timeout) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    ::tracing::error!(
                        ?timeout,
                        "OTel span processor shutdown timed out; buffered spans may not be exported"
                    );
                    Err(OTelSdkError::Timeout(timeout))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(OTelSdkError::InternalFailure(
                    "span processor shutdown thread exited without a result".to_string(),
                )),
            }
        })
    }

    fn set_resource(&mut self, resource: &Resource) {
        // The SDK sets the resource while it builds the provider, before shutdown can share
        // the processor, so this always has the only reference.
        if let Some(processor) = Arc::get_mut(&mut self.0) {
            processor.set_resource(resource);
        }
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

/// Gives a root span the trace id of a current context that has a trace id but no span id.
///
/// The request header propagator, and the Datadog and X-Ray propagators when a request carries no
/// parent span id, extract such a context. Since `opentelemetry_sdk` 0.33.1 the SDK does not take
/// the trace id from it and asks for a new one instead. `PropagatingMakeSpan` makes the extracted
/// context current before it creates the router span, so the router span stays a root span on
/// the propagated trace, as it was before 0.33.1.
#[derive(Debug, Default)]
struct PropagatedTraceIdGenerator(RandomIdGenerator);

impl IdGenerator for PropagatedTraceIdGenerator {
    fn new_trace_id(&self) -> TraceId {
        let cx = Context::current();
        let span = cx.span();
        let span_context = span.span_context();
        if span_context.trace_id() != TraceId::INVALID && span_context.span_id() == SpanId::INVALID
        {
            span_context.trace_id()
        } else {
            self.0.new_trace_id()
        }
    }

    fn new_span_id(&self) -> SpanId {
        self.0.new_span_id()
    }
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
    use std::collections::HashMap;

    use opentelemetry::trace::Span as _;
    use opentelemetry::trace::SpanContext;
    use opentelemetry::trace::TraceFlags;
    use opentelemetry::trace::TraceState;
    use opentelemetry::trace::Tracer as _;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_aws::trace::XrayPropagator;
    use opentelemetry_sdk::trace::Sampler;

    use super::*;
    use crate::plugins::telemetry::config::TraceIdFormat;
    use crate::plugins::telemetry::tracing::datadog_exporter::DatadogPropagator;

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
            // Not `Timeout`, so a forwarded result can't be mistaken for the guard giving up.
            Err(OTelSdkError::AlreadyShutdown)
        }

        fn set_resource(&mut self, resource: &Resource) {
            let _ = self.0.send(ProcessorCall::Resource(resource.clone()));
        }
    }

    #[test]
    fn span_processor_guard_preserves_hooks_and_results() -> Result<(), BoxError> {
        let (observed, calls) = mpsc::channel();
        let mut guarded = BlockingLifecycleSpanProcessor(Arc::new(RecordingProcessor(observed)));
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
        let nondefault_timeout = Duration::from_secs(3);
        assert!(matches!(
            guarded.shutdown_with_timeout(nondefault_timeout),
            Err(OTelSdkError::AlreadyShutdown)
        ));
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [
                ProcessorCall::Resource(resource),
                ProcessorCall::Start(id, Some("parent marker")),
                ProcessorCall::End(id, "test span".into()),
                ProcessorCall::Flush,
                ProcessorCall::Shutdown(nondefault_timeout),
            ]
        );
        Ok(())
    }

    #[rstest::rstest]
    #[case::request_header(
        Box::new(CustomTraceIdPropagator::new("x-trace-id".to_string(), TraceIdFormat::Uuid)),
        ("x-trace-id", "04f9e396-465c-4840-bc2b-f493b8b1a7fc"),
        TraceId::from(0x04f9e396465c4840bc2bf493b8b1a7fc_u128)
    )]
    #[case::datadog_without_parent_id(
        Box::new(DatadogPropagator::default()),
        ("x-datadog-trace-id", "1234"),
        TraceId::from(1234_u128)
    )]
    #[case::xray_without_parent(
        Box::new(XrayPropagator::default()),
        ("x-amzn-trace-id", "Root=1-5759e988-bd862e3fe1be46a994272793"),
        TraceId::from(0x5759e988bd862e3fe1be46a994272793_u128)
    )]
    fn trace_id_without_span_id_starts_a_root_span_on_that_trace(
        #[case] propagator: Box<dyn TextMapPropagator>,
        #[case] header: (&str, &str),
        #[case] trace_id: TraceId,
    ) -> Result<(), BoxError> {
        let mut config = Conf::default();
        // Records the span whatever sampling decision the header carries.
        config.exporters.tracing.common.parent_based_sampler = false;
        let provider = TracingBuilder::new(&config).build();
        let cx = propagator.extract(&HashMap::from([(
            header.0.to_string(),
            header.1.to_string(),
        )]));

        // `PropagatingMakeSpan` makes the extracted context current while the router span starts.
        let _current = cx.clone().attach();
        let span = provider
            .tracer("test")
            .start_with_context("router", &cx)
            .exported_data()
            .ok_or("SDK did not record the router span")?;

        assert_eq!(span.span_context.trace_id(), trace_id);
        assert_eq!(span.parent_span_id, SpanId::INVALID);
        Ok(())
    }

    #[test]
    fn root_span_started_inside_a_trace_starts_a_new_trace() {
        let provider = TracingBuilder::new(&Conf::default()).build();
        let current_trace_id = TraceId::from(1_u128);
        let _current = Context::new()
            .with_remote_span_context(SpanContext::new(
                current_trace_id,
                SpanId::from(1_u64),
                TraceFlags::SAMPLED,
                true,
                TraceState::default(),
            ))
            .attach();

        let span = provider
            .tracer("test")
            .start_with_context("root", &Context::new());

        assert_ne!(span.span_context().trace_id(), current_trace_id);
    }
}
