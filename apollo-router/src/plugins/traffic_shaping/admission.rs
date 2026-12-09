//! Router admission and the shared per-target rate limiter.
//!
//! When the router has a concurrency or rate limit, admission runs before the request waits for
//! the pipeline to become ready, so a request over either limit is answered at once instead of
//! queueing:
//!
//! 1. Concurrency: the request takes a permit first, so a request refused here uses no quota.
//! 2. Rate: the quota is checked when the request is called.
//! 3. Readiness: only an admitted request waits for the pipeline, within the router timeout.
//!
//! The permit covers only the initial response. It is released when that response is ready or
//! the call fails, times out or is dropped, so a streaming body never holds it. With neither
//! limit, readiness is left to the pipeline.
//!
//! The rate limiter reports a quota refusal as `Overloaded`, the error load shedding returns, so
//! the Router and the outbound error responses answer both with one check. The Router also turns
//! a call that fails with `Elapsed` into a `504` and returns readiness errors unchanged.
//!
//! Outbound stages place, from the outside in, a buffer, the error responses, load shedding and
//! the rate limit. The buffer polls downstream readiness unconstrained, so Tokio's cooperative
//! scheduling is not mistaken for overload. The error responses sit above the two layers that
//! refuse requests.

use std::collections::HashMap;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use apollo_federation::connectors::runtime::errors::Error;
use apollo_qos::rate_limit::RateLimitConfig;
use apollo_qos::rate_limit::RateLimitKey;
use apollo_qos::rate_limit::RateLimitLayer;
use futures::future::BoxFuture;
use http::StatusCode;
use parking_lot::Mutex;
use tokio::sync::Semaphore;
use tower::BoxError;
use tower::Layer;
use tower::Service;
use tower::ServiceBuilder;
use tower::ServiceExt as _;
use tower::load_shed::error::Overloaded;
use tower::timeout::TimeoutLayer;
use tower::timeout::error::Elapsed;
use tower::util::BoxCloneService;
use tower::util::BoxCloneServiceLayer;
use tower::util::BoxService;
use tower::util::Either;
use tower::util::option_layer;

use super::DEFAULT_TIMEOUT;
use super::RateLimitConf;
use super::RateLimitConfigError;
use super::RouterShaping;
use super::concurrency_limit_error;
use super::gateway_timeout_error;
use super::rate_limit_error;
use crate::layers::OptionLayer;
use crate::layers::ServiceBuilderExt as _;
use crate::services::RouterResponse;
use crate::services::SubgraphResponse;
use crate::services::connector::request_service;
use crate::services::router;
use crate::services::subgraph;

pub(crate) type GlobalRateLimitLayer<Req, Res> =
    BoxCloneServiceLayer<BoxCloneService<Req, Res, BoxError>, Req, Res, BoxError>;

fn rate_limit_layer<Req: 'static, Res: 'static>(
    name: &str,
    config: RateLimitConfig,
) -> GlobalRateLimitLayer<Req, Res> {
    let key = RateLimitKey::from("global");
    BoxCloneServiceLayer::new(
        ServiceBuilder::new()
            // The infallible key and nested call result leave only quota refusals in the outer
            // error. map_result leaves poll_ready errors alone.
            .map_result(|result: Result<_, BoxError>| match result {
                Ok(response) => response,
                Err(_) => Err(Overloaded::new().into()),
            })
            .layer(RateLimitLayer::with_key(name, config, move |_: &Req| {
                key.clone()
            }))
            .map_result(Ok::<_, BoxError>)
            .into_inner(),
    )
}

/// Caches one layer per target and initializes its metric after pipeline telemetry activates.
pub(super) struct TargetRateLimits<Req, Res> {
    all: Option<RateLimitConfig>,
    named: HashMap<String, RateLimitConfig>,
    layers: Mutex<HashMap<String, GlobalRateLimitLayer<Req, Res>>>,
}

impl<Req: 'static, Res: 'static> TargetRateLimits<Req, Res> {
    pub(super) fn new<'a>(
        all: Option<&RateLimitConf>,
        named: impl Iterator<Item = (&'a String, Option<&'a RateLimitConf>)>,
    ) -> Result<Self, RateLimitConfigError> {
        let all = all.map(RateLimitConf::qos_config).transpose()?;
        let named = named
            .filter_map(|(name, config)| config.map(|config| (name, config)))
            .map(|(name, config)| Ok((name.clone(), config.qos_config()?)))
            .collect::<Result<_, RateLimitConfigError>>()?;
        Ok(Self {
            all,
            named,
            layers: Mutex::new(HashMap::new()),
        })
    }

    pub(super) fn layer(
        &self,
        stage: &str,
        name: &str,
    ) -> OptionLayer<GlobalRateLimitLayer<Req, Res>> {
        option_layer(self.named.get(name).or(self.all.as_ref()).map(|config| {
            self.layers
                .lock()
                .entry(name.to_owned())
                .or_insert_with(|| rate_limit_layer(&format!("{stage}:{name}"), config.clone()))
                .clone()
        }))
    }
}

pub(super) fn router_service(
    config: Option<&RouterShaping>,
    rate: Option<&RateLimitConfig>,
    service: router::BoxCloneService,
) -> router::BoxCloneService {
    let timeout = config
        .and_then(|config| config.timeout.as_deref().copied())
        .unwrap_or(DEFAULT_TIMEOUT);
    let permits = config
        .and_then(|config| config.concurrency_limit)
        .map(|limit| Arc::new(Semaphore::new(limit)));
    let rate = rate.map(|config| rate_limit_layer("router", config.clone()));
    let service = if permits.is_some() || rate.is_some() {
        let service = tower::service_fn(move |request| {
            let mut service = service.clone();
            async move {
                // Only call errors are eligible for the Router's timeout and overload responses.
                match service.ready().await {
                    Ok(service) => service.call(request).await.map(Ok),
                    Err(error) => Ok(Err(error)),
                }
            }
        })
        .boxed_clone();
        Either::Left(ServiceBuilder::new().option_layer(rate).service(service))
    } else {
        Either::Right(service.map_response(Ok))
    };
    RouterAdmission {
        inner: TimeoutLayer::new(timeout).layer(service),
        permits,
    }
    .boxed_clone()
}

#[derive(Clone)]
struct RouterAdmission<S> {
    inner: S,
    permits: Option<Arc<Semaphore>>,
}

impl<S> Service<router::Request> for RouterAdmission<S>
where
    S: Service<router::Request, Response = router::ServiceResult, Error = BoxError>,
    S::Future: Send + 'static,
{
    type Response = RouterResponse;
    type Error = BoxError;
    type Future = BoxFuture<'static, router::ServiceResult>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: router::Request) -> Self::Future {
        let context = request.context.clone();
        let admitted = self
            .permits
            .as_ref()
            .map(|permits| permits.clone().try_acquire_owned())
            .transpose()
            .map(|permit| (permit, self.inner.call(request)));
        Box::pin(async move {
            let (status, error) = match admitted {
                Err(_) => (StatusCode::SERVICE_UNAVAILABLE, concurrency_limit_error()),
                Ok((_permit, future)) => match future.await {
                    Ok(response) => return response,
                    Err(err) if err.is::<Overloaded>() => {
                        (StatusCode::SERVICE_UNAVAILABLE, rate_limit_error())
                    }
                    Err(err) if err.is::<Elapsed>() => {
                        (StatusCode::GATEWAY_TIMEOUT, gateway_timeout_error())
                    }
                    Err(err) => return Err(err),
                },
            };
            RouterResponse::error_builder()
                .status_code(status)
                .error(error)
                .context(context)
                .build()
        })
    }
}

/// Layer type for [`TrafficShaping::subgraph_error_response_layer`](super::TrafficShaping::subgraph_error_response_layer).
pub(crate) struct SubgraphErrorResponseLayer;

impl<S> Layer<S> for SubgraphErrorResponseLayer
where
    S: Service<subgraph::Request, Response = subgraph::Response, Error = BoxError> + Send + 'static,
    S::Future: Send + 'static,
{
    type Service = BoxService<subgraph::Request, subgraph::Response, BoxError>;

    fn layer(&self, inner: S) -> Self::Service {
        ServiceBuilder::new()
            .map_future_with_request_data(
                |req: &subgraph::Request| (req.context.clone(), req.subgraph_name.clone()),
                |(ctx, subgraph_name), future| async {
                    let response: Result<SubgraphResponse, BoxError> = future.await;
                    match response {
                        Err(err) if err.is::<Overloaded>() => Ok(SubgraphResponse::error_builder()
                            .status_code(StatusCode::SERVICE_UNAVAILABLE)
                            .subgraph_name(subgraph_name)
                            .error(rate_limit_error())
                            .context(ctx)
                            .build()),
                        _ => response,
                    }
                },
            )
            .service(inner)
            .boxed()
    }
}

/// Layer type for [`TrafficShaping::connector_source_error_response_layer`](super::TrafficShaping::connector_source_error_response_layer).
pub(crate) struct ConnectorSourceErrorResponseLayer;

impl<S> Layer<S> for ConnectorSourceErrorResponseLayer
where
    S: Service<request_service::Request, Response = request_service::Response, Error = BoxError>
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Service = BoxService<request_service::Request, request_service::Response, BoxError>;

    fn layer(&self, inner: S) -> Self::Service {
        ServiceBuilder::new()
            .map_future_with_request_data(
                |req: &request_service::Request| {
                    (
                        req.context.clone(),
                        req.key.clone(),
                        req.connector.id.subgraph_name.to_string(),
                    )
                },
                |(context, response_key, subgraph_name), future| async {
                    let response: Result<request_service::Response, BoxError> = future.await;
                    match response {
                        Err(err) if err.is::<Overloaded>() => {
                            Ok(request_service::Response::error_new(
                                context,
                                subgraph_name,
                                Error::RateLimited,
                                "Your request has been rate limited",
                                response_key,
                            ))
                        }
                        _ => response,
                    }
                },
            )
            .service(inner)
            .boxed()
    }
}

#[cfg(test)]
pub(crate) async fn assert_gradual_refill(
    mut admit: impl AsyncFnMut() -> Result<bool, BoxError>,
) -> Result<(), BoxError> {
    use std::time::Duration;

    use tokio::time::Instant;
    use tokio::time::timeout_at;

    // The tested quota is two calls per four seconds. QoS uses a real monotonic clock.
    let start = Instant::now();
    let initial_deadline = start + Duration::from_secs(1);
    timeout_at(initial_deadline, async {
        assert!(admit().await?, "first burst slot");
        assert!(admit().await?, "second burst slot");
        assert!(!admit().await?, "initial burst exhausted");
        Ok::<_, BoxError>(())
    })
    .await??;
    assert!(Instant::now() < initial_deadline);

    let mut retry =
        tokio::time::interval_at(start + Duration::from_secs(2), Duration::from_millis(20));
    let deadline = start + Duration::from_secs(4);
    timeout_at(deadline, async {
        loop {
            retry.tick().await;
            if admit().await? {
                break;
            }
        }
        assert!(!admit().await?, "only one slot refilled");
        Ok::<_, BoxError>(())
    })
    .await??;
    assert!(
        Instant::now() < deadline,
        "sample passed the configured interval"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::time::Duration;

    use apollo_federation::connectors::runtime::errors::Error;
    use apollo_qos::rate_limit::RateLimitConfig;
    use http::StatusCode;
    use tower::BoxError;
    use tower::Layer;
    use tower::Service;
    use tower::ServiceBuilder;
    use tower::ServiceExt;
    use tower::load_shed::LoadShedLayer;
    use tower::load_shed::error::Overloaded;
    use tower::timeout::error::Elapsed;

    use super::ConnectorSourceErrorResponseLayer;
    use super::SubgraphErrorResponseLayer;
    use super::rate_limit_layer;
    use crate::services::SubgraphRequest;
    use crate::services::SubgraphResponse;
    use crate::services::connector::request_service;
    use crate::services::connector::request_service::TransportOutcome;

    /// The response the error-response layer gives when the service beneath it fails with `error`.
    async fn respond_to(error: BoxError) -> Result<SubgraphResponse, BoxError> {
        let mut error = Some(error);
        let failing = tower::service_fn(move |_: SubgraphRequest| {
            let error = error.take().expect("called once");
            async move { Err::<SubgraphResponse, _>(error) }
        });
        SubgraphErrorResponseLayer
            .layer(failing)
            .oneshot(
                SubgraphRequest::fake_builder()
                    .subgraph_name("products")
                    .build(),
            )
            .await
    }

    fn error_code(response: &SubgraphResponse) -> Option<String> {
        response.response.body().errors.first()?.extension_code()
    }

    #[tokio::test]
    async fn overload_becomes_rate_limited() {
        let response = respond_to(Overloaded::new().into()).await.unwrap();
        assert_eq!(response.response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            error_code(&response).as_deref(),
            Some("REQUEST_RATE_LIMITED")
        );
    }

    #[tokio::test]
    async fn readiness_overload_does_not_consume_quota() -> Result<(), BoxError> {
        let (mock, mut handle) = tower_test::mock::pair();
        let mut service = ServiceBuilder::new()
            .layer(SubgraphErrorResponseLayer)
            .layer(LoadShedLayer::new())
            .layer(rate_limit_layer(
                "subgraph:products",
                RateLimitConfig {
                    limit: NonZeroU32::MIN,
                    period: Duration::from_secs(60).into(),
                },
            ))
            .service(mock.boxed_clone());
        let request = || {
            SubgraphRequest::fake_builder()
                .subgraph_name("products")
                .build()
        };
        handle.allow(0);
        let refused = service.ready().await?.call(request()).await?;
        assert_eq!(
            error_code(&refused).as_deref(),
            Some("REQUEST_RATE_LIMITED")
        );
        assert!(handle.poll_request().is_pending());

        handle.allow(1);
        let admitted = service.ready().await?.call(request());
        let (_, reply) = tokio::time::timeout(Duration::from_secs(2), handle.next_request())
            .await?
            .ok_or("missing admitted request")?;
        reply.send_response(SubgraphResponse::fake_builder().build());
        assert_eq!(admitted.await?.response.status(), StatusCode::OK);

        handle.allow(1);
        let exhausted = service.ready().await?.call(request()).await?;
        assert_eq!(
            error_code(&exhausted).as_deref(),
            Some("REQUEST_RATE_LIMITED")
        );
        assert!(handle.poll_request().is_pending());
        Ok(())
    }

    #[tokio::test]
    async fn other_errors_pass_through() {
        let error = respond_to("connection refused".into()).await.unwrap_err();
        assert_eq!(error.to_string(), "connection refused");
        // The subgraph timeout answers its own errors.
        let error = respond_to(Elapsed::new().into()).await.unwrap_err();
        assert!(error.is::<Elapsed>());
    }

    /// The response the connector source error-response layer gives when the service beneath it
    /// fails with `error`.
    async fn source_responds_to(error: BoxError) -> Result<request_service::Response, BoxError> {
        let mut error = Some(error);
        let failing = tower::service_fn(move |_: request_service::Request| {
            let error = error.take().expect("called once");
            async move { Err::<request_service::Response, _>(error) }
        });
        ConnectorSourceErrorResponseLayer
            .layer(failing)
            .oneshot(request_service::Request::test_new())
            .await
    }

    #[tokio::test]
    async fn source_overload_becomes_rate_limited() {
        let response = source_responds_to(Overloaded::new().into()).await.unwrap();
        assert!(matches!(
            response.transport_outcome,
            TransportOutcome::Error(Error::RateLimited)
        ));
    }

    #[tokio::test]
    async fn other_source_errors_pass_through() {
        let error = source_responds_to("connection refused".into())
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "connection refused");
        // The connector source timeout answers its own errors.
        let error = source_responds_to(Elapsed::new().into()).await.unwrap_err();
        assert!(error.is::<Elapsed>());
    }
}
