//! Utilities used for [`super::AxumHttpServerFactory`]

use std::net::SocketAddr;
use std::sync::Arc;

use apollo_service_pool::PooledLayer;
use apollo_service_pool::ServicePoolConfig;
use opentelemetry::global;
use opentelemetry::trace::TraceContextExt;
use tower::Layer as _;
use tower_http::trace::MakeSpan;
use tracing::Span;

use crate::plugins::telemetry::consts::OTEL_STATUS_CODE;
use crate::plugins::telemetry::consts::OTEL_STATUS_CODE_ERROR;
use crate::plugins::telemetry::span_factory;
use crate::services::router;
use crate::uplink::license_enforcement::LICENSE_EXPIRED_SHORT_MESSAGE;
use crate::uplink::license_enforcement::LicenseState;

#[derive(Clone, Default)]
pub(crate) struct PropagatingMakeSpan {
    pub(crate) license: Arc<LicenseState>,
}

impl<B> MakeSpan<B> for PropagatingMakeSpan {
    fn make_span(&mut self, request: &http::Request<B>) -> Span {
        // This method needs to be moved to the telemetry plugin once we have a hook for the http request.

        // Before we make the span we need to attach span info that may have come in from the request.
        let context = global::get_text_map_propagator(|propagator| {
            propagator.extract(&opentelemetry_http::HeaderExtractor(request.headers()))
        });

        // If there was no span from the request then it will default to the NOOP span.
        // Attaching the NOOP span has the effect of preventing further tracing.
        let span = if context.span().span_context().is_valid()
            || context.span().span_context().trace_id() != opentelemetry::trace::TraceId::INVALID
        {
            // We have a valid remote span, attach it to the current thread before creating the root span.
            let _context_guard = context.attach();
            span_factory::create_router(request)
        } else {
            // No remote span, we can go ahead and create the span without context.
            span_factory::create_router(request)
        };
        if matches!(
            &*self.license,
            LicenseState::LicensedWarn { limits: _ } | LicenseState::LicensedHalt { limits: _ }
        ) {
            span.record(OTEL_STATUS_CODE, OTEL_STATUS_CODE_ERROR);
            span.record("apollo_router.license", LICENSE_EXPIRED_SHORT_MESSAGE);
        }

        span
    }
}

#[derive(Clone)]
pub(crate) struct ConnectionInfo {
    pub(crate) peer_address: Option<SocketAddr>,
    pub(crate) server_address: Option<SocketAddr>,
}

pub(crate) type ConnectionRouterService =
    tower::util::BoxCloneSyncService<router::Request, router::Response, tower::BoxError>;

/// Wraps a router service so every connection can share it.
///
/// Each request takes its own instance of the pipeline from a pool named `connection`, so
/// requests don't queue for one another, and a request whose instance isn't ready waits for it
/// rather than being rejected.
pub(crate) fn connection_router_service(
    service: router::BoxCloneService,
) -> ConnectionRouterService {
    ConnectionRouterService::new(
        PooledLayer::new("connection", &ServicePoolConfig::default()).layer(service),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tower::ServiceExt;

    use super::*;

    #[tokio::test]
    async fn a_request_waits_for_the_pipeline_to_be_ready() {
        let (mock, mut handle) = tower_test::mock::pair::<router::Request, router::Response>();
        handle.allow(0);
        let service = connection_router_service(router::BoxCloneService::new(mock));

        let request = tokio::spawn(
            service.oneshot(
                router::Request::fake_builder()
                    .build()
                    .expect("a fake request builds"),
            ),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!request.is_finished(), "the request waits for the pipeline");

        handle.allow(1);
        let (request_sent, response) = handle
            .next_request()
            .await
            .expect("the request reaches the pipeline once it is ready");
        response.send_response(
            router::Response::fake_builder()
                .context(request_sent.context)
                .build()
                .expect("a fake response builds"),
        );

        let answered = request
            .await
            .expect("the request task completes")
            .expect("the pipeline answers");
        assert_eq!(answered.response.status(), http::StatusCode::OK);
    }
}
