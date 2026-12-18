//! Service which makes individual requests to Apollo Connectors over some transport
//!
//! Plugins reach this module through
//! [`PluginUnstable::connector_request_service`](crate::plugin::PluginUnstable::connector_request_service),
//! and everything in it shares that hook's instability: it may change in any
//! release. That includes [`Error`] and [`RuntimeError`], which are re-exported
//! from `apollo-federation` so that a plugin does not need to depend on that crate
//! directly.

use std::collections::HashMap;
use std::sync::Arc;
use std::task::Poll;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::validation::Valid;
use apollo_federation::connectors::Connector;
use apollo_federation::connectors::runtime::debug::ConnectorContext;
pub use apollo_federation::connectors::runtime::errors::Error;
pub use apollo_federation::connectors::runtime::errors::RuntimeError;
use apollo_federation::connectors::runtime::http_json_transport::HttpResponse;
use apollo_federation::connectors::runtime::http_json_transport::TransportRequest;
use apollo_federation::connectors::runtime::key::ResponseKey;
use apollo_federation::connectors::runtime::mapping::Problem;
use apollo_federation::connectors::runtime::responses::MappedResponse;
use apollo_federation::connectors::runtime::responses::handle_mapping_only_response;
use futures::future::BoxFuture;
use opentelemetry::KeyValue;
use opentelemetry_semantic_conventions::trace::HTTP_REQUEST_METHOD;
use parking_lot::Mutex;
use serde_json_bytes::ByteString;
use serde_json_bytes::Value;
use static_assertions::assert_impl_all;
use tower::BoxError;
use tower::ServiceExt;

use crate::Context;
use crate::error::FetchError;
use crate::graphql;
use crate::layers::unconstrained_buffer::UnconstrainedBuffer;
use crate::plugins::batching::BatchQuery;
use crate::plugins::connectors::handle_responses::process_response;
use crate::plugins::connectors::tracing::CONNECTOR_TYPE_HTTP;
use crate::plugins::telemetry::config_new::attributes::HTTP_REQUEST_BODY;
use crate::plugins::telemetry::config_new::attributes::HTTP_REQUEST_HEADERS;
use crate::plugins::telemetry::config_new::attributes::HTTP_REQUEST_URI;
use crate::plugins::telemetry::config_new::attributes::HTTP_REQUEST_VERSION;
use crate::plugins::telemetry::config_new::connector::events::ConnectorEventRequest;
use crate::plugins::telemetry::config_new::events::EventLevel;
use crate::plugins::telemetry::config_new::events::log_event;
use crate::services::router;

/// A boxed service for making connector requests.
pub type BoxCloneService = tower::util::BoxCloneService<Request, Response, BoxError>;
/// The result of a single connector request.
pub type ServiceResult = Result<Response, BoxError>;

assert_impl_all!(Request: Send);
assert_impl_all!(Response: Send);

/// Request type for a single connector request
#[derive(Debug)]
pub struct Request {
    /// The request context, shared with the rest of the router pipeline for this
    /// operation. Readable and writable: a plugin may store values here for later
    /// stages, matching what the coprocessor `ConnectorRequest` stage can do.
    pub context: Context,

    /// The connector associated with this request.
    //
    // Deliberately kept `pub(crate)` now that this service is public: `Connector`
    // carries the full expanded connector definition, far more internal detail than a
    // customization needs. If plugins turn out to need something from it, expose that
    // through a narrow accessor or a purpose-built type rather than the whole struct.
    pub(crate) connector: Arc<Connector>,

    /// The request to the underlying transport. Read and rewrite it through
    /// [`Request::http_request`] and [`Request::http_request_mut`].
    pub(crate) transport_request: TransportRequest,

    /// Information about how to map the response to GraphQL
    pub(crate) key: ResponseKey,

    /// Mapping problems encountered when creating the transport request
    pub(crate) mapping_problems: Vec<Problem>,

    /// Original request to the Router. Read it through
    /// [`Request::supergraph_request`].
    pub(crate) supergraph_request: Arc<http::Request<graphql::Request>>,

    /// The operation being executed. Together with
    /// req.connector.schema_subtypes_map, this document enables GraphQL
    /// execution of the document.
    pub(crate) operation: Option<Arc<Valid<ExecutableDocument>>>,
}

impl Request {
    /// A request to a `Query.hello` connector on the `test_subgraph.test_sourcename` source.
    #[cfg(test)]
    pub(crate) fn test_new() -> Self {
        use apollo_compiler::name;
        use apollo_federation::connectors::ConnectId;
        use apollo_federation::connectors::ConnectSpec;
        use apollo_federation::connectors::HttpJsonTransport;
        use apollo_federation::connectors::JSONSelection;
        use apollo_federation::connectors::SourceName;
        use apollo_federation::connectors::runtime::http_json_transport::HttpRequest;

        let connector = Connector {
            spec: ConnectSpec::V0_1,
            schema_subtypes_map: Default::default(),
            id: ConnectId::new(
                "test_subgraph".into(),
                Some(SourceName::cast("test_sourcename")),
                name!(Query),
                name!(hello),
                None,
                0,
            ),
            transport: Some(HttpJsonTransport {
                source_template: "http://localhost/api".parse().ok(),
                connect_template: "/path".parse().unwrap(),
                ..Default::default()
            }),
            selection: JSONSelection::parse("$.data").unwrap(),
            entity_resolver: None,
            config: Default::default(),
            max_requests: None,
            batch_settings: None,
            request_headers: Default::default(),
            response_headers: Default::default(),
            request_variable_keys: Default::default(),
            response_variable_keys: Default::default(),
            error_settings: Default::default(),
            output_type: None,
            label: "test label".into(),
        };
        let http_request = HttpRequest {
            inner: http::Request::new("testing".to_string()),
            debug: Default::default(),
        };
        Self {
            context: Context::default(),
            connector: Arc::new(connector),
            transport_request: http_request.into(),
            key: ResponseKey::RootField {
                name: "hello".to_string(),
                inputs: Default::default(),
                selection: Arc::new(JSONSelection::parse("$.data").unwrap()),
            },
            mapping_problems: Default::default(),
            supergraph_request: Default::default(),
            operation: Default::default(),
        }
    }

    pub(crate) fn is_part_of_batch(&self) -> bool {
        self.context
            .extensions()
            .with_lock(|lock| lock.contains_key::<BatchQuery>())
    }

    /// The original request made to the router, which produced this connector request.
    ///
    /// Read-only on purpose. `ConnectorRequestService::call` and its callees read this
    /// request while handling the connector call, and every other plugin on the chain
    /// sees the same value, so letting one plugin swap it out would change behaviour
    /// well outside that plugin. Rewrite [`Request::http_request_mut`] instead to
    /// change what goes over the wire.
    pub fn supergraph_request(&self) -> &Arc<http::Request<graphql::Request>> {
        &self.supergraph_request
    }

    /// The outgoing HTTP request for this connector call.
    ///
    /// `None` when the connector is mapping-only: it applies its selection to an empty
    /// object and makes no HTTP request at all.
    pub fn http_request(&self) -> Option<&http::Request<String>> {
        match &self.transport_request {
            TransportRequest::Http(http_request) => Some(&http_request.inner),
            TransportRequest::MappingOnly => None,
        }
    }

    /// The outgoing HTTP request for this connector call, for rewriting its URI,
    /// headers, body or method before it is sent. `None` as for
    /// [`Request::http_request`].
    ///
    /// Note that the method is writable here but *not* through the coprocessor
    /// `ConnectorRequest` stage, which sends the method to the coprocessor but ignores
    /// any method it sends back. A plugin that rewrites the method therefore has no
    /// coprocessor equivalent.
    pub fn http_request_mut(&mut self) -> Option<&mut http::Request<String>> {
        match &mut self.transport_request {
            TransportRequest::Http(http_request) => Some(&mut http_request.inner),
            TransportRequest::MappingOnly => None,
        }
    }

    /// Consume this request and produce a failed [`Response`] for it, without making
    /// the outbound call.
    ///
    /// This is the in-process equivalent of a coprocessor returning `Control::Break`
    /// from the `ConnectorRequest` stage: the connector call is not made, and `message`,
    /// `code`, and `extensions` are reported to the client as a GraphQL error at this
    /// connector's path (an entry for `code` in `extensions` is ignored). Use it to fail
    /// a connector request deliberately, for example to stop calling an upstream the
    /// plugin knows to be unhealthy.
    ///
    /// The connector source is never called, so the router's own circuit breaker records no
    /// outcome for the response.
    ///
    /// The error's remaining fields are derived from the request and are not settable,
    /// for the same reason the coprocessor does not let a coprocessor set them: the
    /// path and response key are what merge the failure back into the right place in
    /// the GraphQL response.
    pub fn into_error_response(
        self,
        message: impl Into<String>,
        code: impl Into<String>,
        extensions: impl IntoIterator<Item = (impl Into<ByteString>, impl Into<Value>)>,
    ) -> Response {
        Response::error_from_request(
            self.context,
            self.connector,
            self.key,
            message,
            code,
            extensions,
        )
    }
}

/// What happened at the transport layer for a single connector call.
#[derive(Debug)]
pub(crate) enum TransportOutcome {
    /// The connector call was made over HTTP and the upstream responded. This is the only
    /// state that carries a status and headers.
    Response(HttpResponse),

    /// The connector is mapping-only: it produced a response by applying its selection to an
    /// empty object, without any transport at all. Like a cache hit there is no status and no
    /// headers, but for an entirely different reason — this connector never has a transport,
    /// whereas a cache hit skipped one it normally makes.
    MappingOnly,

    /// The connector call was attempted and failed at the transport level.
    Error(Error),
}

/// Response type for a connector
#[derive(Debug)]
pub struct Response {
    /// The request context, shared with the rest of the router pipeline for this
    /// operation. Readable and writable, matching what the coprocessor
    /// `ConnectorResponse` stage can do.
    pub context: Context,

    /// Originating federation subgraph name for this connector call. Carried
    /// on the response (rather than passed through shared context) so parallel
    /// connector calls don't race when resolving per-subgraph response rules.
    pub(crate) subgraph_name: String,

    /// What happened at the transport layer for this connector call. Read and rewrite
    /// it through [`Response::transport_status`] and the other `transport_*` accessors.
    pub(crate) transport_outcome: TransportOutcome,

    /// The mapped response, including any mapping problems encountered when processing
    /// the response. This is what is merged into the GraphQL response returned to the
    /// client. Kept private so that only the parts a customization may safely change
    /// are reachable; see the accessors on [`Response`].
    pub(crate) mapped_response: MappedResponse,

    /// Whether the router produced this response without calling the source: a coprocessor or
    /// plugin broke the request, or the response cache answered it. The circuit breaker records
    /// no outcome for such a response. Without this, a break would look like a transport error.
    pub(crate) answered_by_router: bool,
}

impl Response {
    /// The mapped response data returned to the client, or `None` if this connector
    /// call produced an error instead. See [`Response::error`] for that case.
    pub fn data(&self) -> Option<&serde_json_bytes::Value> {
        match &self.mapped_response {
            MappedResponse::Data { data, .. } => Some(data),
            MappedResponse::Error { .. } => None,
        }
    }

    /// Replace the mapped response data returned to the client.
    ///
    /// Returns `false` and changes nothing if this is an error response: a
    /// customization cannot turn a failed connector call into a successful one, which
    /// is also true of the coprocessor `ConnectorResponse` stage.
    ///
    /// This does not touch [`Response::transport_status`] or
    /// [`Response::transport_headers`], so telemetry continues to report the status and
    /// headers actually received from the upstream.
    pub fn set_data(&mut self, data: serde_json_bytes::Value) -> bool {
        match &mut self.mapped_response {
            MappedResponse::Data { data: current, .. } => {
                *current = data;
                true
            }
            MappedResponse::Error { .. } => false,
        }
    }

    /// The error returned to the client, or `None` if this connector call produced
    /// data instead. See [`Response::data`] for that case.
    pub fn error(&self) -> Option<&RuntimeError> {
        match &self.mapped_response {
            MappedResponse::Error { error, .. } => Some(error),
            MappedResponse::Data { .. } => None,
        }
    }

    /// Replace the message of the error returned to the client.
    ///
    /// Returns `false` and changes nothing if this is a successful response: a
    /// customization cannot turn a successful connector call into a failed one here,
    /// which is also true of the coprocessor `ConnectorResponse` stage. To fail a
    /// connector call, break it before it is made with
    /// [`Request::into_error_response`].
    pub fn set_error_message(&mut self, message: impl Into<String>) -> bool {
        match &mut self.mapped_response {
            MappedResponse::Error { error, .. } => {
                error.message = message.into();
                true
            }
            MappedResponse::Data { .. } => false,
        }
    }

    /// Replace the `code` extension of the error returned to the client.
    ///
    /// Returns `false` and changes nothing if this is a successful response, as for
    /// [`Response::set_error_message`].
    pub fn set_error_code(&mut self, code: impl Into<String>) -> bool {
        match &mut self.mapped_response {
            MappedResponse::Error { error, .. } => {
                error.set_code(code);
                true
            }
            MappedResponse::Data { .. } => false,
        }
    }

    /// The HTTP status received from the upstream.
    ///
    /// `None` when there is no HTTP response to report a status for: the connector
    /// mapped a response without making a request, or the call failed at the transport
    /// level. See [`Response::transport_error`] for that case.
    pub fn transport_status(&self) -> Option<http::StatusCode> {
        match &self.transport_outcome {
            TransportOutcome::Response(http_response) => Some(http_response.inner.status),
            TransportOutcome::MappingOnly | TransportOutcome::Error(_) => None,
        }
    }

    /// The response headers received from the upstream, or `None` as for
    /// [`Response::transport_status`].
    pub fn transport_headers(&self) -> Option<&http::HeaderMap> {
        match &self.transport_outcome {
            TransportOutcome::Response(http_response) => Some(&http_response.inner.headers),
            TransportOutcome::MappingOnly | TransportOutcome::Error(_) => None,
        }
    }

    /// The transport-level error for this connector call, or `None` when the transport
    /// succeeded or the connector is mapping-only. A connector call can also fail
    /// during mapping, which is reported through [`Response::error`] instead.
    pub fn transport_error(&self) -> Option<&Error> {
        match &self.transport_outcome {
            TransportOutcome::Error(error) => Some(error),
            TransportOutcome::Response(_) | TransportOutcome::MappingOnly => None,
        }
    }

    /// Replace the HTTP status reported for this connector call.
    ///
    /// Returns `false` and changes nothing when there is no HTTP response to rewrite,
    /// as for [`Response::transport_status`].
    ///
    /// This is the status that telemetry, the circuit breaker and the coprocessor
    /// `ConnectorResponse` stage see. The data returned to the client comes from the
    /// mapped response and is *not* recomputed when this changes, so make the matching
    /// change through [`Response::set_data`] or [`Response::set_error_message`] if the
    /// client should see it too.
    pub fn set_transport_status(&mut self, status: http::StatusCode) -> bool {
        match &mut self.transport_outcome {
            TransportOutcome::Response(http_response) => {
                http_response.inner.status = status;
                true
            }
            TransportOutcome::MappingOnly | TransportOutcome::Error(_) => false,
        }
    }

    /// The response headers received from the upstream, for rewriting in place.
    ///
    /// `None` when there is no HTTP response to rewrite, as for
    /// [`Response::transport_status`]. Everything after this service sees the rewritten
    /// headers, including telemetry and the response cache's `Cache-Control` handling,
    /// so a change here can alter the client's `Cache-Control` header.
    pub fn transport_headers_mut(&mut self) -> Option<&mut http::HeaderMap> {
        match &mut self.transport_outcome {
            TransportOutcome::Response(http_response) => Some(&mut http_response.inner.headers),
            TransportOutcome::MappingOnly | TransportOutcome::Error(_) => None,
        }
    }

    pub(crate) fn error_new(
        context: Context,
        subgraph_name: String,
        error: Error,
        message: impl Into<String>,
        response_key: ResponseKey,
    ) -> Self {
        let graphql_error = RuntimeError::new(message, &response_key).with_code(error.code());

        let mapped_response = MappedResponse::Error {
            error: graphql_error,
            key: response_key,
            problems: Vec::new(),
        };

        Self {
            context,
            subgraph_name,
            transport_outcome: TransportOutcome::Error(error),
            mapped_response,
            answered_by_router: false,
        }
    }

    pub(crate) fn error_from_request(
        request_context: Context,
        request_connector: Arc<Connector>,
        request_key: ResponseKey,
        message: impl Into<String>,
        code: impl Into<String>,
        extensions: impl IntoIterator<Item = (impl Into<ByteString>, impl Into<Value>)>,
    ) -> Self {
        let message = message.into();
        let subgraph_name = request_connector.id.subgraph_name.to_string();
        let mut error = RuntimeError::new(message.clone(), &request_key).with_code(code);
        error.subgraph_name = Some(subgraph_name.clone());
        for (k, v) in extensions {
            let k = k.into();
            if k.as_str() != "code" {
                error = error.extension(k, v);
            }
        }

        Response {
            context: request_context,
            subgraph_name,
            transport_outcome: TransportOutcome::Error(Error::TransportFailure(message)),
            mapped_response: MappedResponse::Error {
                error,
                key: request_key,
                problems: Vec::new(),
            },
            answered_by_router: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn test_new(
        context: Context,
        response_key: ResponseKey,
        problems: Vec<Problem>,
        data: serde_json_bytes::Value,
        headers: Option<http::HeaderMap<http::HeaderValue>>,
    ) -> Self {
        let mapped_response = MappedResponse::Data {
            data: data.clone(),
            problems,
            key: response_key,
            declared_errors: vec![],
        };

        let mut response_builder = http::Response::builder();
        if let Some(headers) = headers {
            for (header_name, header_value) in headers.iter() {
                response_builder = response_builder.header(header_name, header_value);
            }
        }
        let (parts, _value) = response_builder.body(data).unwrap().into_parts();
        let http_response = HttpResponse { inner: parts };

        Self {
            context,
            subgraph_name: String::new(),
            transport_outcome: TransportOutcome::Response(http_response),
            mapped_response,
            answered_by_router: false,
        }
    }
}

/// The pre-built request service stack for each connector source, keyed by
/// `source_config_key()`. Stacks are built once; [`Self::get`] hands out cheap clones.
#[derive(Clone)]
pub(crate) struct ConnectorRequestServices {
    pub(crate) services:
        Arc<HashMap<String, UnconstrainedBuffer<Request, BoxFuture<'static, ServiceResult>>>>,
}

impl ConnectorRequestServices {
    /// Retrieves the pre-built request service for `source_name`: a cheap clone of an
    /// entry built once.
    ///
    /// # Panics
    /// Panics if no service exists for `source_name`.
    pub(crate) fn get(&self, source_name: String) -> BoxCloneService {
        // Note: We have to box our cloned service to erase the type of the Buffer.
        self.services
            .get(&source_name)
            .map(|svc| svc.clone().boxed_clone())
            .expect("We should always get a service, even if it is a blank/default one")
    }
}

/// A service for executing individual requests to Apollo Connectors
#[derive(Clone)]
pub(crate) struct ConnectorRequestService {
    /// Pre-built HTTP client service for this service's source, with all
    /// plugin layers already folded in. Each `ConnectorRequestService`
    /// instance only handles requests for a single source, so we store
    /// just the one client it needs.
    pub(crate) http_client: crate::services::http::BoxCloneService,
}

impl tower::Service<Request> for ConnectorRequestService {
    type Response = Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.http_client.poll_ready(cx)
    }

    fn call(&mut self, request: Request) -> Self::Future {
        let original_subgraph_name = request.connector.id.subgraph_name.to_string();
        let fresh_client = self.http_client.clone();
        let mut http_client = std::mem::replace(&mut self.http_client, fresh_client);

        // Load the information needed from the context
        let (debug, connector_request_event) = request.context.extensions().with_lock(|lock| {
            (
                lock.get::<Arc<Mutex<ConnectorContext>>>().cloned(),
                lock.get::<ConnectorEventRequest>().cloned(),
            )
        });

        let log_request_level = connector_request_event.and_then(|s| {
            if s.condition.lock().evaluate_request(&request) == Some(true) {
                Some(s.level)
            } else {
                None
            }
        });

        Box::pin(async move {
            match request.transport_request {
                // For mapping-only connectors, skip HTTP entirely and apply the selection against {}
                TransportRequest::MappingOnly => {
                    let mapped = handle_mapping_only_response(
                        request.key,
                        &request.connector,
                        &request.context,
                        request.supergraph_request.headers(),
                    )
                    .apply_operation(
                        request
                            .operation
                            .as_ref()
                            .map(|arc_valid_doc| arc_valid_doc.as_ref().as_ref()),
                        &request.connector.schema_subtypes_map,
                    );
                    if matches!(mapped, MappedResponse::Data { .. }) {
                        tracing::Span::current().record(
                            crate::plugins::telemetry::consts::OTEL_STATUS_CODE,
                            crate::plugins::telemetry::consts::OTEL_STATUS_CODE_OK,
                        );
                    }
                    Ok(Response {
                        context: request.context,
                        subgraph_name: original_subgraph_name,
                        transport_outcome: TransportOutcome::MappingOnly,
                        mapped_response: mapped,
                        answered_by_router: false,
                    })
                }

                TransportRequest::Http(http_request) => {
                    let debug_request = http_request.debug;

                    log_request(
                        &http_request.inner,
                        log_request_level,
                        request.connector.label.as_ref(),
                        &request.context,
                        &original_subgraph_name,
                    );

                    let (parts, body) = http_request.inner.into_parts();
                    let http_request =
                        http::Request::from_parts(parts, router::body::from_bytes(body));

                    let result = http_client
                        .call(crate::services::http::HttpRequest {
                            http_request,
                            context: request.context.clone(),
                        })
                        .await
                        .map(|result| result.http_response)
                        .map_err(|e|
                            // Note: this previously used `#[from] BoxError` but when we moved `Error` into the
                            // `apollo-federation` crate, we could longer reference `BoxError` from there.
                            Error::TransportFailure((replace_subgraph_name(e, &request.connector)).to_string())
                        );

                    u64_counter!(
                        "apollo.router.operations.connectors",
                        "Total number of requests to connectors",
                        1,
                        "connector.type" = CONNECTOR_TYPE_HTTP,
                        "subgraph.name" = original_subgraph_name
                    );

                    Ok(process_response(
                        result,
                        request.key,
                        request.connector,
                        &request.context,
                        debug_request,
                        debug.as_ref(),
                        request.supergraph_request,
                        request.operation.clone(),
                    )
                    .await)
                }
            }
        })
    }
}

/// Log an event for this request, if configured
fn log_request(
    request: &http::Request<String>,
    log_request_level: Option<EventLevel>,
    label: &str,
    context: &Context,
    subgraph_name: &str,
) {
    if let Some(level) = log_request_level {
        let mut attrs = Vec::with_capacity(5);

        let header_string = crate::services::header_masking::masked_headers_for_log(
            context,
            crate::services::header_masking::Direction::Request,
            Some(subgraph_name),
            request.headers(),
        );

        attrs.push(KeyValue::new(
            HTTP_REQUEST_HEADERS,
            opentelemetry::Value::String(header_string.into()),
        ));
        attrs.push(KeyValue::new(
            HTTP_REQUEST_METHOD,
            opentelemetry::Value::String(request.method().as_str().to_string().into()),
        ));
        attrs.push(KeyValue::new(
            HTTP_REQUEST_URI,
            opentelemetry::Value::String(format!("{}", request.uri()).into()),
        ));
        attrs.push(KeyValue::new(
            HTTP_REQUEST_VERSION,
            opentelemetry::Value::String(format!("{:?}", request.version()).into()),
        ));
        attrs.push(KeyValue::new(
            HTTP_REQUEST_BODY,
            opentelemetry::Value::String(request.body().clone().into()),
        ));
        log_event(
            level,
            "connector.request",
            attrs,
            &format!("Request to connector {label:?}"),
        );
    }
}

/// Replace the internal subgraph name in an error with the connector label
fn replace_subgraph_name(err: BoxError, connector: &Connector) -> BoxError {
    match err.downcast::<FetchError>() {
        Ok(inner) => match *inner {
            FetchError::SubrequestHttpError {
                status_code,
                service: _,
                reason,
            } => Box::new(FetchError::SubrequestHttpError {
                status_code,
                service: connector.id.subgraph_source(),
                reason,
            }),
            _ => inner,
        },
        Err(e) => e,
    }
}
