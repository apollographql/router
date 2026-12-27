//! Axum http server factory. Axum provides routing capability on top of Hyper HTTP.
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Body;
use axum::response::IntoResponse;
use axum::response::Response;
use futures::channel::oneshot;
use futures::future::join_all;
use futures::prelude::*;
use itertools::Itertools;
use multimap::MultiMap;
#[cfg(unix)]
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tower::Layer;
use tower::ServiceBuilder;
use tower::util::BoxCloneService;
use tower_http::trace::TraceLayer;

use super::ListenAddrAndRouter;
use super::graphql_route::HttpToRouterRequestLayer;
use super::graphql_route::MethodCheckLayer;
use super::graphql_route::StripHeadBodyLayer;
use super::graphql_route::set_content_length;
use super::listeners::ListenersAndRouters;
use super::listeners::endpoint_service;
use super::listeners::ensure_endpoints_consistency;
use super::listeners::ensure_listenaddrs_consistency;
use super::listeners::extra_endpoints;
use super::routing::RoutingLayer;
use super::utils::ConnectionRouterService;
use super::utils::PropagatingMakeSpan;
use super::utils::connection_router_service;
use crate::axum_factory::Endpoint;
use crate::axum_factory::graphql_route::CancellationOptions;
use crate::axum_factory::listeners::get_extra_listeners;
use crate::axum_factory::listeners::serve_router_on_listen_addr;
use crate::configuration::Configuration;
use crate::configuration::ListenAddr;
use crate::http_server_factory::HttpServerFactory;
use crate::http_server_factory::HttpServerHandle;
use crate::http_server_factory::Listener;
use crate::metrics::FutureMetricsExt;
use crate::plugins::license_enforcement::layer::LicenseLayer;
use crate::router::ApolloRouterError;
use crate::router_factory::RouterFactory;
use crate::services::Plugins;
use crate::uplink::license_enforcement::LicenseState;

/// A basic http server using Axum.
/// Uses streaming as primary method of response.
#[derive(Debug, Default)]
pub(crate) struct AxumHttpServerFactory {}

impl AxumHttpServerFactory {
    pub(crate) fn new() -> Self {
        Self {}
    }
}

pub(crate) fn make_axum_router(
    configuration: &Configuration,
    pipeline: ConnectionRouterService,
    mut endpoints: MultiMap<ListenAddr, Endpoint>,
    plugins: &Plugins,
    license: Arc<LicenseState>,
) -> Result<ListenersAndRouters, ApolloRouterError> {
    ensure_listenaddrs_consistency(configuration, &endpoints)?;

    ensure_endpoints_consistency(configuration, &endpoints)?;

    let endpoints_on_main_listener = endpoints
        .remove(&configuration.supergraph.listen)
        .unwrap_or_default();
    let endpoints_on_main_listener = endpoints_on_main_listener.into_iter().flat_map(|endpoint| {
        let paths = endpoint.paths();
        let service = endpoint_service(endpoint, plugins);
        paths.into_iter().map(move |path| (path, service.clone()))
    });
    let main = ServiceBuilder::new()
        .layer(RoutingLayer::new(
            &configuration.supergraph.sanitized_path(),
            endpoints_on_main_listener,
        )?)
        .service(graphql_service(configuration, pipeline, license)?);

    Ok(ListenersAndRouters {
        main: ListenAddrAndRouter(configuration.supergraph.listen.clone(), main),
        extra: extra_endpoints(endpoints, plugins),
    })
}

impl HttpServerFactory for AxumHttpServerFactory {
    type Future = Pin<Box<dyn Future<Output = Result<HttpServerHandle, ApolloRouterError>> + Send>>;

    fn create<RF>(
        &self,
        service_factory: RF,
        configuration: Arc<Configuration>,
        mut main_listener: Option<Listener>,
        previous_listeners: Vec<(ListenAddr, Listener)>,
        extra_endpoints: MultiMap<ListenAddr, Endpoint>,
        license: Arc<LicenseState>,
        all_connections_stopped_sender: mpsc::Sender<()>,
    ) -> Self::Future
    where
        RF: RouterFactory,
    {
        Box::pin(async move {
            let pipeline_handle = service_factory.pipeline_handle();
            let all_routers = make_axum_router(
                &configuration,
                connection_router_service(service_factory.create()),
                extra_endpoints,
                &service_factory.plugins(),
                license,
            )?;

            // serve main router

            // if we received a TCP listener, reuse it, otherwise create a new one
            let main_listener = match all_routers.main.0.clone() {
                ListenAddr::SocketAddr(addr) => {
                    let tls_config = configuration
                        .tls
                        .supergraph
                        .as_ref()
                        .map(|tls| tls.tls_config())
                        .transpose()?;
                    let tls_acceptor = tls_config.clone().map(TlsAcceptor::from);

                    match main_listener.take() {
                        Some(Listener::Tcp(listener)) => {
                            if listener.local_addr().ok() == Some(addr) {
                                Listener::new_from_listener(listener, tls_acceptor)
                            } else {
                                Listener::new_from_socket_addr(addr, tls_acceptor).await?
                            }
                        }
                        Some(Listener::Tls { listener, .. }) => {
                            if listener.local_addr().ok() == Some(addr) {
                                Listener::new_from_listener(listener, tls_acceptor)
                            } else {
                                Listener::new_from_socket_addr(addr, tls_acceptor).await?
                            }
                        }
                        _ => Listener::new_from_socket_addr(addr, tls_acceptor).await?,
                    }
                }
                #[cfg(unix)]
                ListenAddr::UnixSocket(path) => {
                    match main_listener.take().and_then(|listener| {
                        listener.local_addr().ok().and_then(|l| {
                            if l == ListenAddr::UnixSocket(path.clone()) {
                                Some(listener)
                            } else {
                                None
                            }
                        })
                    }) {
                        Some(listener) => listener,
                        None => Listener::Unix(
                            UnixListener::bind(path)
                                .map_err(ApolloRouterError::ServerCreationError)?,
                        ),
                    }
                }
            };
            let actual_main_listen_address = main_listener
                .local_addr()
                .map_err(ApolloRouterError::ServerCreationError)?;

            let (main_server, main_shutdown_sender) = serve_router_on_listen_addr(
                all_routers.main.1,
                pipeline_handle.clone(),
                actual_main_listen_address.clone(),
                main_listener,
                configuration.clone(),
                all_connections_stopped_sender.clone(),
            );

            tracing::info!(
                "GraphQL endpoint exposed at {}{} 🚀",
                actual_main_listen_address,
                configuration.supergraph.path
            );

            // serve extra routers

            let listeners_and_routers =
                get_extra_listeners(previous_listeners, all_routers.extra).await?;

            let actual_extra_listen_adresses = listeners_and_routers
                .iter()
                .map(|((_, l), _)| l.local_addr().expect("checked above"))
                .collect::<Vec<_>>();

            // TODO: It would be great if we could tracing::debug!()
            // all listen addrs *and* paths we have an endpoint on.
            // I can only do it for listen addrs yet, but hey that's a good start
            if !listeners_and_routers.is_empty() {
                let tracing_endpoints = listeners_and_routers
                    .iter()
                    .map(|((_, l), _)| format!("{}", l.local_addr().expect("checked above")))
                    .join(", ");
                tracing::debug!(%tracing_endpoints, "extra endpoints the router listens to");
            }

            let servers_and_shutdowns =
                listeners_and_routers
                    .into_iter()
                    .map(|((listen_addr, listener), router)| {
                        // Connection metrics need the bound port when port 0 is configured. The
                        // configured address stays with the listener so a reload can reuse it.
                        let bound_addr = listener.local_addr().expect("checked above");
                        let (server, shutdown_sender) = serve_router_on_listen_addr(
                            router,
                            pipeline_handle.clone(),
                            bound_addr,
                            listener,
                            configuration.clone(),
                            all_connections_stopped_sender.clone(),
                        );
                        (
                            server.map(|listener| (listen_addr, listener)),
                            shutdown_sender,
                        )
                    });

            let (servers, shutdowns): (Vec<_>, Vec<_>) = servers_and_shutdowns.unzip();

            // graceful shutdown mechanism:
            // create two shutdown channels. One for the main (GraphQL) server and the other for
            // the extra servers (health, metrics, etc...)
            // We spawn a task for each server which just waits to propagate the message to:
            //  - main
            //  - all extras
            // We have two separate channels because we want to ensure that main is notified
            // separately from all other servers and we wait for main to shutdown before we notify
            // extra servers.
            let (outer_main_shutdown_sender, outer_main_shutdown_receiver) =
                oneshot::channel::<()>();
            tokio::task::spawn(async move {
                let _ = outer_main_shutdown_receiver.await;
                if let Err(_err) = main_shutdown_sender.send(()) {
                    tracing::error!("Failed to notify http thread of shutdown");
                }
            });

            let (outer_extra_shutdown_sender, outer_extra_shutdown_receiver) =
                oneshot::channel::<()>();
            tokio::task::spawn(async move {
                let _ = outer_extra_shutdown_receiver.await;
                shutdowns.into_iter().for_each(|sender| {
                    if let Err(_err) = sender.send(()) {
                        tracing::error!("Failed to notify http thread of shutdown")
                    };
                })
            });

            // Spawn the main (GraphQL) server into a task
            let main_future = tokio::task::spawn(main_server.with_current_meter_provider())
                .map_err(|_| ApolloRouterError::HttpServerLifecycleError)
                .boxed();

            // Spawn all other servers (health, metrics, etc...) into a task
            let extra_futures = tokio::task::spawn(join_all(servers).with_current_meter_provider())
                .map_err(|_| ApolloRouterError::HttpServerLifecycleError)
                .boxed();

            Ok(HttpServerHandle::new(
                outer_main_shutdown_sender,
                outer_extra_shutdown_sender,
                main_future,
                extra_futures,
                Some(actual_main_listen_address),
                actual_extra_listen_adresses,
                all_connections_stopped_sender,
            ))
        })
    }
}

/// The service that answers requests on `supergraph.path`.
pub(super) type GraphQLService = BoxCloneService<http::Request<Body>, Response, Infallible>;

fn graphql_service(
    configuration: &Configuration,
    pipeline: ConnectionRouterService,
    license: Arc<LicenseState>,
) -> Result<GraphQLService, ApolloRouterError> {
    let cors = configuration.cors.clone().into_layer().map_err(|e| {
        ApolloRouterError::ServiceCreationError(format!("CORS configuration error: {e}").into())
    })?;
    // XXX(@goto-bus-stop): in hyper 0.x, we required a HandleErrorLayer around this,
    // to turn errors from decompression into an axum error response. Now,
    // `RequestDecompressionLayer` appears to preserve(?) the error type from the inner service?
    // So maybe we don't need this anymore? But I don't understand what happens to an error *caused
    // by decompression* (such as an invalid compressed data stream).
    let decompression = tower_http::decompression::RequestDecompressionLayer::new()
        .br(true)
        .gzip(true)
        .deflate(true);

    let graphql_route = ServiceBuilder::new()
        .layer(MethodCheckLayer)
        .layer(StripHeadBodyLayer)
        .layer(set_content_length())
        .layer(HttpToRouterRequestLayer::new(CancellationOptions {
            early_cancel: configuration.supergraph.early_cancel,
            log_on_broken_pipe: configuration.supergraph.log_on_broken_pipe,
        }))
        .service(pipeline);
    #[cfg(all(feature = "global-allocator", not(feature = "dhat-heap"), unix))]
    let graphql_route =
        crate::services::layers::jemalloc_metrics::JemallocMetricsLayer::new().layer(graphql_route);

    let service = ServiceBuilder::new()
        // Telemetry layers must stay outermost: a layer above them would lose metrics and spans for the requests it answers.
        .map_response(metrics_handler)
        .map_response(IntoResponse::into_response)
        .layer(
            TraceLayer::new_for_http().make_span_with(PropagatingMakeSpan {
                license: license.clone(),
            }),
        )
        // CORS layer must be before any layer that can short-circuit with an error response, else
        // browser clients will not be able to view the error response body.
        .layer(cors)
        .layer(LicenseLayer::new(license))
        .layer(decompression)
        .map_request(|request: http::Request<_>| request.map(axum::body::Body::new))
        .service(graphql_route);
    Ok(GraphQLService::new(service))
}

fn metrics_handler<B>(response: http::Response<B>) -> http::Response<B> {
    u64_counter!(
        "apollo.router.operations",
        "The number of graphql operations performed by the Router",
        1,
        "http.response.status_code" = response.status().as_u16() as i64
    );
    response
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use http::Request;
    use http::StatusCode;
    use tower::ServiceExt;

    use super::*;
    use crate::services::router;

    #[tokio::test]
    async fn metrics_handler_records_the_response_status() {
        async {
            let (inner, mut handle) = tower_test::mock::pair::<Request<Body>, Response>();
            let driver = tokio::spawn(async move {
                let (_, respond) = handle.next_request().await.unwrap();
                respond.send_response(
                    http::Response::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(Body::empty())
                        .unwrap(),
                );
            });

            let service = ServiceBuilder::new()
                .map_response(metrics_handler)
                .service(inner);
            let response = service.oneshot(Request::new(Body::empty())).await.unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            crate::plugin::test::await_mock_driver(driver).await;
            assert_counter!(
                "apollo.router.operations",
                1,
                "http.response.status_code" = 400
            );
        }
        .with_metrics()
        .await;
    }

    #[rstest::rstest]
    #[case::without_endpoints(false)]
    #[case::with_an_endpoint(true)]
    #[tokio::test]
    async fn it_counts_graphql_operations_but_not_unmatched_paths(#[case] with_endpoint: bool) {
        async move {
            let configuration = Configuration::fake_builder()
                .supergraph(
                    crate::configuration::Supergraph::fake_builder()
                        .path("/graphql")
                        .build(),
                )
                .build()
                .unwrap();
            let (pipeline, mut handle) =
                tower_test::mock::pair::<router::Request, router::Response>();
            let driver = tokio::spawn(async move {
                let (request, respond) = handle.next_request().await.unwrap();
                respond.send_response(
                    router::Response::http_response_builder()
                        .response(
                            http::Response::builder()
                                .body(router::body::from_bytes(r#"{"data":{}}"#))
                                .unwrap(),
                        )
                        .context(request.context)
                        .build()
                        .unwrap(),
                );
            });
            let mut endpoints = MultiMap::new();
            if with_endpoint {
                let (health, _) = tower_test::mock::pair::<router::Request, router::Response>();
                endpoints.insert(
                    configuration.supergraph.listen.clone(),
                    Endpoint::from_router_service("/health".to_string(), health.boxed_clone()),
                );
            }
            let routers = make_axum_router(
                &configuration,
                connection_router_service(pipeline.boxed_clone()),
                endpoints,
                &Plugins::default(),
                Arc::new(LicenseState::Unlicensed),
            )
            .unwrap();
            let ListenAddrAndRouter(_, service) = routers.main;

            let response = service
                .clone()
                .oneshot(Request::get("/nope").body(Body::empty()).unwrap())
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::NOT_FOUND);
            assert_counter_not_exists!("apollo.router.operations", u64);

            let response = service
                .oneshot(
                    Request::post("/graphql")
                        .header(http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"query":"{ __typename }"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);
            crate::plugin::test::await_mock_driver(driver).await;
            assert_counter!(
                "apollo.router.operations",
                1,
                "http.response.status_code" = 200
            );
        }
        .with_metrics()
        .await;
    }
}
