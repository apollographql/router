use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use axum::body::Body;
use axum::response::IntoResponse;
use axum::response::Response;
use http::Request;
use http::StatusCode;
use once_cell::sync::Lazy;
use pin_project_lite::pin_project;
use regex::Regex;
use tower::Layer;
use tower::Service;
use tower::ServiceExt;
use tower::util::Oneshot;

use super::endpoint::EndpointService;
use crate::router::ApolloRouterError;

static BARE_WILDCARD_PATH_REGEX: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"^/\{\*[^/]+\}$").expect("this regex to check wildcard paths is valid")
});

#[derive(Clone)]
enum Route {
    Inner,
    Endpoint(EndpointService),
}

/// Sends each request whose path matches the given path to the inner service, each request on a
/// plugin endpoint's path to that endpoint, and answers every other request with an empty 404.
///
/// Where an endpoint's path and the inner service's path both match, the more specific one wins,
/// so `/health` reaches its endpoint even when the inner service's path is `/{*rest}`.
///
/// The inner service only needs to be `Clone`; it does not have to be `Sync`.
#[derive(Clone)]
pub(super) struct RoutingLayer {
    routes: Arc<matchit::Router<Route>>,
}

impl RoutingLayer {
    /// Routes `path` to the inner service, and each endpoint's path pattern to its service.
    ///
    /// `path` must already be in matchit's syntax, as `Supergraph::sanitized_path` returns it.
    ///
    /// Fails when two of the paths cannot be told apart, such as two parameters in the same
    /// position, or an endpoint registered at `path`.
    pub(super) fn new(
        path: &str,
        endpoints: impl IntoIterator<Item = (String, EndpointService)>,
    ) -> Result<Self, ApolloRouterError> {
        let mut routes = matchit::Router::new();
        let mut insert = |path: String, route: Route| {
            routes.insert(&path, route).map_err(|error| {
                ApolloRouterError::ServiceCreationError(
                    format!("cannot serve '{path}' on supergraph.listen alongside the other paths there: {error}").into(),
                )
            })
        };

        insert(path.to_string(), Route::Inner)?;
        // `/{*rest}` matches any path except `/` itself.
        if BARE_WILDCARD_PATH_REGEX.is_match(path) {
            insert("/".to_string(), Route::Inner)?;
        }
        for (path, endpoint) in endpoints {
            insert(path, Route::Endpoint(endpoint))?;
        }

        Ok(Self {
            routes: Arc::new(routes),
        })
    }
}

impl<S> Layer<S> for RoutingLayer {
    type Service = Routing<S>;

    fn layer(&self, inner: S) -> Self::Service {
        Routing {
            routes: self.routes.clone(),
            inner,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Routing<S> {
    routes: Arc<matchit::Router<Route>>,
    inner: S,
}

impl<S> Service<Request<Body>> for Routing<S>
where
    S: Service<Request<Body>, Response = Response, Error = Infallible> + Clone,
{
    type Response = Response;
    type Error = Infallible;
    type Future = RoutingFuture<S>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Each request calls its own clone of the service it is routed to, and waits for that
        // clone to be ready.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request<Body>) -> Self::Future {
        match self
            .routes
            .at(request.uri().path())
            .map(|matched| matched.value)
        {
            Ok(Route::Inner) => RoutingFuture::Inner {
                future: self.inner.clone().oneshot(request),
            },
            Ok(Route::Endpoint(endpoint)) => RoutingFuture::Endpoint {
                future: endpoint.clone().oneshot(request),
            },
            Err(matchit::MatchError::NotFound) => RoutingFuture::NotFound,
        }
    }
}

pin_project! {
    #[project = RoutingFutureProj]
    pub(crate) enum RoutingFuture<S: Service<Request<Body>>> {
        Inner { #[pin] future: Oneshot<S, Request<Body>> },
        Endpoint { #[pin] future: Oneshot<EndpointService, Request<Body>> },
        NotFound,
    }
}

impl<S> Future for RoutingFuture<S>
where
    S: Service<Request<Body>, Response = Response, Error = Infallible>,
{
    type Output = Result<Response, Infallible>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            RoutingFutureProj::Inner { future } => future.poll(cx),
            RoutingFutureProj::Endpoint { future } => future.poll(cx),
            RoutingFutureProj::NotFound => Poll::Ready(Ok(StatusCode::NOT_FOUND.into_response())),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use tower::ServiceBuilder;

    use super::*;
    use crate::axum_factory::Endpoint;
    use crate::configuration::Supergraph;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Branch {
        Inner,
        Health,
        Diagnostics,
        NotFound,
    }

    #[rstest]
    #[case::root("/", "/", Branch::Inner)]
    #[case::exact("/graphql", "/graphql", Branch::Inner)]
    #[case::other_path("/graphql", "/other", Branch::NotFound)]
    #[case::endpoint("/graphql", "/health", Branch::Health)]
    #[case::configured_with_trailing_slash("/graphql/", "/graphql", Branch::Inner)]
    #[case::parameter("/{param}/graphql", "/abc/graphql", Branch::Inner)]
    #[case::wildcard("/abc/{*rest}", "/abc/def/ghi", Branch::Inner)]
    #[case::wildcard_without_a_tail("/abc/{*rest}", "/abc", Branch::NotFound)]
    #[case::bare_wildcard_at_the_root("/{*rest}", "/", Branch::Inner)]
    #[case::bare_wildcard("/{*rest}", "/anything", Branch::Inner)]
    #[case::legacy_suffix_wildcard("/g*", "/graphql", Branch::Inner)]
    #[case::axum_07_wildcard("/graphql/*", "/graphql/foo", Branch::NotFound)]
    #[case::endpoint_under_a_bare_wildcard("/{*rest}", "/health", Branch::Health)]
    #[case::nested_endpoint_under_a_bare_wildcard(
        "/{*rest}",
        "/diagnostics/memory",
        Branch::Diagnostics
    )]
    #[tokio::test]
    async fn it_routes_by_path(
        #[case] supergraph_path: &str,
        #[case] request_path: &str,
        #[case] expected: Branch,
    ) {
        let path = Supergraph::fake_builder()
            .path(supergraph_path)
            .build()
            .sanitized_path();
        let (inner, inner_handle) = tower_test::mock::pair::<Request<Body>, Response>();
        let (health, health_handle) = tower_test::mock::pair::<Request<Body>, Response>();
        let (diagnostics, diagnostics_handle) = tower_test::mock::pair::<Request<Body>, Response>();
        let diagnostics =
            EndpointService::new(diagnostics.map_err(|error| -> Infallible { panic!("{error}") }));
        let mut endpoints = vec![(
            "/health".to_string(),
            EndpointService::new(health.map_err(|error| -> Infallible { panic!("{error}") })),
        )];
        endpoints.extend(
            Endpoint::from_router("/diagnostics".to_string(), axum::Router::new())
                .paths()
                .into_iter()
                .map(|path| (path, diagnostics.clone())),
        );
        let routing = RoutingLayer::new(&path, endpoints).expect("the paths can be routed");
        let service = ServiceBuilder::new()
            .layer(routing)
            .service(inner.map_err(|error| -> Infallible { panic!("{error}") }));
        let (mut expected_handles, other_handles): (Vec<_>, Vec<_>) = [
            (Branch::Inner, inner_handle),
            (Branch::Health, health_handle),
            (Branch::Diagnostics, diagnostics_handle),
        ]
        .into_iter()
        .partition(|(branch, _)| *branch == expected);

        let response = tokio::spawn(
            service.oneshot(
                Request::builder()
                    .uri(request_path)
                    .body(Body::empty())
                    .unwrap(),
            ),
        );

        match expected_handles.pop() {
            Some((_, mut handle)) => {
                let (request, respond) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), handle.next_request())
                        .await
                        .expect("timed out waiting for the expected branch")
                        .expect("the expected branch receives the request");
                respond.send_response(Response::new(Body::empty()));
                assert_eq!(request.uri().path(), request_path);
                assert_eq!(response.await.unwrap().unwrap().status(), StatusCode::OK);
            }
            None => {
                assert_eq!(
                    response.await.unwrap().unwrap().status(),
                    StatusCode::NOT_FOUND
                );
            }
        }
        for (_, handle) in other_handles {
            crate::plugin::test::assert_no_mock_calls(handle).await;
        }
    }

    #[test]
    fn it_rejects_paths_it_cannot_tell_apart() {
        let (endpoint, _) = tower_test::mock::pair::<Request<Body>, Response>();

        let result = RoutingLayer::new(
            "/{param}",
            [(
                "/{other}".to_string(),
                EndpointService::new(endpoint.map_err(|error| -> Infallible { panic!("{error}") })),
            )],
        );

        assert!(matches!(
            result,
            Err(ApolloRouterError::ServiceCreationError(_))
        ));
    }
}
