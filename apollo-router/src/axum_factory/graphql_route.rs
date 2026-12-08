//! Tower layers for taking in HTTP requests to the router pipeline.

use std::convert::Infallible;
use std::fmt::Display;
use std::task::Poll;

use axum::http::StatusCode;
use axum::response::*;
use futures::FutureExt;
use futures::TryFutureExt;
use futures::future::BoxFuture;
use futures::future::Either;
use futures::future::MapOk;
use futures::future::Ready;
use futures::future::ready;
use http::HeaderValue;
use http::Method;
use http::Request;
use http::header::ACCEPT_ENCODING;
use http::header::ALLOW;
use http::header::CONTENT_ENCODING;
use http::header::CONTENT_LENGTH;
use http_body::Body;
use serde_json::json;
use tower::BoxError;
use tower::Layer;
use tower::Service;
use tower::ServiceExt;
use tower_http::set_header::SetResponseHeaderLayer;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

use crate::Context;
use crate::axum_factory::compression::Compressor;
use crate::graphql;
use crate::plugins::telemetry::config_new::router::instruments::ResponseBodySizeRecording;
use crate::plugins::telemetry::config_new::router::instruments::ResponseBodySizeRecordingStream;
use crate::services::router;

/// Allows only `GET`, `HEAD` and `POST` requests through to the inner service,
/// and rejects the rest with HTTP 405.
#[derive(Clone, Copy, Default)]
pub(super) struct MethodCheckLayer;

impl<S> Layer<S> for MethodCheckLayer {
    type Service = MethodCheck<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MethodCheck { inner }
    }
}

#[derive(Clone)]
pub(super) struct MethodCheck<S> {
    inner: S,
}

impl<S, B> Service<Request<B>> for MethodCheck<S>
where
    S: Service<Request<B>, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Either<Ready<Result<Response, S::Error>>, S::Future>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        match *request.method() {
            Method::GET | Method::HEAD | Method::POST => Either::Right(self.inner.call(request)),
            _ => Either::Left(ready(Ok(method_not_allowed()))),
        }
    }
}

fn method_not_allowed() -> Response {
    http::Response::builder()
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header(ALLOW, "GET,HEAD,POST")
        .header(CONTENT_LENGTH, 0)
        .body(axum::body::Body::empty())
        .expect("the status and headers are valid")
}

/// Returns a layer that sets the `Content-Length` header for bodies with a fixed size.
///
/// If the header is already present or the body does not have a fixed size, does nothing.
pub(super) fn set_content_length<B: Body>()
-> SetResponseHeaderLayer<impl Fn(&http::Response<B>) -> Option<HeaderValue> + Clone> {
    SetResponseHeaderLayer::if_not_present(CONTENT_LENGTH, |response: &http::Response<B>| {
        response.body().size_hint().exact().map(HeaderValue::from)
    })
}

/// Empties the body of the response to a `HEAD` request, keeping its status and headers.
#[derive(Clone, Copy, Default)]
pub(super) struct StripHeadBodyLayer;

impl<S> Layer<S> for StripHeadBodyLayer {
    type Service = StripHeadBody<S>;

    fn layer(&self, inner: S) -> Self::Service {
        StripHeadBody { inner }
    }
}

#[derive(Clone)]
pub(super) struct StripHeadBody<S> {
    inner: S,
}

impl<S, B> Service<Request<B>> for StripHeadBody<S>
where
    S: Service<Request<B>, Response = Response>,
{
    type Response = Response;
    type Error = S::Error;
    type Future = Either<S::Future, MapOk<S::Future, fn(Response) -> Response>>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: Request<B>) -> Self::Future {
        if request.method() == Method::HEAD {
            Either::Right(self.inner.call(request).map_ok(without_body as fn(_) -> _))
        } else {
            Either::Left(self.inner.call(request))
        }
    }
}

fn without_body(response: Response) -> Response {
    response.map(|_| axum::body::Body::empty())
}

/// Options for how to handle cancellation of requests.
#[derive(Clone, Copy)]
pub(super) struct CancellationOptions {
    /// Whether to drop the inner response future as soon as the request goes away.
    ///
    /// If set to `false`, the response future will be driven to completion even if the client went
    /// away. A `CanceledRequest` value will be added to the request context's extensions so
    /// downstream services can avoid doing additional expensive work in this case and return early.
    pub(super) early_cancel: bool,
    /// Log an error if the client went away before the first response. Only applies when
    /// `early_cancel` is `false`.
    pub(super) log_on_broken_pipe: bool,
}

/// Translates incoming HTTP requests to router requests, and the inverse for responses.
///
/// Its service is always ready: each request clones the pipeline and waits for its readiness
/// inside the call, and a pipeline error becomes a 500 GraphQL response.
///
/// Currently, this also handles:
/// - Cancellation of the request (i.e. client goes away)
/// - Compression of the response
/// - Metrics for response body size
#[derive(Clone)]
pub(super) struct HttpToRouterRequestLayer {
    options: CancellationOptions,
}

impl HttpToRouterRequestLayer {
    pub(super) fn new(options: CancellationOptions) -> Self {
        Self { options }
    }
}

impl<S> Layer<S> for HttpToRouterRequestLayer {
    type Service = HttpToRouterRequestService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        HttpToRouterRequestService {
            inner,
            options: self.options,
        }
    }
}

#[derive(Clone)]
pub(super) struct HttpToRouterRequestService<S> {
    inner: S,
    options: CancellationOptions,
}

impl<S> Service<Request<axum::body::Body>> for HttpToRouterRequestService<S>
where
    S: Service<router::Request, Response = router::Response, Error = BoxError>
        + Clone
        + Send
        + 'static,
    S::Future: Send,
{
    type Response = Response;
    type Error = Infallible;
    type Future = BoxFuture<'static, Result<Response, Infallible>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<axum::body::Body>) -> Self::Future {
        Box::pin(handle_graphql(self.options, self.inner.clone(), request).map(Ok))
    }
}

async fn handle_graphql<S>(
    options: CancellationOptions,
    service: S,
    http_request: Request<axum::body::Body>,
) -> Response
where
    S: Service<router::Request, Response = router::Response, Error = BoxError> + Send + 'static,
    S::Future: Send,
{
    let CancellationOptions {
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
    use tower::ServiceBuilder;

    use super::*;
    use crate::assert_snapshot_subscriber;

    #[tokio::test]
    async fn method_check_passes_get_head_and_post_to_the_inner_service() {
        for method in [Method::GET, Method::HEAD, Method::POST] {
            let (inner, mut handle) =
                tower_test::mock::pair::<Request<axum::body::Body>, Response>();
            let driver = tokio::spawn(async move {
                let (request, respond) = handle.next_request().await.unwrap();
                respond.send_response(Response::new(axum::body::Body::empty()));
                request.method().clone()
            });
            let request = Request::builder()
                .method(method.clone())
                .body(axum::body::Body::empty())
                .unwrap();

            let service = ServiceBuilder::new().layer(MethodCheckLayer).service(inner);
            let response = service.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(driver.await.unwrap(), method);
        }
    }

    #[tokio::test]
    async fn method_check_answers_other_methods_with_405() {
        for method in [Method::PUT, Method::DELETE, Method::PATCH, Method::OPTIONS] {
            let (inner, handle) = tower_test::mock::pair::<Request<axum::body::Body>, Response>();
            let request = Request::builder()
                .method(method)
                .body(axum::body::Body::empty())
                .unwrap();

            let service = ServiceBuilder::new().layer(MethodCheckLayer).service(inner);
            let response = service.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()[ALLOW], "GET,HEAD,POST");
            assert_eq!(response.headers()[CONTENT_LENGTH], "0");
            assert!(response.body().is_end_stream());
            crate::plugin::test::assert_no_mock_calls(handle).await;
        }
    }

    #[tokio::test]
    async fn graphql_request_calls_the_pipeline_and_returns_its_response() {
        for early_cancel in [true, false] {
            let (pipeline, mut handle) =
                tower_test::mock::pair::<router::Request, router::Response>();
            let driver = tokio::spawn(async move {
                let (request, respond) = handle.next_request().await.unwrap();
                respond.send_response(
                    router::Response::http_response_builder()
                        .response(http::Response::new(router::body::from_bytes(
                            r#"{"data":{"__typename":"Query"}}"#,
                        )))
                        .context(Context::new())
                        .build()
                        .unwrap(),
                );
                request.router_request.method().clone()
            });
            let request = Request::builder()
                .method(Method::POST)
                .body(axum::body::Body::empty())
                .unwrap();

            let service = ServiceBuilder::new()
                .layer(HttpToRouterRequestLayer::new(CancellationOptions {
                    early_cancel,
                    log_on_broken_pipe: false,
                }))
                .service(pipeline);
            let response = service.oneshot(request).await.unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                router::body::into_bytes(response.into_body())
                    .await
                    .unwrap(),
                r#"{"data":{"__typename":"Query"}}"#
            );
            assert_eq!(driver.await.unwrap(), Method::POST);
        }
    }

    #[tokio::test]
    async fn graphql_request_answers_a_pipeline_error_with_a_500() {
        let (pipeline, mut handle) = tower_test::mock::pair::<router::Request, router::Response>();
        let driver = tokio::spawn(async move {
            let (_, respond) = handle.next_request().await.unwrap();
            respond.send_error("pipeline failed");
        });
        let request = Request::builder()
            .method(Method::POST)
            .body(axum::body::Body::empty())
            .unwrap();

        let service = ServiceBuilder::new()
            .layer(HttpToRouterRequestLayer::new(CancellationOptions {
                early_cancel: true,
                log_on_broken_pipe: false,
            }))
            .service(pipeline);
        let response = service.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = router::body::into_bytes(response.into_body())
            .await
            .unwrap();
        let body: graphql::Response = serde_json::from_slice(&body).unwrap();
        assert_eq!(body.errors[0].extensions["code"], "INTERNAL_SERVER_ERROR");
        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn set_content_length_uses_the_exact_body_size() {
        let (inner, mut handle) =
            tower_test::mock::pair::<Request<router::Body>, http::Response<router::Body>>();
        let driver = tokio::spawn(async move {
            let (_, respond) = handle.next_request().await.unwrap();
            respond.send_response(http::Response::new(router::body::from_bytes(
                r#"{"data":{"__typename":"Query"}}"#,
            )));
        });

        let service = ServiceBuilder::new()
            .layer(set_content_length())
            .service(inner);
        let response = service
            .oneshot(Request::new(router::body::empty()))
            .await
            .unwrap();

        let content_length = response.headers().get(CONTENT_LENGTH).cloned();
        let body = router::body::into_bytes(response.into_body())
            .await
            .unwrap();
        assert_eq!(content_length, Some(HeaderValue::from(body.len())));
        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn set_content_length_keeps_an_existing_header() {
        let (inner, mut handle) =
            tower_test::mock::pair::<Request<router::Body>, http::Response<router::Body>>();
        let driver = tokio::spawn(async move {
            let (_, respond) = handle.next_request().await.unwrap();
            respond.send_response(
                http::Response::builder()
                    .header(CONTENT_LENGTH, "7")
                    .body(router::body::from_bytes(
                        r#"{"data":{"__typename":"Query"}}"#,
                    ))
                    .unwrap(),
            );
        });

        let service = ServiceBuilder::new()
            .layer(set_content_length())
            .service(inner);
        let response = service
            .oneshot(Request::new(router::body::empty()))
            .await
            .unwrap();

        assert_eq!(response.headers()[CONTENT_LENGTH], "7");
        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn set_content_length_leaves_a_body_of_unknown_size_alone() {
        let (inner, mut handle) =
            tower_test::mock::pair::<Request<router::Body>, http::Response<router::Body>>();
        let driver = tokio::spawn(async move {
            let (_, respond) = handle.next_request().await.unwrap();
            let stream = futures::stream::iter([Ok::<_, BoxError>(bytes::Bytes::from(
                r#"{"data":{"__typename":"Query"}}"#,
            ))]);
            respond.send_response(http::Response::new(router::body::from_result_stream(
                stream,
            )));
        });

        let service = ServiceBuilder::new()
            .layer(set_content_length())
            .service(inner);
        let response = service
            .oneshot(Request::new(router::body::empty()))
            .await
            .unwrap();

        assert!(!response.headers().contains_key(CONTENT_LENGTH));
        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test]
    async fn strip_head_body_empties_only_head_responses() {
        for (method, expected_body) in [
            (Method::HEAD, ""),
            (Method::GET, r#"{"data":{"__typename":"Query"}}"#),
        ] {
            let (inner, mut handle) =
                tower_test::mock::pair::<Request<axum::body::Body>, Response>();
            let driver = tokio::spawn(async move {
                let (_, respond) = handle.next_request().await.unwrap();
                respond.send_response(
                    http::Response::builder()
                        .header(CONTENT_LENGTH, "31")
                        .body(axum::body::Body::from(r#"{"data":{"__typename":"Query"}}"#))
                        .unwrap(),
                );
            });
            let request = Request::builder()
                .method(method)
                .body(axum::body::Body::empty())
                .unwrap();

            let service = ServiceBuilder::new()
                .layer(StripHeadBodyLayer)
                .service(inner);
            let response = service.oneshot(request).await.unwrap();

            assert_eq!(response.headers()[CONTENT_LENGTH], "31");
            assert_eq!(
                router::body::into_bytes(response.into_body())
                    .await
                    .unwrap(),
                expected_body
            );
            crate::plugin::test::await_mock_driver(driver).await;
        }
    }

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
