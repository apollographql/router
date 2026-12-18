//! Tower service for connectors.

use std::collections::HashMap;
use std::fmt::Display;
use std::str::FromStr;
use std::sync::Arc;
use std::task::Poll;

use apollo_compiler::ExecutableDocument;
use apollo_compiler::ast::Type;
use apollo_compiler::request::coerce_variable_values;
use apollo_compiler::schema::ExtendedType;
use apollo_compiler::validation::Valid;
use apollo_federation::connectors::Connector;
use apollo_federation::connectors::SourceName;
use apollo_federation::connectors::runtime::debug::ConnectorContext;
use futures::future::BoxFuture;
use indexmap::IndexMap;
use opentelemetry::Key;
use opentelemetry::metrics::ObservableGauge;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;
use tower::BoxError;
use tower::Service;
use tower::ServiceExt;
use tracing_futures::Instrument;

use super::connect::BoxCloneService;
use crate::json_ext::Object;
use crate::layers::unconstrained_buffer::UnconstrainedBuffer;
use crate::plugins::connectors::handle_responses::aggregate_responses;
use crate::plugins::connectors::make_requests::make_requests;
use crate::plugins::connectors::tracing::CONNECTOR_TYPE_HTTP;
#[cfg(test)]
use crate::plugins::connectors::tracing::connect_mcp_instrument;
#[cfg(test)]
use crate::plugins::connectors::tracing::connect_spec_version_instrument;
#[cfg(test)]
use crate::plugins::connectors::tracing::connect_stream_mode_instrument;
#[cfg(test)]
use crate::plugins::connectors::tracing::connector_subscriptions_instrument;
use crate::plugins::subscription::SubscriptionConfig;
use crate::plugins::telemetry::consts::CONNECT_SPAN_NAME;
use crate::query_planner::SubgraphSchemas;
use crate::services::ConnectRequest;
use crate::services::ConnectResponse;
use crate::services::connect::ServiceResult;
use crate::services::connector::request_service::BoxCloneService as ConnectorRequestBoxService;
use crate::spec::Schema;

pub(crate) const APOLLO_CONNECTOR_TYPE: Key = Key::from_static_str("apollo.connector.type");
pub(crate) const APOLLO_CONNECTOR_DETAIL: Key = Key::from_static_str("apollo.connector.detail");
pub(crate) const APOLLO_CONNECTOR_SELECTION: Key =
    Key::from_static_str("apollo.connector.selection");
pub(crate) const APOLLO_CONNECTOR_FIELD_NAME: Key =
    Key::from_static_str("apollo.connector.field.name");
pub(crate) const APOLLO_CONNECTOR_FIELD_ALIAS: Key =
    Key::from_static_str("apollo.connector.field.alias");
pub(crate) const APOLLO_CONNECTOR_FIELD_RETURN_TYPE: Key =
    Key::from_static_str("apollo.connector.field.return_type");
pub(crate) const APOLLO_CONNECTOR_SOURCE_NAME: Key =
    Key::from_static_str("apollo.connector.source.name");
pub(crate) const APOLLO_CONNECTOR_SOURCE_DETAIL: Key =
    Key::from_static_str("apollo.connector.source.detail");

/// A service for executing connector requests.
///
/// Bound to a single connector, and therefore a single connector source.
/// it will actually dispatch to.
#[derive(Clone)]
pub(crate) struct ConnectorService {
    pub(crate) _schema: Arc<Schema>,
    pub(crate) subgraph_schemas: Arc<SubgraphSchemas>,
    pub(crate) _subscription_config: Option<SubscriptionConfig>,
    pub(crate) connector: Connector,
    pub(crate) connector_request_service: ConnectorRequestBoxService,
}

/// A reference to a unique Connector source.
#[derive(Hash, Eq, PartialEq, Clone, Serialize, Deserialize)]
pub(crate) struct ConnectorSourceRef {
    pub(crate) subgraph_name: String,
    pub(crate) source_name: SourceName,
}

impl ConnectorSourceRef {
    pub(crate) fn new(subgraph_name: String, source_name: SourceName) -> Self {
        Self {
            subgraph_name,
            source_name,
        }
    }
}

impl FromStr for ConnectorSourceRef {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split('.');
        let subgraph_name = parts
            .next()
            .ok_or(format!("Invalid connector source reference '{s}'"))?
            .to_string();
        let source_name = parts
            .next()
            .ok_or(format!("Invalid connector source reference '{s}'"))?;
        Ok(Self::new(subgraph_name, SourceName::cast(source_name)))
    }
}

impl TryFrom<&Connector> for ConnectorSourceRef {
    type Error = ();

    fn try_from(value: &Connector) -> Result<Self, Self::Error> {
        Ok(Self {
            subgraph_name: value.id.subgraph_name.to_string(),
            source_name: value.id.source_name.clone().ok_or(())?,
        })
    }
}

impl TryFrom<&mut Connector> for ConnectorSourceRef {
    type Error = ();

    fn try_from(value: &mut Connector) -> Result<Self, Self::Error> {
        Ok(Self {
            subgraph_name: value.id.subgraph_name.to_string(),
            source_name: value.id.source_name.clone().ok_or(())?,
        })
    }
}

impl Display for ConnectorSourceRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.subgraph_name, self.source_name)
    }
}

impl tower::Service<ConnectRequest> for ConnectorService {
    type Response = ConnectResponse;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.connector_request_service.poll_ready(cx)
    }

    fn call(&mut self, request: ConnectRequest) -> Self::Future {
        let connector = self.connector.clone();
        let subgraph_schemas = self.subgraph_schemas.clone();
        let fresh_connector_request_service = self.connector_request_service.clone();
        let connector_request_service = std::mem::replace(
            &mut self.connector_request_service,
            fresh_connector_request_service,
        );

        Box::pin(async move {
            let fetch_time_offset = request.context.created_at.elapsed().as_nanos() as i64;
            let span = tracing::info_span!(
                CONNECT_SPAN_NAME,
                "otel.kind" = "INTERNAL",
                "apollo.connector.type" = CONNECTOR_TYPE_HTTP,
                "apollo.connector.detail" = tracing::field::Empty,
                "apollo.connector.coordinate" = %connector.id.coordinate(),
                "apollo.connector.selection" = %connector.selection,
                "apollo.connector.source.name" = tracing::field::Empty,
                "apollo.connector.source.detail" = tracing::field::Empty,
                "apollo_private.sent_time_offset" = fetch_time_offset,
                "otel.status_code" = tracing::field::Empty,
            );
            // TODO: I think we should get rid of these attributes by default and only add it from custom telemetry. We just need to double check it's not required for Studio.

            // These additional attributes will be added to custom telemetry feature
            // TODO: apollo.connector.field.alias
            // TODO: apollo.connector.field.return_type
            // TODO: apollo.connector.field.selection_set
            if let Some(transport) = &connector.transport {
                if let Ok(detail) = serde_json::to_string(
                    &serde_json::json!({ transport.method.as_str(): transport.connect_template.to_string() }),
                ) {
                    span.record("apollo.connector.detail", detail);
                }
                if connector.id.source_name.is_some()
                    && let Ok(detail) = serde_json::to_string(
                        &serde_json::json!({ "baseURL": transport.source_template.as_ref().map(|uri| uri.to_string()) }),
                    )
                {
                    span.record("apollo.connector.source.detail", detail);
                }
            }
            // Record source name regardless of transport (it comes from the connector ID, not transport)
            if let Some(source_name) = connector.id.source_name.as_ref() {
                span.record("apollo.connector.source.name", source_name.as_str());
            }

            execute(
                connector_request_service,
                request,
                connector,
                subgraph_schemas,
            )
            .instrument(span)
            .await
        })
    }
}

/// The router validates variables without coercing them, so a single value given for a list is not
/// yet wrapped in one and variable defaults are not applied. A subgraph would coerce them before
/// resolving the operation, and connectors resolve it in the router.
fn coerce_variables(
    document: &ExecutableDocument,
    mut variables: Object,
    schema: &Valid<apollo_compiler::Schema>,
) -> Result<Object, BoxError> {
    let operation = document
        .operations
        .get(None)
        .map_err(|_| "connector operation not found")?;
    for definition in &operation.variables {
        if let Some(value) = variables.get_mut(definition.name.as_str()) {
            remove_unknown_input_fields(schema, &definition.ty, value);
        }
    }
    let variables = coerce_variable_values(schema, operation, &variables)
        .map_err(|err| format!("invalid variables: {}", err.message()))?;
    Ok(variables.into_inner())
}

/// With `strict_variable_validation: measure`, the router only logs unknown input fields, but
/// coercion rejects them.
fn remove_unknown_input_fields(
    schema: &apollo_compiler::Schema,
    ty: &Type,
    value: &mut serde_json_bytes::Value,
) {
    match (ty, value) {
        (Type::List(inner) | Type::NonNullList(inner), serde_json_bytes::Value::Array(items)) => {
            for item in items {
                remove_unknown_input_fields(schema, inner, item);
            }
        }
        // Coercion wraps a single value in a list, so it holds fields of the item type.
        (Type::List(inner) | Type::NonNullList(inner), value) => {
            remove_unknown_input_fields(schema, inner, value);
        }
        (Type::Named(name) | Type::NonNullNamed(name), serde_json_bytes::Value::Object(object)) => {
            let Some(ExtendedType::InputObject(input_object)) = schema.types.get(name) else {
                return;
            };
            object.retain(|key, field_value| {
                let Some(field) = input_object.fields.get(key.as_str()) else {
                    return false;
                };
                remove_unknown_input_fields(schema, &field.ty, field_value);
                true
            });
        }
        _ => {}
    }
}

async fn execute(
    connector_request_service: ConnectorRequestBoxService,
    mut request: ConnectRequest,
    connector: Connector,
    subgraph_schemas: Arc<SubgraphSchemas>,
) -> Result<ConnectResponse, BoxError> {
    let context = request.context.clone();
    let schema = subgraph_schemas
        .get(request.service_name.as_ref())
        .ok_or("no schema found for connector service")?;
    let variables = std::mem::take(&mut request.variables.variables);
    request.variables.variables = coerce_variables(&request.operation, variables, schema.schema())?;
    let connector = Arc::new(connector);
    let debug = &context
        .extensions()
        .with_lock(|lock| lock.get::<Arc<Mutex<ConnectorContext>>>().cloned());

    let tasks = make_requests(
        schema.schema(),
        &request.operation,
        &request.variables,
        request.keys.as_ref(),
        &context,
        request.supergraph_request.clone(),
        connector,
        debug,
    )
    .map_err(BoxError::from)?
    .into_iter()
    .map(move |request| {
        let mut connector_request_service = connector_request_service.clone();
        async move {
            connector_request_service.ready().await?;
            connector_request_service.call(request).await
        }
    });

    aggregate_responses(
        futures::future::try_join_all(tasks)
            .await
            .map(|responses| {
                responses
                    .into_iter()
                    .map(|response| response.mapped_response)
                    .collect()
            })?,
        context,
    )
    .map_err(BoxError::from)
}

/// The pre-built [`ConnectorService`] stack for each connector, keyed by the connector's
/// service name. Stacks are built once; [`Self::get`] hands out cheap clones.
#[derive(Clone)]
pub(crate) struct ConnectorServices {
    pub(crate) connectors_by_service_name: Arc<IndexMap<Arc<str>, Connector>>,
    pub(crate) _connect_spec_version_instrument: Option<ObservableGauge<u64>>,
    pub(crate) _connect_stream_mode_instrument: Option<ObservableGauge<u64>>,
    pub(crate) _connector_subscriptions_instrument: Option<ObservableGauge<u64>>,
    pub(crate) _connect_mcp_instrument: Option<ObservableGauge<u64>>,
    /// Pre-built services for each connector.
    pub(crate) services: Arc<
        HashMap<String, UnconstrainedBuffer<ConnectRequest, BoxFuture<'static, ServiceResult>>>,
    >,
}

impl ConnectorServices {
    #[cfg(test)]
    pub(crate) fn empty(schema: Arc<Schema>) -> Self {
        Self {
            connectors_by_service_name: Default::default(),
            _connect_spec_version_instrument: connect_spec_version_instrument(
                schema.connectors.as_ref(),
            ),
            _connect_stream_mode_instrument: connect_stream_mode_instrument(
                schema.connectors.as_ref(),
            ),
            _connector_subscriptions_instrument: connector_subscriptions_instrument(&schema),
            _connect_mcp_instrument: connect_mcp_instrument(schema.connectors.as_ref()),
            services: Default::default(),
        }
    }

    /// Retrieves the pre-built [`ConnectorService`] stack for `service_name`, or `None` if
    /// no connector is registered under that name.
    ///
    /// The returned service is a clone of a stack built once, so this is a cheap
    /// retrieval rather than a construction.
    pub(crate) fn get(&self, service_name: &str) -> Option<BoxCloneService> {
        self.services
            .get(service_name)
            .map(|svc| svc.clone().boxed_clone())
    }
}
