//! A rate limit that can be cloned, so a pool can hold copies of the stack above it.
//!
//! Each clone starts a new limiter with the full capacity, so N copies admit N times the
//! configured rate. That is only acceptable while no rate limit is configured in practice.

use std::task::Context;
use std::task::Poll;

use tower::Layer;
use tower::Service;
use tower::limit::RateLimit;
use tower::limit::RateLimitLayer;

/// Builds a [`ClonedRateLimit`] over the service beneath it.
#[derive(Clone)]
pub(crate) struct ClonedRateLimitLayer(pub(crate) RateLimitLayer);

impl<S: Clone> Layer<S> for ClonedRateLimitLayer {
    type Service = ClonedRateLimit<S>;

    fn layer(&self, service: S) -> Self::Service {
        ClonedRateLimit {
            limiter: self.0.layer(service.clone()),
            layer: self.0.clone(),
            unlimited: service,
        }
    }
}

/// A [`RateLimit`] whose clone gets its own, fresh limiter.
pub(crate) struct ClonedRateLimit<S> {
    limiter: RateLimit<S>,
    layer: RateLimitLayer,
    /// An unpolled copy of the service beneath, which each clone wraps in its own limiter.
    unlimited: S,
}

impl<S: Clone> Clone for ClonedRateLimit<S> {
    fn clone(&self) -> Self {
        Self {
            limiter: self.layer.layer(self.unlimited.clone()),
            layer: self.layer.clone(),
            unlimited: self.unlimited.clone(),
        }
    }
}

impl<S, Request> Service<Request> for ClonedRateLimit<S>
where
    S: Service<Request>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.limiter.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        self.limiter.call(request)
    }
}
