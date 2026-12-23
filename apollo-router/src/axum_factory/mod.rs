//! axum factory is useful to create an [`AxumHttpServerFactory`] which implements [`crate::http_server_factory::HttpServerFactory`]
pub(crate) mod axum_http_server_factory;
pub(crate) mod compression;
pub(crate) mod connection_handle;
mod endpoint;
mod graphql_route;
mod listeners;
mod routing;
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod utils;

pub(crate) use axum_http_server_factory::AxumHttpServerFactory;
pub use endpoint::Endpoint;
pub(crate) use graphql_route::CanceledRequest;
pub(crate) use listeners::ListenAddrAndRouter;
pub(crate) use listeners::connection_service;
