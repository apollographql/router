//! Custom web endpoints that plugins register through [`Plugin::web_endpoints`](crate::plugin::Plugin::web_endpoints).

use std::convert::Infallible;

use axum::response::IntoResponse;
use axum::response::Response;
use http::StatusCode;
use tower::ServiceExt;
use tower::service_fn;
use tower::util::BoxCloneSyncService;

use crate::plugin::Handler;
use crate::services::router;

/// A plugin endpoint as a service. It is `Sync`, so one copy can serve every connection on a
/// listener.
pub(super) type EndpointService =
    BoxCloneSyncService<http::Request<axum::body::Body>, Response, Infallible>;

#[derive(Clone)]
/// A path and a handler to be exposed as a web_endpoint for plugins
pub struct Endpoint {
    pub(crate) path: String,
    // Plugins need to be Send + Sync
    // BoxCloneService isn't enough
    handler: EndpointHandler,
}

#[derive(Clone)]
enum EndpointHandler {
    /// Legacy handler wrapping a router service
    Service(Handler),
    /// Direct axum router (bypasses service conversion)
    Router(axum::Router),
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("path", &self.path)
            .finish()
    }
}

impl Endpoint {
    /// Creates an Endpoint given a path and a Boxed Service
    pub fn from_router_service(path: String, handler: router::BoxCloneService) -> Self {
        Self {
            path,
            handler: EndpointHandler::Service(Handler::new(handler)),
        }
    }

    /// Creates an Endpoint given a path and an axum Router
    ///
    /// This is the preferred method for plugins that use axum internally,
    /// as it avoids unnecessary service wrapping and path manipulation.
    ///
    /// The router will be automatically nested at the specified path, allowing
    /// it to handle all sub-routes. For example, a router registered at `/diagnostics`
    /// will handle `/diagnostics/`, `/diagnostics/memory/status`, etc.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use axum::{Router, routing::get};
    ///
    /// let router = Router::new()
    ///     .route("/", get(handle_dashboard))
    ///     .route("/status", get(handle_status));
    ///
    /// let endpoint = Endpoint::from_router("/diagnostics".to_string(), router);
    /// // This will handle:
    /// // - /diagnostics/
    /// // - /diagnostics/status
    /// ```
    pub(crate) fn from_router(path: String, router: axum::Router) -> Self {
        Self {
            path,
            handler: EndpointHandler::Router(router),
        }
    }

    /// The path patterns this endpoint answers on its listener. An axum router endpoint answers
    /// its path and every path below it.
    pub(super) fn paths(&self) -> Vec<String> {
        match self.handler {
            EndpointHandler::Router(_) => vec![
                self.path.clone(),
                format!("{}/{{*rest}}", self.path.trim_end_matches('/')),
            ],
            EndpointHandler::Service(_) => vec![self.path.clone()],
        }
    }

    pub(crate) fn into_router(self) -> axum::Router {
        match self.handler {
            // If we already have a router, just nest it at the path
            EndpointHandler::Router(router) => axum::Router::new().nest(&self.path, router),
            // Legacy service handling with path-based routing
            EndpointHandler::Service(_) => {
                axum::Router::new().route_service(&self.path.clone(), self.into_service())
            }
        }
    }

    /// The endpoint as a service that does not check the request path, except that an endpoint
    /// built from an axum router still routes below its own path.
    pub(super) fn into_service(self) -> EndpointService {
        match self.handler {
            EndpointHandler::Router(router) => {
                EndpointService::new(axum::Router::new().nest(&self.path, router))
            }
            EndpointHandler::Service(handler) => {
                EndpointService::new(service_fn(move |req: http::Request<axum::body::Body>| {
                    let endpoint = handler.clone();
                    async move {
                        Ok(endpoint
                            .oneshot(req.into())
                            .await
                            .map(|res| res.response)
                            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
                            .into_response())
                    }
                }))
            }
        }
    }
}
