use std::sync::Arc;

use bytes::Bytes;
use futures::future::BoxFuture;
use http::StatusCode;
use http_body_util::BodyExt as _;
use itertools::Itertools;
use tokio::sync::oneshot;
use tower::BoxError;
use tower::Service as _;
use tower::ServiceExt as _;
use tracing::instrument;

use crate::Context;
use crate::error::FetchError;
use crate::error::SubgraphBatchingError;
use crate::graphql;
use crate::plugins::batching::config::BatchingMode;
use crate::plugins::batching::metrics::BatchMetrics;
use crate::plugins::batching::metrics::BatchSource;
use crate::plugins::batching::state::BatchQuery;
use crate::plugins::batching::state::BatchQueryInfo;
use crate::plugins::batching::state::RequestBatchMember;
use crate::services::http::HttpRequest;
use crate::services::http::HttpResponse;
use crate::services::router;
use crate::services::router::body::RouterBody;

/// Layer type for [`BatchingPlugin::join_batch_requests_layer`].
///
/// [`BatchingPlugin::join_batch_requests_layer`]: super::BatchingPlugin::join_batch_requests_layer
//
// This layer works together with the `batching::state::Batch` structure, which calls back into the
// `process_batches` function declared in this file, and that's where eventually the inner service
// is called.
#[derive(Clone)]
pub(crate) struct JoinBatchRequestsLayer {
    subgraph_name: Arc<str>,
    metrics: Arc<BatchMetrics>,
}

impl JoinBatchRequestsLayer {
    /// Create a layer that joins batch requests into a single request per subgraph.
    ///
    /// The subgraph name must be passed in so requests for the same subgraph can be identified.
    pub(crate) fn new(subgraph_name: impl Into<Arc<str>>) -> Self {
        let subgraph_name = subgraph_name.into();
        Self {
            metrics: Arc::new(BatchMetrics::new()),
            subgraph_name,
        }
    }
}

impl<S> tower::Layer<S> for JoinBatchRequestsLayer {
    type Service = JoinBatchRequestsService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        JoinBatchRequestsService {
            inner,
            subgraph_name: self.subgraph_name.clone(),
            metrics: self.metrics.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct JoinBatchRequestsService<S> {
    inner: S,
    subgraph_name: Arc<str>,
    metrics: Arc<BatchMetrics>,
}

impl<S> tower::Service<HttpRequest> for JoinBatchRequestsService<S>
where
    S: tower::Service<HttpRequest, Response = HttpResponse, Error = BoxError>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    type Response = HttpResponse;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, mut req: HttpRequest) -> Self::Future {
        let member = req
            .http_request
            .extensions_mut()
            .remove::<RequestBatchMember>();
        let query = match &member {
            Some(member) => member.query().cloned(),
            None => BatchQuery::joined_by(&req.context, &self.subgraph_name),
        };
        let Some(query) = query else {
            return Box::pin(self.inner.call(req));
        };

        let inner = self.inner.clone();
        // We'll send this readied, type-erased inner service to the batching worker.
        // Only one of the inner services will actually be called
        let inner = std::mem::replace(&mut self.inner, inner).boxed_clone();
        let subgraph_name = self.subgraph_name.clone();
        let metrics = self.metrics.clone();

        Box::pin(async move {
            let response_rx = query
                .signal_progress(subgraph_name.clone(), inner, req, metrics)
                .await?;

            response_rx
                .await
                .map_err(|err| FetchError::SubrequestBatchingError {
                    service: subgraph_name.to_string(),
                    reason: format!("tx receive failed: {err}"),
                })?
        })
    }
}

/// A batch of requests that we'll send to a subgraph (...as a single batch request).
struct SubgraphBatchRequest {
    http_client: crate::services::http::BoxCloneService,
    contexts: Vec<Context>,
    request: http::Request<RouterBody>,
    txs: Vec<oneshot::Sender<Result<HttpResponse, BoxError>>>,
    metrics: Arc<BatchMetrics>,
}

// Assemble a single batch request to a subgraph
async fn assemble_batch(
    batch_queries: Vec<BatchQueryInfo>,
) -> Result<SubgraphBatchRequest, BoxError> {
    let mut txs = Vec::with_capacity(batch_queries.len());
    let mut contexts = Vec::with_capacity(batch_queries.len());
    let mut body_streams = Vec::with_capacity(batch_queries.len());

    let mut iter = batch_queries.into_iter();

    let first = iter.next().ok_or(SubgraphBatchingError::RequestsIsEmpty)?;
    let http_client = first.http_client;
    let metrics = first.metrics;
    txs.push(first.sender);
    contexts.push(first.request.context);
    // We'll use the HTTP parts (headers, URI etc) from the first request for the whole batch
    let (parts, first_body) = first.request.http_request.into_parts();
    body_streams.push(first_body);

    for batch_query in iter {
        txs.push(batch_query.sender);
        contexts.push(batch_query.request.context);
        body_streams.push(batch_query.request.http_request.into_body());
    }
    debug_assert_eq!(txs.len(), contexts.len());
    debug_assert_eq!(txs.len(), body_streams.len());

    // Construct the actual byte body of the batched request
    let batch_body = {
        let mut batch_requests = Vec::with_capacity(body_streams.len());
        for body in body_streams {
            let bytes = body
                .collect()
                .await
                .map_err(|err| SubgraphBatchingError::ProcessingFailed(err.to_string()))?
                .to_bytes();
            let request: graphql::Request = serde_json::from_slice(&bytes)
                .map_err(|err| SubgraphBatchingError::ProcessingFailed(err.to_string()))?;
            batch_requests.push(request);
        }

        Bytes::from(
            serde_json::to_vec(&batch_requests)
                .map_err(|err| SubgraphBatchingError::ProcessingFailed(err.to_string()))?,
        )
    };

    // Generate the final request and pass it up
    let request = http::Request::from_parts(parts, router::body::from_bytes(batch_body));
    Ok(SubgraphBatchRequest {
        http_client,
        contexts,
        request,
        txs,
        metrics,
    })
}

/// Process a single subgraph batch request
#[instrument(skip(http_client, contexts, request, metrics))]
async fn process_batch(
    mut http_client: crate::services::http::BoxCloneService,
    service: &str,
    contexts: Vec<Context>,
    request: http::Request<RouterBody>,
    listener_count: usize,
    metrics: &BatchMetrics,
    source: BatchSource,
) -> Result<Vec<HttpResponse>, FetchError> {
    // We need a "representative context" for a batch. We use the first context in our list of
    // contexts
    let batch_context = contexts
        .first()
        .expect("we have at least one context in the batch")
        .clone();
    let service_name = service.to_string();

    // Update our batching metrics (just before we fetch)
    metrics.record_sent(
        &BatchingMode::BatchHttpLink,
        listener_count,
        service,
        source,
    );

    // Perform the actual fetch. If this fails then we didn't manage to make the call at all, so we can't do anything with it.
    tracing::debug!("fetching from subgraph: {service}");
    let (parts, body) = match http_client
        .call(HttpRequest {
            http_request: request,
            context: batch_context.clone(),
        })
        .await
    {
        Ok(response) => {
            let (parts, response_body) = response.http_response.into_parts();
            let body = router::body::into_bytes(response_body)
                .await
                .map_err(|err| FetchError::SubrequestHttpError {
                    status_code: Some(parts.status.as_u16()),
                    service: service_name.clone(),
                    reason: err.to_string(),
                })?;
            (parts, body)
        }
        Err(err) => {
            let err = FetchError::SubrequestHttpError {
                status_code: None,
                service: service_name.clone(),
                reason: err.to_string(),
            };
            let resp = http::Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(err.to_graphql_error(None))
                .map_err(|err| FetchError::SubrequestHttpError {
                    status_code: None,
                    service: service_name.clone(),
                    reason: format!("cannot create the http response from error: {err:?}"),
                })?;
            let (parts, body) = resp.into_parts();
            let body =
                serde_json::to_vec(&body).map_err(|err| FetchError::SubrequestHttpError {
                    status_code: None,
                    service: service_name.clone(),
                    reason: format!("cannot serialize the error: {err:?}"),
                })?;
            (parts, body.into())
        }
    };

    // Mask sensitive response headers once, for reuse in both the telemetry
    // event and the debug log below. Logging the raw `parts` would otherwise
    // leak the very header values this masking redacts.
    let headers_str = crate::services::header_masking::masked_headers_for_log(
        &batch_context,
        crate::services::header_masking::Direction::Response,
        Some(service),
        &parts.headers,
    );

    tracing::debug!(
        "parts status: {:?}, version: {:?}, headers: {headers_str}, body: {body:?}",
        parts.status,
        parts.version,
    );
    let exploded_bodies = split_answers(parts.status, &body, contexts.len())
        .map_err(|reason| FetchError::SubrequestMalformedResponse {
            service: service_name.clone(),
            reason,
        })?
        .into_iter()
        .map(router::body::from_bytes);

    // Build an http Response for each graphql response
    let exploded_responses = exploded_bodies
        .into_iter()
        // We already checked the lengths are equal
        .zip_eq(contexts)
        .map(|(body, context)| {
            http::Response::builder()
                .status(parts.status)
                .version(parts.version)
                .body(body)
                .map(|mut http_response| {
                    *http_response.headers_mut() = parts.headers.clone();
                    // Use the original context for the request to create the response
                    let resp = HttpResponse {
                        http_response,
                        context,
                    };

                    // Avoid `{resp:?}`: SubgraphResponse's derived Debug prints
                    // the response HeaderMap unmasked. Log the non-header parts.
                    tracing::debug!(
                        "built subgraph response for {service}: status={:?}, body={:?}",
                        resp.http_response.status(),
                        resp.http_response.body(),
                    );
                    resp
                })
                .map_err(|e| FetchError::MalformedResponse {
                    reason: e.to_string(),
                })
        })
        .collect::<Result<Vec<_>, _>>();

    match &exploded_responses {
        Ok(responses) => tracing::debug!("built {} subgraph responses", responses.len()),
        Err(error) => tracing::debug!("failed to build subgraph responses: {error}"),
    }
    exploded_responses
}

/// Each request's answer from a batch's `body`. An array with one answer per request is split,
/// whatever the status. Otherwise a failed status, a body that is not JSON, or one without `data`
/// goes to every request whole, so each reports it as it would have on its own. Any other body is
/// malformed, because no request can tell which part of it is its own.
fn split_answers(
    status: http::StatusCode,
    body: &Bytes,
    requests: usize,
) -> Result<Vec<Bytes>, String> {
    let whole = || Ok(vec![body.clone(); requests]);
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return whole();
    };
    match value {
        serde_json::Value::Array(answers) if answers.len() == requests => Ok(answers
            .iter()
            .map(|answer| Bytes::from(serde_json::to_vec(answer).expect("JSON serializes")))
            .collect()),
        _ if !status.is_success() => whole(),
        serde_json::Value::Array(answers) => Err(format!(
            "expected an answer for each of {requests} requests, got {}",
            answers.len()
        )),
        serde_json::Value::Object(ref object)
            if object.get("data").is_none_or(serde_json::Value::is_null) =>
        {
            whole()
        }
        _ => Err(format!(
            "expected an array of {requests} answers, got a single answer"
        )),
    }
}

/// Notify all listeners of a batch query of the results
async fn notify_batch_query(
    service: String,
    senders: Vec<oneshot::Sender<Result<HttpResponse, BoxError>>>,
    responses: Result<Vec<HttpResponse>, FetchError>,
) -> Result<(), BoxError> {
    // Avoid `{responses:#?}`: SubgraphResponse's derived Debug prints the
    // response HeaderMap unmasked. Log the listener count and a result summary.
    match &responses {
        Ok(responses) => tracing::debug!(
            "handling response for service '{service}' with {} listeners: {} responses",
            senders.len(),
            responses.len(),
        ),
        Err(error) => tracing::debug!(
            "handling response for service '{service}' with {} listeners: error: {error}",
            senders.len(),
        ),
    }

    match responses {
        // If we had an error processing the batch, then pipe that error to all of the listeners
        Err(e) => {
            for tx in senders {
                // Try to notify all waiters. If we can't notify an individual sender, then log an error
                // which, unlike failing to notify on success (see below), contains the the entire error
                // response.
                if let Err(log_error) = tx.send(Err(Box::new(e.clone()))).map_err(|_| {
                    FetchError::SubrequestBatchingError {
                        service: service.clone(),
                        reason: format!("tx send failed: {e:?}"),
                    }
                }) {
                    tracing::error!(service, error=%log_error, "failed to notify sender that batch processing failed");
                }
            }
        }

        Ok(rs) => {
            // Before we process our graphql responses, ensure that we have a tx for each
            // response
            if senders.len() != rs.len() {
                return Err(Box::new(FetchError::SubrequestBatchingError {
                    service,
                    reason: format!(
                        "number of txs ({}) is not equal to number of graphql responses ({})",
                        senders.len(),
                        rs.len()
                    ),
                }));
            }

            // We have checked before we started looping that we had a tx for every
            // graphql_response, so zip_eq shouldn't panic.
            // Use the tx to send a graphql_response message to each waiter.
            for (response, sender) in rs.into_iter().zip_eq(senders) {
                if let Err(log_error) = sender
                    .send(Ok(response))
                    // If we fail to notify the waiter that our request succeeded, do not log
                    // out the entire response since this may be substantial and/or contain
                    // PII data. Simply log that the send failed.
                    .map_err(|_error| FetchError::SubrequestBatchingError {
                        service: service.to_string(),
                        reason: "tx send failed".to_string(),
                    })
                {
                    tracing::error!(service, error=%log_error, "failed to notify sender that batch processing succeeded");
                }
            }
        }
    }

    Ok(())
}

struct BatchInfo {
    service: String,
    /// A pre-readied HTTP client service for this subgraph.
    http_client: crate::services::http::BoxCloneService,
    request: http::Request<RouterBody>,
    contexts: Vec<Context>,
    metrics: Arc<BatchMetrics>,
}

type BatchResult = (
    BatchInfo,
    Vec<oneshot::Sender<Result<HttpResponse, BoxError>>>,
);

/// Collect all batch requests and process them concurrently
///
/// # Panics
/// The HTTP client services inside the svc_map must already be readied: otherwise, it may panic.
#[instrument(skip_all)]
pub(super) async fn process_batches(
    svc_map: Vec<(String, Vec<BatchQueryInfo>)>,
    source: BatchSource,
) -> Result<(), BoxError> {
    // We need to strip out the senders so that we can work with them separately.
    let mut errors = vec![];
    let (info, txs): (Vec<_>, Vec<_>) =
        futures::future::join_all(svc_map.into_iter().map(|(service, requests)| async {
            let SubgraphBatchRequest {
                http_client,
                contexts,
                request,
                txs,
                metrics,
            } = assemble_batch(requests).await?;

            Ok((
                BatchInfo {
                    service,
                    http_client,
                    request,
                    contexts,
                    metrics,
                },
                txs,
            ))
        }))
        .await
        .into_iter()
        .filter_map(|x: Result<BatchResult, BoxError>| x.map_err(|e| errors.push(e)).ok())
        .unzip();

    // If errors isn't empty, then process_batches cannot proceed. Let's log out the errors and
    // return
    if !errors.is_empty() {
        for error in errors {
            tracing::error!("assembling batch failed: {error}");
        }
        return Err(SubgraphBatchingError::ProcessingFailed(
            "assembling batches failed".to_string(),
        )
        .into());
    }
    // It is not ok to panic if the length of the txs and info do not match. Let's make sure they
    // do
    if txs.len() != info.len() {
        return Err(SubgraphBatchingError::ProcessingFailed(
            "length of txs and info are not equal".to_string(),
        )
        .into());
    }
    let batch_futures = info.into_iter().zip_eq(txs).map(
        |(
            BatchInfo {
                service,
                http_client,
                request,
                contexts,
                metrics,
            },
            senders,
        )| async move {
            let listener_count = senders.len();
            let batch_result = process_batch(
                http_client,
                &service,
                contexts,
                request,
                listener_count,
                &metrics,
                source,
            )
            .await;

            notify_batch_query(service, senders, batch_result).await
        },
    );

    futures::future::try_join_all(batch_futures).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use futures::future::join_all;
    use rstest::rstest;
    use tower::BoxError;
    use tower::Service as _;
    use tower::ServiceBuilder;
    use tower::ServiceExt as _;

    use super::JoinBatchRequestsLayer;
    use crate::Context;
    use crate::configuration::subgraph::SubgraphConfiguration;
    use crate::error::FetchError;
    use crate::graphql;
    use crate::metrics::FutureMetricsExt as _;
    use crate::plugins::batching::config::BatchingConfig;
    use crate::plugins::batching::config::CommonBatchingConfig;
    use crate::plugins::batching::metrics::BatchSource;
    use crate::plugins::batching::state::Batch;
    use crate::services::http::HttpRequest;
    use crate::services::http::HttpResponse;
    use crate::services::router::body;
    use crate::spec::QueryHash;

    fn graphql_request(query: &str, context: Context) -> HttpRequest {
        let gql_request = graphql::Request::fake_builder().query(query).build();
        let body = body::from_bytes(serde_json::to_vec(&gql_request).unwrap());
        HttpRequest {
            http_request: http::Request::builder().body(body).unwrap(),
            context,
        }
    }

    /// Set up all the required context for a subgraph batch query
    async fn context_for_batch_index(batch: &Arc<Batch>, index: usize) -> Context {
        // This gives us the same query hash every time, but as long as we only use one query each
        // time, that's okay. The hashes identify nodes in a query plan, not individual requests in
        // the batch.
        let query_hash = Arc::new(QueryHash::default());
        let query = Batch::query_for_index(batch.clone(), index).unwrap();
        query
            .set_query_hashes(vec![query_hash.clone()])
            .await
            .unwrap();

        // Subgraph batching on for all subgraphs
        let config = BatchingConfig {
            enabled: true,
            subgraph: Some(SubgraphConfiguration {
                all: CommonBatchingConfig { enabled: true },
                subgraphs: HashMap::new(),
            }),
            ..Default::default()
        };

        let context = Context::new();
        context.extensions().with_lock(|lock| {
            lock.insert(Arc::new(config));
            lock.insert(query);
            lock.insert(query_hash);
        });
        context
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_passes_through_unbatched_requests() {
        let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();

        let driver = tokio::task::spawn(async move {
            let (request, responder) = handle.next_request().await.unwrap();
            let body = body::into_bytes(request.http_request.into_body())
                .await
                .unwrap();
            let gql_request: graphql::Request = serde_json::from_slice(&body).unwrap();
            assert_eq!(gql_request.query.as_deref(), Some("{ passthrough }"));

            let data = serde_json_bytes::json!({ "passthrough": true });
            let response_body = body::from_bytes(
                serde_json::to_vec(&graphql::Response::builder().data(data).build()).unwrap(),
            );
            responder.send_response(HttpResponse {
                http_response: http::Response::builder().body(response_body).unwrap(),
                context: request.context,
            });
        });

        let mut service = ServiceBuilder::new()
            .layer(JoinBatchRequestsLayer::new("test_subgraph"))
            .service(mock);

        // Without a `BatchQuery` extension, the request must go straight to the inner service
        let request = graphql_request("{ passthrough }", Context::new());
        let response = service.ready().await.unwrap().call(request).await.unwrap();

        let body = body::into_bytes(response.http_response.into_body())
            .await
            .unwrap();
        let response: graphql::Response = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            response.data,
            Some(serde_json_bytes::json!({ "passthrough": true }))
        );

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_merges_batched_requests() {
        let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();

        let batch = Arc::new(Batch::spawn_handler(3, BatchSource::Client));
        let mut requests = Vec::with_capacity(3);
        for index in 0..3 {
            let context = context_for_batch_index(&batch, index).await;
            requests.push(graphql_request(&format!("{{ slot{index} }}"), context));
        }

        let driver = tokio::task::spawn(async move {
            let (request, responder) = handle.next_request().await.unwrap();
            let body = body::into_bytes(request.http_request.into_body())
                .await
                .unwrap();
            let merged: Vec<graphql::Request> = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                merged.iter().map(|r| r.query.clone()).collect::<Vec<_>>(),
                (0..3)
                    .map(|index| Some(format!("{{ slot{index} }}")))
                    .collect::<Vec<_>>()
            );

            let response_body = body::from_bytes(
                r#"[{"data":{"slot0":0}},{"data":{"slot1":1}},{"data":{"slot2":2}}]"#,
            );
            responder.send_response(HttpResponse {
                http_response: http::Response::builder().body(response_body).unwrap(),
                context: request.context,
            });
        });

        let service = ServiceBuilder::new()
            .layer(JoinBatchRequestsLayer::new("test_subgraph"))
            .service(mock);

        let futures = requests.into_iter().map(|request| {
            let mut service = service.clone();
            async move { service.ready().await.unwrap().call(request).await.unwrap() }
        });
        let responses = join_all(futures).await;

        for (index, response) in responses.into_iter().enumerate() {
            let body = body::into_bytes(response.http_response.into_body())
                .await
                .unwrap();
            let response: graphql::Response = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                response.data,
                Some(serde_json_bytes::json!({ format!("slot{index}"): index }))
            );
        }

        crate::plugin::test::await_mock_driver(driver).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_records_batch_metrics() {
        async {
            let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();

            let batch = Arc::new(Batch::spawn_handler(3, BatchSource::Client));
            let mut requests = Vec::with_capacity(3);
            for index in 0..3 {
                let context = context_for_batch_index(&batch, index).await;
                requests.push(graphql_request(&format!("{{ slot{index} }}"), context));
            }

            let driver = tokio::task::spawn(async move {
                let (request, responder) = handle.next_request().await.unwrap();
                let response_body = body::from_bytes(
                    r#"[{"data":{"slot0":0}},{"data":{"slot1":1}},{"data":{"slot2":2}}]"#,
                );
                responder.send_response(HttpResponse {
                    http_response: http::Response::builder().body(response_body).unwrap(),
                    context: request.context,
                });
            });

            let service = ServiceBuilder::new()
                .layer(JoinBatchRequestsLayer::new("test_subgraph"))
                .service(mock);

            let futures = requests.into_iter().map(|request| {
                let mut service = service.clone();
                async move { service.ready().await.unwrap().call(request).await.unwrap() }
            });
            join_all(futures).await;
            crate::plugin::test::await_mock_driver(driver).await;

            assert_histogram_sum!(
                "apollo.router.operations.batching.size",
                3,
                "mode" = "batch_http_link",
                "subgraph" = "test_subgraph",
                "source" = "client"
            );
            assert_counter!(
                "apollo.router.operations.batching",
                1,
                "mode" = "batch_http_link",
                "subgraph" = "test_subgraph",
                "source" = "client"
            );
        }
        .with_metrics()
        .await;
    }

    /// Sends a batch of three requests that the subgraph answers with `status` and `answer`, and
    /// returns each request's result.
    async fn answer_batch_with(
        status: u16,
        answer: &'static str,
    ) -> Vec<Result<HttpResponse, BoxError>> {
        let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();

        let batch = Arc::new(Batch::spawn_handler(3, BatchSource::Client));
        let mut requests = Vec::with_capacity(3);
        for index in 0..3 {
            let context = context_for_batch_index(&batch, index).await;
            requests.push(graphql_request(&format!("{{ slot{index} }}"), context));
        }

        let driver = tokio::task::spawn(async move {
            let (request, responder) = handle.next_request().await.unwrap();
            responder.send_response(HttpResponse {
                http_response: http::Response::builder()
                    .status(status)
                    .body(body::from_bytes(answer))
                    .unwrap(),
                context: request.context,
            });
        });

        let service = ServiceBuilder::new()
            .layer(JoinBatchRequestsLayer::new("test_subgraph"))
            .service(mock);

        let futures = requests.into_iter().map(|request| {
            let mut service = service.clone();
            async move { service.ready().await.unwrap().call(request).await }
        });
        let results = join_all(futures).await;
        crate::plugin::test::await_mock_driver(driver).await;
        results
    }

    #[rstest]
    #[case::invalid_shape(200, r#"{"not":"an array"}"#)]
    #[case::errors_only(200, r#"{"errors":[{"message":"denied"}]}"#)]
    #[case::not_json(200, "unavailable")]
    #[case::rejected_wrong_length(400, r#"[{"errors":[]},{"errors":[]}]"#)]
    #[case::rejected_one_answer(400, r#"{"data":{"slot0":0}}"#)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_for_no_request_reaches_each_request_whole(
        #[case] status: u16,
        #[case] answer: &'static str,
    ) {
        for result in answer_batch_with(status, answer).await {
            let response = result.expect("a response");
            let body = body::into_bytes(response.http_response.into_body())
                .await
                .expect("a body");
            assert_eq!(body, answer.as_bytes());
        }
    }

    #[rstest]
    #[case::wrong_length(r#"[{"data":{"slot0":0}},{"data":{"slot1":1}}]"#)]
    #[case::one_answer(r#"{"data":{"slot0":0}}"#)]
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_for_some_requests_fails_each_request(#[case] answer: &'static str) {
        for result in answer_batch_with(200, answer).await {
            let error = result.err().expect("a malformed answer");
            assert!(
                matches!(
                    error.downcast_ref::<FetchError>(),
                    Some(FetchError::SubrequestMalformedResponse { .. })
                ),
                "{error}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_answer_for_each_request_is_split() {
        let answer = r#"[{"errors":[{"message":"denied 0"}]},{"errors":[{"message":"denied 1"}]},{"errors":[{"message":"denied 2"}]}]"#;
        for (index, result) in answer_batch_with(400, answer).await.into_iter().enumerate() {
            let response = result.expect("a response");
            assert_eq!(response.http_response.status(), 400);
            let body = body::into_bytes(response.http_response.into_body())
                .await
                .expect("a body");
            assert_eq!(
                body,
                format!(r#"{{"errors":[{{"message":"denied {index}"}}]}}"#).as_bytes()
            );
        }
    }
}
