//! Tower layers wrapping old non-tower layer-like things into real tower layers.
//!
//! Long-term, we should move the actual implementation code into a service structure, but that is
//! more work especially to translate the tests.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use tower::BoxError;
use tower::Service;

use crate::services::SupergraphRequest;
use crate::services::SupergraphResponse;
use crate::services::layers::apq::APQExpander;
use crate::services::layers::apq::ApqStep;

pub(crate) struct APQCachingLayer {
    wrapped: Arc<APQExpander>,
}

impl APQCachingLayer {
    pub(crate) fn new(wrapped: Arc<APQExpander>) -> Self {
        Self { wrapped }
    }
}

impl<S> tower::Layer<S> for APQCachingLayer {
    type Service = APQCachingService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        APQCachingService {
            inner,
            wrapped: self.wrapped.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct APQCachingService<S> {
    inner: S,
    wrapped: Arc<APQExpander>,
}

impl<S> Service<SupergraphRequest> for APQCachingService<S>
where
    S: Service<SupergraphRequest, Response = SupergraphResponse, Error = BoxError>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = SupergraphResponse;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: SupergraphRequest) -> Self::Future {
        match self.wrapped.supergraph_request(req) {
            ApqStep::Ready(Ok(req)) => self.inner.call(req).boxed(),
            ApqStep::Ready(Err(res)) => std::future::ready(Ok(res)).boxed(),
            ApqStep::Lookup(lookup) => {
                // The cache read happens inside the future, so the future needs its own service.
                let inner = self.inner.clone();
                let mut inner = std::mem::replace(&mut self.inner, inner);
                async move {
                    match lookup.resolve().await {
                        Ok(req) => inner.call(req).await,
                        Err(res) => Ok(res),
                    }
                }
                .boxed()
            }
            ApqStep::Register(req, registration) => {
                let response = self.inner.call(req);
                async move {
                    let response = response.await?;
                    registration.complete(&response);
                    Ok(response)
                }
                .boxed()
            }
        }
    }
}
