//! A layer enforcing configured subgraph response size limits on the HTTP client service.

use std::sync::Arc;

use futures::future::BoxFuture;
use http_body_util::BodyExt as _;
use http_body_util::LengthLimitError;
use http_body_util::Limited;
use tower::BoxError;
use tower::Layer;
use tower::Service;

use crate::services::http::HttpRequest;
use crate::services::http::HttpResponse;
use crate::services::router::body::RouterBody;

/// Extension type placed on the request context to signal the subgraph response size limit.
#[derive(Clone, Copy, Debug, Ord, PartialOrd, PartialEq, Eq)]
pub(crate) struct SubgraphResponseSizeLimit(pub usize);

/// Error type returned by the response size limiting Body type when more than the maximum amount of
/// bytes have been read.
#[derive(Debug, thiserror::Error)]
#[error("subgraph response body exceeded limit of {limit} bytes")]
pub(crate) struct ResponseSizeLimitError {
    limit: usize,
}

/// Limit the response body size.
///
/// Replaces the response body with a type that errors with a [`ResponseSizeLimitError`] once more
/// bytes than the limit have been read.
///
/// # Context
/// Reads:
/// - [`SubgraphResponseSizeLimit`]
///
/// # Metrics
/// Emits `apollo.router.limits.subgraph_response_size.exceeded` when the limit is hit.
#[derive(Clone)]
pub(crate) struct ResponseSizeLimitLayer {
    subgraph_name: Arc<str>,
}

impl ResponseSizeLimitLayer {
    pub(crate) fn new(subgraph_name: impl Into<Arc<str>>) -> Self {
        Self {
            subgraph_name: subgraph_name.into(),
        }
    }
}

impl<S> Layer<S> for ResponseSizeLimitLayer {
    type Service = ResponseSizeLimitService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        ResponseSizeLimitService {
            inner,
            subgraph_name: self.subgraph_name.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ResponseSizeLimitService<S> {
    inner: S,
    subgraph_name: Arc<str>,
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
        // XXX(@goto-bus-stop): The SubgraphResponseSizeLimit is stashed in context by the limits
        // plugin. I think we could just do it inline here, but future readers can see what they
        // think about that...
        let limit = req
            .context
            .extensions()
            .with_lock(|e| e.get::<SubgraphResponseSizeLimit>().copied());
        let fut = self.inner.call(req);
        let subgraph_name = self.subgraph_name.clone();

        Box::pin(async move {
            let mut response = fut.await?;
            if let Some(SubgraphResponseSizeLimit(limit)) = limit {
                let (parts, body) = response.http_response.into_parts();
                let limited = Limited::new(body, limit).map_err(move |err| {
                    if err.downcast_ref::<LengthLimitError>().is_some() {
                        u64_counter!(
                            "apollo.router.limits.subgraph_response_size.exceeded",
                            "Number of subgraph responses aborted because they exceeded the configured response size limit",
                            1,
                            subgraph.name = subgraph_name.to_string()
                        );
                        // Return our own type instead of the upstream LengthLimitError, to report a
                        // custom error message.
                        axum::Error::new(ResponseSizeLimitError { limit })
                    } else {
                        axum::Error::new(err)
                    }
                });
                response.http_response =
                    http::Response::from_parts(parts, RouterBody::new(limited));
            }
            Ok(response)
        })
    }
}

#[cfg(test)]
mod tests;
