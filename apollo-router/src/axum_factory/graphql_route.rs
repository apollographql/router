//! The handler and middleware on the main listener's GraphQL route.

use std::fmt::Display;

use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::*;
use http::HeaderValue;
use http::Request;
use http::header::ACCEPT_ENCODING;
use http::header::CONTENT_ENCODING;
use http_body::Body;
use serde_json::json;
use tower::ServiceExt;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

use super::utils::ConnectionRouterService;
use crate::Context;
use crate::axum_factory::compression::Compressor;
use crate::graphql;
use crate::plugins::telemetry::config_new::router::instruments::ResponseBodySizeRecording;
use crate::plugins::telemetry::config_new::router::instruments::ResponseBodySizeRecordingStream;
use crate::services::router;

#[derive(Clone)]
pub(super) struct HandlerOptions {
    pub(super) early_cancel: bool,
    pub(super) log_on_broken_pipe: bool,
}

pub(super) async fn handle_graphql(
    Extension(options): Extension<HandlerOptions>,
    Extension(service): Extension<ConnectionRouterService>,
    http_request: Request<axum::body::Body>,
) -> impl IntoResponse {
    let HandlerOptions {
        early_cancel,
        log_on_broken_pipe,
    } = options;
    let request: router::Request = http_request.into();
    let context = request.context.clone();
    let accept_encoding = request
        .router_request
        .headers()
        .get(ACCEPT_ENCODING)
        .cloned();

    let res = if early_cancel {
        service.oneshot(request).await
    } else {
        // to make sure we can record request handling when the client closes the connection prematurely,
        // we execute the request in a separate task that will run until we get the first response, which
        // means it went through the entire pipeline at least once (not looking at deferred responses or
        // subscription events). This is a bit wasteful, so to avoid unneeded subgraph calls, we insert in
        // the context a flag to indicate that the request is canceled and subgraph calls should not be made
        let mut cancel_handler = CancelHandler::new(&context, log_on_broken_pipe);
        let task = service
            .oneshot(request)
            .with_current_subscriber()
            .in_current_span();
        let res = match tokio::task::spawn(task).await {
            Ok(res) => res,
            Err(err) => return internal_server_error(err),
        };
        cancel_handler.on_response();
        res
    };

    match res {
        Err(err) => internal_server_error(err),
        Ok(response) => {
            let (mut parts, body) = response.response.into_parts();

            let opt_compressor = accept_encoding
                .as_ref()
                .and_then(|value| value.to_str().ok())
                .and_then(|v| Compressor::new(v.split(',').map(|s| s.trim())));

            let response_body_size_recording = context
                .extensions()
                .with_lock(|lock| lock.remove::<ResponseBodySizeRecording>());

            let body = match opt_compressor {
                None => {
                    if let Some(recording) = response_body_size_recording
                        && let Some(size) = body.size_hint().exact()
                    {
                        recording.record_byte_count(size);
                    }

                    body
                }
                Some(compressor) => {
                    parts.headers.insert(
                        CONTENT_ENCODING,
                        HeaderValue::from_static(compressor.content_encoding()),
                    );

                    let stream = compressor.process(body);
                    match response_body_size_recording {
                        Some(recording) => router::body::from_result_stream(
                            ResponseBodySizeRecordingStream::new(stream, recording),
                        ),
                        None => router::body::from_result_stream(stream),
                    }
                }
            };

            http::Response::from_parts(parts, body).into_response()
        }
    }
}

fn internal_server_error<T>(err: T) -> Response
where
    T: Display,
{
    tracing::error!(
        code = "INTERNAL_SERVER_ERROR",
        %err,
    );

    // This intentionally doesn't include an error message as this could represent leakage of internal information.
    // The error message is logged above.
    let error = graphql::Error::builder()
        .message("internal server error")
        .extension_code("INTERNAL_SERVER_ERROR")
        .build();

    let response = graphql::Response::builder().error(error).build();

    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!(response))).into_response()
}

struct CancelHandler<'a> {
    context: &'a Context,
    got_first_response: bool,
    log_on_broken_pipe: bool,
    span: tracing::Span,
}

impl<'a> CancelHandler<'a> {
    fn new(context: &'a Context, log_on_broken_pipe: bool) -> Self {
        CancelHandler {
            context,
            got_first_response: false,
            log_on_broken_pipe,
            span: tracing::Span::current(),
        }
    }

    fn on_response(&mut self) {
        self.got_first_response = true;
    }
}

impl Drop for CancelHandler<'_> {
    fn drop(&mut self) {
        if !self.got_first_response {
            if self.log_on_broken_pipe {
                self.span
                    .in_scope(|| tracing::error!("broken pipe: the client closed the connection"));
            }
            self.context
                .extensions()
                .with_lock(|lock| lock.insert(CanceledRequest));
        }
    }
}

pub(crate) struct CanceledRequest;

#[cfg(test)]
mod tests {
    use http::header::ACCEPT;
    use http::header::CONTENT_TYPE;
    use tower::Service;

    use super::*;
    use crate::assert_snapshot_subscriber;

    // Drive the http router call into its cancellation-handling path (where `CancelHandler`
    // is constructed) and then deterministically cancel it before completion. With
    // `log_on_broken_pipe = true`, dropping `CancelHandler` without an
    // intervening `on_response` is what emits the "broken pipe" error log asserted on below.
    #[tokio::test(flavor = "multi_thread")]
    async fn request_cancel_log() {
        let mut http_router = crate::TestHarness::builder()
            .configuration_yaml(include_str!("testdata/log_on_broken_pipe.router.yaml"))
            .expect("invalid configuration")
            .schema(include_str!("../testdata/supergraph.graphql"))
            .build_http_service()
            .await
            .unwrap();

        async {
            cancel_after_first_poll(&mut http_router).await;
        }
        .with_subscriber(assert_snapshot_subscriber!(
            tracing_core::LevelFilter::ERROR
        ))
        .await
    }

    // Same shape as `request_cancel_log`, but with `log_on_broken_pipe = false`,
    // so the snapshot asserts that no error log is emitted on cancellation.
    #[tokio::test(flavor = "multi_thread")]
    async fn request_cancel_no_log() {
        let mut http_router = crate::TestHarness::builder()
            .configuration_yaml(include_str!("testdata/no_log_on_broken_pipe.router.yaml"))
            .expect("invalid configuration")
            .schema(include_str!("../testdata/supergraph.graphql"))
            .build_http_service()
            .await
            .unwrap();

        async {
            cancel_after_first_poll(&mut http_router).await;
        }
        .with_subscriber(assert_snapshot_subscriber!(
            tracing_core::LevelFilter::ERROR
        ))
        .await
    }

    // Drive `http_router.call(...)` to its first `Pending` (which is what constructs the
    // request's `CancelHandler` inside the production code path) and then drop the future to
    // cancel it. Using `futures::poll!` instead of a `tokio::time::timeout` race makes
    // "polled then cancelled" deterministic regardless of scheduler timing.
    async fn cancel_after_first_poll(http_router: &mut crate::test_harness::HttpService) {
        use std::task::Poll;

        let request = http::Request::builder()
            .method("POST")
            .uri("/")
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json")
            .body(router::body::from_bytes(
                r#"{"query":"query { me { name }}"}"#,
            ))
            .unwrap();

        // `HttpService::call` already returns a `Pin<Box<dyn Future + Send>>`, so we can
        // poll it via `.as_mut()` and explicitly drop it without `tokio::pin!` (which would
        // shadow the binding with a `Pin<&mut _>` and make the subsequent `drop` a no-op
        // on the underlying boxed future).
        let mut call_fut = http_router.call(request);

        // First poll drives the router synchronously through `CancelHandler::new` into the
        // inner `tokio::task::spawn(task).await`, which returns `Pending`. After this point
        // dropping the future will run `CancelHandler::Drop` with
        // `got_first_response == false`.
        let first = futures::poll!(call_fut.as_mut());
        assert!(
            matches!(first, Poll::Pending),
            "expected first poll of the router call to be Pending so the request enters \
             the cancellation-handling path; got {:?}",
            first
        );

        drop(call_fut);
    }
}
