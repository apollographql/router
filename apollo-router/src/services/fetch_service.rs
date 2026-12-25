//! Tower fetcher for fetch node execution.

use std::collections::HashSet;
use std::sync::Arc;
use std::task::Poll;

use futures::future::BoxFuture;
use serde_json_bytes::Value;
use tower::BoxError;
use tower::ServiceExt;
use tracing::Instrument;
use tracing::instrument::Instrumented;

use super::ConnectRequest;
use super::FetchRequest;
use super::SubgraphRequest;
use super::connector_service::ConnectorServices;
use super::fetch::AddSubgraphNameExt;
use crate::configuration::HoistOrphanErrors;
use crate::configuration::subgraph::SubgraphConfiguration;
use crate::error::FetchError;
use crate::graphql::Request as GraphQLRequest;
use crate::http_ext;
use crate::json_ext::Object;
use crate::json_ext::Path;
use crate::json_ext::ValueExt;
use crate::plugins::batching::BatchQuery;
use crate::plugins::batching::RequestBatchMember;
use crate::plugins::connectors::declared_errors::ConnectorDeclaredErrors;
use crate::plugins::subscription::SubscriptionConfig;
use crate::plugins::subscription::fetch_service_handle_subscription;
use crate::query_planner::FETCH_SPAN_NAME;
use crate::query_planner::batch_operation::BatchMember;
use crate::query_planner::fetch::FetchNode;
use crate::query_planner::fetch::blamed_fetches;
use crate::query_planner::fetch::expand_flattened_errors;
use crate::query_planner::fetch::send_to_subgraph;
use crate::query_planner::fetch::split_response;
use crate::query_planner::log::SubfetchTrace;
use crate::services::FetchResponse;
use crate::services::SubgraphServices;
use crate::services::fetch::ErrorMapping;
use crate::services::fetch::FetchWithVariables;
use crate::services::fetch::Request;
use crate::spec::Schema;

/// The fetch service delegates to either the subgraph service or connector service depending
/// on whether connectors are present in the subgraph.
#[derive(Clone)]
pub(crate) struct FetchService {
    pub(crate) subgraph_services: Arc<SubgraphServices>,
    pub(crate) schema: Arc<Schema>,
    pub(crate) _subscription_config: Option<SubscriptionConfig>, // TODO: add subscription support to FetchService
    pub(crate) connector_services: Arc<ConnectorServices>,
    pub(crate) hoist_orphan_errors: Arc<SubgraphConfiguration<HoistOrphanErrors>>,
    /// Subgraphs that take batches of requests.
    request_batches: Arc<HashSet<String>>,
}

impl FetchService {
    pub(crate) fn new(
        schema: Arc<Schema>,
        subgraph_services: Arc<SubgraphServices>,
        connector_services: Arc<ConnectorServices>,
        subscription_config: Option<SubscriptionConfig>,
        hoist_orphan_errors: Arc<SubgraphConfiguration<HoistOrphanErrors>>,
    ) -> Self {
        Self {
            subgraph_services,
            schema,
            _subscription_config: subscription_config,
            connector_services,
            hoist_orphan_errors,
            request_batches: Default::default(),
        }
    }

    /// Fetches a plan sends together to one of `subgraphs` go out as a batch of requests, each
    /// fetch in its own operation.
    pub(crate) fn with_request_batches(mut self, subgraphs: HashSet<String>) -> Self {
        self.request_batches = Arc::new(subgraphs);
        self
    }
}

impl tower::Service<Request> for FetchService {
    type Response = FetchResponse;
    type Error = BoxError;
    type Future = Instrumented<BoxFuture<'static, Result<Self::Response, Self::Error>>>;

    fn poll_ready(&mut self, _cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: Request) -> Self::Future {
        match request {
            Request::Fetch(request) => self.handle_fetch(request),
            Request::Subscription(request) => fetch_service_handle_subscription(
                self.schema.clone(),
                self.subgraph_services.clone(),
                self.connector_services.clone(),
                request,
            ),
        }
    }
}

impl FetchService {
    fn handle_fetch(
        &mut self,
        request: FetchRequest,
    ) -> <FetchService as tower::Service<Request>>::Future {
        let service_name = request.fetches[0].fetch_node.service_name.clone();
        let fetch_time_offset = request.context.created_at.elapsed().as_nanos() as i64;
        let hoist_orphan_errors = self.hoist_orphan_errors.get(&service_name).enabled;

        if let Some(connector) = self
            .connector_services
            .connectors_by_service_name
            .get(service_name.as_ref())
        {
            Self::fetch_with_connector_service(
                self.schema.clone(),
                self.connector_services.clone(),
                connector.id.subgraph_name.clone(),
                request,
                hoist_orphan_errors,
            )
            .instrument(tracing::info_span!(
                FETCH_SPAN_NAME,
                "otel.kind" = "INTERNAL",
                "apollo.subgraph.name" = connector.id.subgraph_name,
                "apollo_private.sent_time_offset" = fetch_time_offset
            ))
        } else if request.fetches.len() > 1
            && self.request_batches.contains(service_name.as_ref())
            // A request of a client's batch already joins that batch's requests to the subgraph.
            && BatchQuery::joined_by(&request.context, &service_name).is_none()
        {
            Self::fetch_as_request_batch(
                self.schema.clone(),
                self.subgraph_services.clone(),
                request,
                hoist_orphan_errors,
            )
            .instrument(tracing::info_span!(
                FETCH_SPAN_NAME,
                "otel.kind" = "INTERNAL",
                "apollo.subgraph.name" = service_name.as_ref(),
                "apollo_private.sent_time_offset" = fetch_time_offset
            ))
        } else {
            Self::fetch_with_subgraph_service(
                self.schema.clone(),
                self.subgraph_services.clone(),
                request,
                hoist_orphan_errors,
                None,
            )
            .instrument(tracing::info_span!(
                FETCH_SPAN_NAME,
                "otel.kind" = "INTERNAL",
                "apollo.subgraph.name" = service_name.as_ref(),
                "apollo_private.sent_time_offset" = fetch_time_offset
            ))
        }
    }

    /// Connectors take one fetch per request, so fetches a plan put together go out one at a time.
    fn fetch_each_with_connector_service(
        schema: Arc<Schema>,
        connector_services: Arc<ConnectorServices>,
        subgraph_name: String,
        request: FetchRequest,
        hoist_orphan_errors: bool,
    ) -> BoxFuture<'static, Result<FetchResponse, BoxError>> {
        let FetchRequest {
            fetches,
            supergraph_request,
            context,
            is_deferred,
        } = request;
        let responses: Vec<_> = fetches
            .into_iter()
            .map(|fetch| {
                Self::fetch_with_connector_service(
                    schema.clone(),
                    connector_services.clone(),
                    subgraph_name.clone(),
                    FetchRequest {
                        fetches: vec![fetch],
                        supergraph_request: supergraph_request.clone(),
                        context: context.clone(),
                        is_deferred,
                    },
                    hoist_orphan_errors,
                )
            })
            .collect();
        Box::pin(async move {
            let mut value = Value::default();
            let mut errors = Vec::new();
            for response in futures::future::join_all(responses).await {
                let (fetched, fetch_errors) = response?;
                value.type_aware_deep_merge(fetched, &schema);
                errors.extend(fetch_errors);
            }
            Ok((value, errors))
        })
    }

    fn fetch_with_connector_service(
        schema: Arc<Schema>,
        connector_services: Arc<ConnectorServices>,
        subgraph_name: String,
        request: FetchRequest,
        hoist_orphan_errors: bool,
    ) -> BoxFuture<'static, Result<FetchResponse, BoxError>> {
        if request.fetches.len() > 1 {
            return Self::fetch_each_with_connector_service(
                schema,
                connector_services,
                subgraph_name,
                request,
                hoist_orphan_errors,
            );
        }
        let FetchRequest {
            fetches,
            supergraph_request,
            context,
            ..
        } = request;
        let Ok([fetch]) = <[FetchWithVariables; 1]>::try_from(fetches) else {
            return Box::pin(std::future::ready(Err(
                "a connector request has no fetch to send".into(),
            )));
        };
        let FetchWithVariables {
            fetch_node,
            variables,
            mut paths,
            ..
        } = fetch;
        let current_dir = paths.swap_remove(0);

        let paths = variables.inverted_paths.clone();
        let operation = fetch_node.operation.as_parsed().cloned();
        let declared_errors_context = context.clone();

        Box::pin(async move {
            // A connector that can't be called is reported like one that failed, at each of the
            // fetch's paths.
            let response = async {
                let connector = schema
                    .connectors
                    .as_ref()
                    .and_then(|c| c.by_service_name.get(&fetch_node.service_name))
                    .ok_or("no connector found for service")?;
                let keys = connector.resolvable_key(schema.supergraph_schema())?;
                connector_services
                    .get(&fetch_node.service_name)
                    .expect(
                        "we already checked that the connector exists for this service name; qed",
                    )
                    .oneshot(
                        ConnectRequest::builder()
                            .service_name(fetch_node.service_name.clone())
                            .context(context)
                            .operation(operation?)
                            .supergraph_request(supergraph_request)
                            .variables(variables)
                            .and_keys(keys)
                            .build(),
                    )
                    .await
            }
            .await
            .map_to_graphql_error(subgraph_name.clone(), &current_dir)
            .with_subgraph_name(subgraph_name.as_str());
            let (_parts, response) = match response {
                Err(e) => {
                    return Ok((Value::default(), expand_flattened_errors(vec![e], &paths)));
                }
                Ok(res) => res.response.into_parts(),
            };

            let (value, mut errors) = fetch_node.response_at_path(
                &schema,
                &current_dir,
                &paths,
                response,
                hoist_orphan_errors,
            );

            // Errors a mapping declared with `->withError` are not execution
            // errors. The fields they describe resolved. So they belong under
            // the response's `extensions`, not in `errors`, and this is where
            // they leave. It happens here rather than earlier because
            // `response_at_path` has just given them client-resolvable paths.
            ConnectorDeclaredErrors::take_marked(&declared_errors_context, &mut errors);

            Ok((value, expand_flattened_errors(errors, &paths)))
        })
    }

    /// Each fetch goes through the subgraph's plugins on its own, and the HTTP client sends the
    /// ones that reach it as one batch of requests.
    fn fetch_as_request_batch(
        schema: Arc<Schema>,
        subgraph_services: Arc<SubgraphServices>,
        request: FetchRequest,
        hoist_orphan_errors: bool,
    ) -> BoxFuture<'static, Result<FetchResponse, BoxError>> {
        let FetchRequest {
            fetches,
            supergraph_request,
            context,
            is_deferred,
        } = request;
        let members = RequestBatchMember::batch(fetches.len());
        let responses: Vec<_> = fetches
            .into_iter()
            .zip(members)
            .map(|(fetch, member)| {
                Self::fetch_with_subgraph_service(
                    schema.clone(),
                    subgraph_services.clone(),
                    FetchRequest {
                        fetches: vec![fetch],
                        supergraph_request: supergraph_request.clone(),
                        context: context.clone(),
                        is_deferred,
                    },
                    hoist_orphan_errors,
                    Some(member),
                )
            })
            .collect();
        Box::pin(async move {
            let mut value = Value::default();
            let mut errors = Vec::new();
            for response in futures::future::join_all(responses).await {
                let (fetched, fetch_errors) = response?;
                value.type_aware_deep_merge(fetched, &schema);
                errors.extend(fetch_errors);
            }
            Ok((value, errors))
        })
    }

    fn fetch_with_subgraph_service(
        schema: Arc<Schema>,
        subgraph_services: Arc<SubgraphServices>,
        request: FetchRequest,
        hoist_orphan_errors: bool,
        member: Option<RequestBatchMember>,
    ) -> BoxFuture<'static, Result<FetchResponse, BoxError>> {
        let FetchRequest {
            mut fetches,
            supergraph_request,
            context,
            is_deferred,
        } = request;
        let retry_request = (supergraph_request.clone(), context.clone());

        let first = &fetches[0].fetch_node;
        let service_name = first.service_name.clone();
        let uri = schema
            .subgraph_url(service_name.as_ref())
            .unwrap_or_else(|| {
                panic!("schema uri for subgraph '{service_name}' should already have been checked")
            })
            .clone();
        let service = subgraph_services
            .get(&service_name)
            .expect("we already checked that the service exists during planning; qed");

        let mut subgraph_request = SubgraphRequest::builder()
            .supergraph_request(supergraph_request)
            .subgraph_request(
                http_ext::Request::builder()
                    .method(http::Method::POST)
                    .uri(uri)
                    .body(GraphQLRequest::default())
                    .build()
                    .expect("it won't fail because the url is correct and already checked; qed"),
            )
            .subgraph_name(service_name.to_string())
            .operation_kind(first.operation_kind)
            .context(context)
            .build();
        // Renamed at the boundary: the walker carries `is_deferred` as a property
        // of the fetch; on the subgraph request it's `is_deferred_fetch` to make
        // clear that it describes *this* fetch (not a query-level flag).
        subgraph_request.is_deferred_fetch = is_deferred;
        match fetches.as_mut_slice() {
            [fetch] => {
                use_own_operation(&mut subgraph_request, fetch);
                if let Some(member) = member {
                    subgraph_request
                        .subgraph_request
                        .extensions_mut()
                        .insert(member);
                }
            }
            fetches => {
                let mut variables = Object::new();
                // Each fetch keeps its variables in case it goes out again without a batch-mate
                // that failed.
                for fetch in fetches.iter() {
                    for (name, value) in &fetch.variables.variables {
                        let name = fetch
                            .shared_variable(name.as_str())
                            .map_or_else(|| name.clone(), |shared| shared.as_ref().into());
                        variables.insert(name, value.clone());
                    }
                }
                let sent = subgraph_request.send_fetches(
                    fetches
                        .iter()
                        .filter_map(|fetch| fetch.batch_member.clone())
                        .collect(),
                    variables,
                );
                if let Err(reason) = sent {
                    let error = FetchError::SubrequestHttpError {
                        status_code: None,
                        service: service_name.to_string(),
                        reason: reason.to_string(),
                    }
                    .to_graphql_error(None);
                    let errors = fetches
                        .iter()
                        .flat_map(|fetch| fetch.failure(&error))
                        .collect();
                    return Box::pin(std::future::ready(Ok((Value::default(), errors))));
                }
            }
        }

        let body = subgraph_request.subgraph_request.body();
        let subfetch_trace =
            SubfetchTrace::capture(body.query.as_deref().unwrap_or_default(), &body.variables);
        Box::pin(async move {
            let response = match send_to_subgraph(
                service,
                subgraph_request,
                &service_name,
                &Path::default(),
                subfetch_trace.as_ref(),
            )
            .await
            {
                Ok(response) => response,
                Err(error) => {
                    let errors = fetches.iter().flat_map(|fetch| fetch.failure(&error));
                    return Ok((Value::default(), errors.collect()));
                }
            };
            let Some(blamed) = blamed_fetches(&fetches, &response) else {
                // A fetch sent alone goes out in its own operation.
                let shared = fetches.len() > 1;
                return Ok(merge_responses(
                    &schema,
                    &fetches,
                    response,
                    shared,
                    hoist_orphan_errors,
                ));
            };
            // A failed member nulls the data of the whole response, so the others go out again
            // for the data they would have had on their own. An error on a nullable field does
            // not null the response, so when several members have errors each goes out alone to
            // learn whether it was the one that did. One member with errors is the one that did.
            let (mut failed, unaffected): (Vec<_>, Vec<_>) = fetches
                .into_iter()
                .zip(blamed)
                .partition(|(_, blamed)| *blamed);
            let mut resent: Vec<Vec<FetchWithVariables>> = Vec::new();
            if !unaffected.is_empty() {
                resent.push(unaffected.into_iter().map(|(fetch, _)| fetch).collect());
            }
            let (mut value, mut errors) = if let [_] = failed.as_slice() {
                let failed: Vec<_> = failed.drain(..).map(|(fetch, _)| fetch).collect();
                merge_responses(&schema, &failed, response, true, hoist_orphan_errors)
            } else {
                resent.extend(failed.into_iter().map(|(fetch, _)| vec![fetch]));
                (Value::default(), Vec::new())
            };
            let (supergraph_request, context) = retry_request;
            let retries = resent.into_iter().map(|fetches| {
                Self::fetch_with_subgraph_service(
                    schema.clone(),
                    subgraph_services.clone(),
                    FetchRequest {
                        fetches,
                        supergraph_request: supergraph_request.clone(),
                        context: context.clone(),
                        is_deferred,
                    },
                    hoist_orphan_errors,
                    None,
                )
            });
            for retried in futures::future::join_all(retries).await {
                let (retried_value, retried_errors) = retried?;
                value.type_aware_deep_merge(retried_value, &schema);
                errors.extend(retried_errors);
            }
            Ok((value, errors))
        })
    }
}

/// The data and errors of `fetches` from the response they were sent together for.
fn merge_responses(
    schema: &Schema,
    fetches: &[FetchWithVariables],
    response: crate::graphql::Response,
    shared: bool,
    hoist_orphan_errors: bool,
) -> (Value, Vec<crate::graphql::Error>) {
    let mut value = Value::default();
    let mut errors = Vec::new();
    // A member's context groups each get the errors that name no entity. The member on
    // its own would report each of those once at a path, so its later groups don't
    // repeat one an earlier group reported there.
    let mut member: Option<&BatchMember> = None;
    let mut reported_by_member = HashSet::new();
    for (fetch, response) in fetches
        .iter()
        .zip(split_response(fetches, response, shared))
    {
        let (fetched, fetch_errors) = fetch.merge_response(schema, response, hoist_orphan_errors);
        value.type_aware_deep_merge(fetched, schema);
        let this_member = fetch.batch_member.as_deref();
        let same_member = this_member
            .zip(member)
            .is_some_and(|(this, last)| this.same_member(last));
        if !same_member {
            member = this_member;
            reported_by_member.clear();
        }
        let fetch_errors: Vec<_> = fetch_errors
            .into_iter()
            .filter(|error| !reported_by_member.contains(&(error.apollo_id(), error.path.clone())))
            .collect();
        reported_by_member.extend(
            fetch_errors
                .iter()
                .map(|error| (error.apollo_id(), error.path.clone())),
        );
        errors.extend(fetch_errors);
    }
    (value, errors)
}

/// Makes `subgraph_request` the request for `fetch` alone, in its own operation.
fn use_own_operation(subgraph_request: &mut SubgraphRequest, fetch: &mut FetchWithVariables) {
    let FetchNode {
        operation,
        operation_name,
        ..
    } = &fetch.fetch_node;
    let body = subgraph_request.subgraph_request.body_mut();
    body.query = Some(operation.as_serialized().to_string());
    body.operation_name = operation_name.as_ref().map(|name| name.to_string());
    body.variables = std::mem::take(&mut fetch.variables.variables);
    subgraph_request.executable_document = operation.as_parsed().ok().cloned();
    subgraph_request.query_hash = fetch.fetch_node.schema_aware_hash.clone();
    subgraph_request.authorization = fetch.fetch_node.authorization.clone();
}

#[cfg(test)]
mod tests;
