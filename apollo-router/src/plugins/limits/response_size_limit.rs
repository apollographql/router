//! A layer enforcing configured subgraph and connector source response size limits on the HTTP
//! client service.

use futures::future::BoxFuture;
use http_body_util::BodyExt as _;
use http_body_util::LengthLimitError;
use http_body_util::Limited;
use tower::BoxError;
use tower::Layer;
use tower::Service;

use crate::pipeline::HttpClientTarget;
use crate::services::http::HttpRequest;
use crate::services::http::HttpResponse;
use crate::services::router::body::RouterBody;

/// Error type returned by the response size limiting Body type when more than the maximum amount of
/// bytes have been read.
#[derive(Debug, thiserror::Error)]
#[error("{kind} response body exceeded limit of {limit} bytes")]
pub(crate) struct ResponseSizeLimitError {
    kind: &'static str,
    limit: usize,
}

impl ResponseSizeLimitError {
    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// Finds this error anywhere in `error`'s source chain.
    pub(crate) fn find<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a Self> {
        std::iter::successors(Some(error), |error| error.source())
            .find_map(|error| error.downcast_ref::<Self>())
    }
}

impl HttpClientTarget {
    /// Counts a response cut off at `limit`, and returns the error that reports it.
    fn exceeded(&self, limit: usize) -> ResponseSizeLimitError {
        match self {
            Self::Subgraph(name) => {
                u64_counter!(
                    "apollo.router.limits.subgraph_response_size.exceeded",
                    "Number of subgraph responses aborted because they exceeded the configured response size limit",
                    1,
                    subgraph.name = name.to_string()
                );
                ResponseSizeLimitError {
                    kind: "subgraph",
                    limit,
                }
            }
            Self::ConnectorSource(source) => {
                u64_counter!(
                    "apollo.router.limits.connector_response_size.exceeded",
                    "Number of connector responses aborted because they exceeded the configured response size limit",
                    1,
                    "connector.source" = source.to_string()
                );
                ResponseSizeLimitError {
                    kind: "connector",
                    limit,
                }
            }
        }
    }
}

/// Limits the size of one subgraph's or connector source's response bodies.
///
/// Replaces the response body with a type that errors with a [`ResponseSizeLimitError`] once more
/// bytes than the limit have been read.
///
/// # Metrics
/// Emits `apollo.router.limits.subgraph_response_size.exceeded` or
/// `apollo.router.limits.connector_response_size.exceeded` when the limit is hit.
#[derive(Clone)]
pub(crate) struct ResponseSizeLimitLayer {
    target: HttpClientTarget,
    limit: usize,
}

impl ResponseSizeLimitLayer {
    pub(crate) fn new(target: HttpClientTarget, limit: usize) -> Self {
        Self { target, limit }
    }
}

impl<S> Layer<S> for ResponseSizeLimitLayer {
    type Service = ResponseSizeLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ResponseSizeLimitService {
            inner,
            target: self.target.clone(),
            limit: self.limit,
        }
    }
}

#[derive(Clone)]
pub(crate) struct ResponseSizeLimitService<S> {
    inner: S,
    target: HttpClientTarget,
    limit: usize,
}

impl<S> Service<HttpRequest> for ResponseSizeLimitService<S>
where
    S: Service<HttpRequest, Response = HttpResponse, Error = BoxError>,
    S::Future: Send + 'static,
{
    type Response = HttpResponse;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: HttpRequest) -> Self::Future {
        let fut = self.inner.call(req);
        let target = self.target.clone();
        let limit = self.limit;

        Box::pin(async move {
            let mut response = fut.await?;
            let (parts, body) = response.http_response.into_parts();
            let limited = Limited::new(body, limit).map_err(move |err| {
                if err.downcast_ref::<LengthLimitError>().is_some() {
                    axum::Error::new(target.exceeded(limit))
                } else {
                    axum::Error::new(err)
                }
            });
            response.http_response = http::Response::from_parts(parts, RouterBody::new(limited));
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests;
