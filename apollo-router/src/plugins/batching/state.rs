//! Various utility functions and core structures used to implement batching support within
//! the router.
//!
//! Batching works roughly along these lines:
//! - At the router service, a batch query is split apart into multiple requests.
//! - A single [Batch] structure is created, which is responsible for handling the batch lifecycle.
//! - Each individual request gets a [BatchQuery] extension.
//! - After query planning of each individual request, the [BatchQueryPlanAnalysisLayer] collects
//!   the hashes of the plan nodes that will be executed unconditionally as part of the query plan.
//!   Those query nodes are candidates for being batched up into a single request at the subgraph
//!   side, as they do not depend on other data being fetched first.
//! - [BatchQuery::set_query_hashes] is called with those hashes, to set the expected number of
//!   subgraph requests. The hashes are also used to track successful and unsuccessful responses to
//!   each individual subgraph request.
//! - Once each subgraph request that is part of the batch reaches the subgraph service, instead of
//!   submitting the request to the HTTP client, it calls into [BatchQuery::signal_progress]. This
//!   is how subgraph requests are eventually batched up. When a [BatchQuery] has received all
//!   expected progress calls (per [BatchQuery::set_query_hashes]), that query is considered
//!   "finished".
//! - The [Batch] lifecycle handler receives messages from each [BatchQuery]. Once _all_
//!   [BatchQuery]s are finished, no more messages come in, and this is when the [Batch] lifecycle
//!   handler actually batches up the requests to each subgraph, and sends the batched subgraph
//!   requests to the HTTP client.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use opentelemetry::Context as otelContext;
use opentelemetry::trace::TraceContextExt;
use parking_lot::Mutex as PMutex;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tower::BoxError;
use tracing::Instrument;
use tracing::Span;

use crate::Context;
use crate::error::FetchError;
use crate::error::SubgraphBatchingError;
use crate::plugins::batching::config::BatchingConfig;
use crate::plugins::batching::metrics::BatchMetrics;
use crate::plugins::batching::metrics::BatchSource;
use crate::plugins::telemetry::otel::span_ext::OpenTelemetrySpanExt;
use crate::services::http::HttpRequest;
use crate::services::http::HttpResponse;
use crate::spec::QueryHash;

/// A query that is part of a batch.
/// Note: It's ok to make transient clones of this struct, but *do not* store clones anywhere apart
/// from the single copy in the extensions. The batching co-ordinator relies on the fact that all
/// senders are dropped to know when to finish processing.
#[derive(Clone, Debug)]
pub(crate) struct BatchQuery {
    /// The index of this query relative to the entire batch
    index: usize,

    /// A channel sender for sending updates to the entire batch
    sender: Arc<Mutex<Option<mpsc::Sender<BatchHandlerMessage>>>>,

    /// How many more progress updates are we expecting to send?
    pub(super) remaining: Arc<AtomicUsize>,

    /// Batch to which this BatchQuery belongs
    batch: Arc<Batch>,
}

impl fmt::Display for BatchQuery {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "index: {}, ", self.index)?;
        write!(f, "remaining: {}, ", self.remaining.load(Ordering::Acquire))?;
        write!(f, "sender: {:?}, ", self.sender)?;
        write!(f, "batch: {:?}, ", self.batch)?;
        Ok(())
    }
}

impl BatchQuery {
    /// A query at index 0 of a new batch of one, for tests outside this module.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Batch::query_for_index(Arc::new(Batch::spawn_handler(1, BatchSource::Client)), 0)
            .expect("index 0 exists in a batch of one")
    }

    /// Like [`for_test`](Self::for_test), but still waiting for one fetch, so a fetch to a
    /// subgraph with batching joins it.
    #[cfg(test)]
    pub(crate) fn waiting_for_test() -> Self {
        let query = Self::for_test();
        query.remaining.store(1, Ordering::Release);
        query
    }

    /// The batch query a fetch to `subgraph_name` in this request joins, if it joins one: batching
    /// must be enabled for that subgraph, and the request's batch query must still be waiting for
    /// its fetches.
    pub(crate) fn joined_by(context: &Context, subgraph_name: &str) -> Option<Self> {
        context.extensions().with_lock(|lock| {
            lock.get::<Arc<BatchingConfig>>()
                .filter(|batching| batching.batch_include(subgraph_name))
                .and(lock.get::<BatchQuery>())
                .filter(|query| !query.finished())
                .cloned()
        })
    }

    /// Is this BatchQuery finished?
    pub(super) fn finished(&self) -> bool {
        self.remaining.load(Ordering::Acquire) == 0
    }

    /// Inform the batch of query hashes representing fetches needed by this element of the batch query
    pub(super) async fn set_query_hashes(
        &self,
        query_hashes: Vec<Arc<QueryHash>>,
    ) -> Result<(), BoxError> {
        self.remaining.store(query_hashes.len(), Ordering::Release);

        self.sender
            .lock()
            .await
            .as_ref()
            .ok_or(SubgraphBatchingError::SenderUnavailable)?
            .send(BatchHandlerMessage::Begin {
                index: self.index,
                query_hashes,
            })
            .await
            .map_err(|e| SubgraphBatchingError::ProcessingFailed(e.to_string()))?;
        Ok(())
    }

    /// Signal to the batch handler that this specific batch query has made some progress.
    ///
    /// The returned channel can be awaited to receive the GraphQL response, when ready.
    ///
    /// The HTTP client must be pre-readied.
    pub(super) async fn signal_progress(
        &self,
        subgraph_name: Arc<str>,
        http_client: crate::services::http::BoxCloneService,
        request: HttpRequest,
        metrics: Arc<BatchMetrics>,
    ) -> Result<oneshot::Receiver<Result<HttpResponse, BoxError>>, BoxError> {
        // Create a receiver for this query so that it can eventually get the request meant for it
        let (tx, rx) = oneshot::channel();

        tracing::debug!(
            "index: {}, REMAINING: {}",
            self.index,
            self.remaining.load(Ordering::Acquire)
        );
        self.sender
            .lock()
            .await
            .as_ref()
            .ok_or(SubgraphBatchingError::SenderUnavailable)?
            .send(BatchHandlerMessage::Progress(Box::new(
                BatchHandlerMessageProgress {
                    index: self.index,
                    http_client,
                    request,
                    response_sender: tx,
                    span_context: Span::current().context(),
                    subgraph_name,
                    metrics,
                },
            )))
            .await
            .map_err(|e| SubgraphBatchingError::ProcessingFailed(e.to_string()))?;

        if !self.finished() {
            self.remaining.fetch_sub(1, Ordering::AcqRel);
        }

        // May now be finished
        if self.finished() {
            let mut sender = self.sender.lock().await;
            *sender = None;
        }

        Ok(rx)
    }

    /// Signal to the batch handler that this specific batch query is cancelled
    pub(super) async fn signal_cancelled(&self, reason: String) -> Result<(), BoxError> {
        self.sender
            .lock()
            .await
            .as_ref()
            .ok_or(SubgraphBatchingError::SenderUnavailable)?
            .send(BatchHandlerMessage::Cancel {
                index: self.index,
                reason,
            })
            .await
            .map_err(|e| SubgraphBatchingError::ProcessingFailed(e.to_string()))?;

        if !self.finished() {
            self.remaining.fetch_sub(1, Ordering::AcqRel);
        }

        // May now be finished
        if self.finished() {
            let mut sender = self.sender.lock().await;
            *sender = None;
        }

        Ok(())
    }
}

/// A fetch's place in a batch of requests that a query plan sends together to a subgraph that
/// takes them. It rides on the fetch's HTTP request, since the fetches share their context.
#[derive(Clone, Debug)]
pub(crate) struct RequestBatchMember(BatchQuery);

impl RequestBatchMember {
    /// A place for each of `size` fetches in a new batch of requests.
    pub(crate) fn batch(size: usize) -> Vec<Self> {
        let batch = Arc::new(Batch::spawn_handler(size, BatchSource::QueryPlan));
        (0..size)
            .map(|index| {
                let query = Batch::query_for_index(batch.clone(), index)
                    .expect("each index of a new batch is free");
                // One request goes out for each fetch, so its place is filled once it does.
                query.remaining.store(1, Ordering::Release);
                Self(query)
            })
            .collect()
    }

    /// The batch query this member's request joins, unless the member already sent one: a
    /// request sent again, as APQ does after a miss, goes out alone.
    pub(super) fn query(&self) -> Option<&BatchQuery> {
        (!self.0.finished()).then_some(&self.0)
    }
}

// #[derive(Debug)]
enum BatchHandlerMessage {
    /// Cancel one of the batch items
    Cancel {
        index: usize,
        reason: String,
    },

    Progress(Box<BatchHandlerMessageProgress>),

    /// A query has passed query planning and knows how many fetches are needed
    /// to complete.
    Begin {
        index: usize,
        query_hashes: Vec<Arc<QueryHash>>,
    },
}

/// A query has reached the subgraph service and we should update its state
struct BatchHandlerMessageProgress {
    index: usize,
    http_client: crate::services::http::BoxCloneService,
    request: HttpRequest,
    response_sender: oneshot::Sender<Result<HttpResponse, BoxError>>,
    span_context: otelContext,
    subgraph_name: Arc<str>,
    metrics: Arc<BatchMetrics>,
}

/// Collection of info needed to resolve a batch query
pub(super) struct BatchQueryInfo {
    /// The owning subgraph request
    pub(super) request: HttpRequest,
    pub(super) subgraph_name: Arc<str>,
    pub(super) metrics: Arc<BatchMetrics>,
    pub(super) http_client: crate::services::http::BoxCloneService,
    /// Notifier for the subgraph service handler
    ///
    /// Note: This must be used or else the subgraph request will time out
    pub(super) sender: oneshot::Sender<Result<HttpResponse, BoxError>>,
}

fn get_query_hash(request: &HttpRequest) -> Arc<QueryHash> {
    request.context.extensions().with_lock(|lock| {
        lock.get()
            .cloned()
            .expect("subgraph request must have QueryHash")
    })
}

// TODO: Do we want to generate a UUID for a batch for observability reasons?
// TODO: Do we want to track the size of a batch?
#[derive(Debug)]
pub(super) struct Batch {
    /// A sender channel to communicate with the batching handler
    senders: PMutex<Vec<Option<mpsc::Sender<BatchHandlerMessage>>>>,

    /// The spawned batching handler task handle
    ///
    /// Note: We keep this as a failsafe. If the task doesn't terminate _before_ the batch is
    /// dropped, then we will abort() the task on drop.
    spawn_handle: JoinHandle<Result<(), BoxError>>,

    /// What is the size (number of input operations) of the batch?
    #[allow(dead_code)]
    size: usize,
}

/// Trace sampling sets this header on some requests only, so it must not split a batch.
const FTV1_HEADER_NAME: http::HeaderName =
    http::HeaderName::from_static("apollo-federation-include-trace");

fn same_headers(a: &http::HeaderMap, b: &http::HeaderMap) -> bool {
    let without_trace = |headers: &http::HeaderMap| {
        headers
            .iter()
            .filter(|(name, _)| **name != FTV1_HEADER_NAME)
            .count()
    };
    without_trace(a) == without_trace(b)
        && a.iter()
            .filter(|(name, _)| **name != FTV1_HEADER_NAME)
            .all(|(name, _)| a.get_all(name).iter().eq(b.get_all(name).iter()))
}

impl Batch {
    /// Creates a new batch, spawning an async task for handling updates to the
    /// batch lifecycle.
    pub(super) fn spawn_handler(size: usize, source: BatchSource) -> Self {
        tracing::debug!("New batch created with size {size}");

        // Create the message channel pair for sending update events to the spawned task
        let (spawn_tx, mut rx) = mpsc::channel(size);

        // Populate Senders
        let mut senders = vec![];

        for _ in 0..size {
            senders.push(Some(spawn_tx.clone()));
        }

        let spawn_handle = tokio::spawn(async move {
            /// Helper struct for keeping track of the state of each individual BatchQuery
            ///
            #[derive(Debug)]
            struct BatchQueryState {
                registered: HashSet<Arc<QueryHash>>,
                committed: HashSet<Arc<QueryHash>>,
                cancelled: HashSet<Arc<QueryHash>>,
            }

            impl BatchQueryState {
                // We are ready when everything we registered is in either cancelled or
                // committed.
                fn is_ready(&self) -> bool {
                    self.registered.difference(&self.committed.union(&self.cancelled).cloned().collect()).collect::<Vec<_>>().is_empty()
                }
            }

            // Progressively track the state of the various batch fetches that we expect to see. Keys are batch
            // indices.
            let mut batch_state: HashMap<usize, BatchQueryState> = HashMap::with_capacity(size);

            // We also need to keep track of all requests we need to make and their send handles
            let mut requests: Vec<Vec<BatchQueryInfo>> =
                Vec::from_iter((0..size).map(|_| Vec::new()));

            tracing::debug!("Batch about to await messages...");
            // Start handling messages from various portions of the request lifecycle
            // When recv() returns None, we want to stop processing messages
            while let Some(msg) = rx.recv().await {
                match msg {
                    BatchHandlerMessage::Cancel { index, reason } => {
                        // Log the reason for cancelling, update the state
                        tracing::debug!("Cancelling index: {index}, {reason}");

                        if let Some(state) = batch_state.get_mut(&index) {
                            // Short-circuit any requests that are waiting for this cancelled request to complete.
                            let cancelled_requests = std::mem::take(&mut requests[index]);
                            for BatchQueryInfo { sender, subgraph_name, .. } in cancelled_requests {
                                let err = Box::new(FetchError::SubrequestBatchingError {
                                    service: subgraph_name.to_string(),
                                    reason: format!("request cancelled: {reason}"),
                                });

                                match sender.send(Err(err)) {
                                    Ok(_) => {},
                                    Err(Ok(_)) => unreachable!(),
                                    Err(Err(log_error)) => {
                                        tracing::error!(
                                            service = subgraph_name.to_string(),
                                            error = ?log_error,
                                            "failed to notify waiter that request is cancelled",
                                        );
                                    }
                                }
                            }

                            // Clear out everything that has committed, now that they are cancelled, and
                            // mark everything as having been cancelled.
                            state.committed.clear();
                            state.cancelled = state.registered.clone();
                        }
                    }

                    BatchHandlerMessage::Begin {
                        index,
                        query_hashes,
                    } => {
                        tracing::debug!("Beginning batch for index {index} with {query_hashes:?}");

                        batch_state.insert(
                            index,
                            BatchQueryState {
                                cancelled: HashSet::with_capacity(query_hashes.len()),
                                committed: HashSet::with_capacity(query_hashes.len()),
                                registered: HashSet::from_iter(query_hashes),
                            },
                        );
                    }

                    BatchHandlerMessage::Progress(progress) => {
                        // Progress the index
                        let BatchHandlerMessageProgress {
                            index,
                            http_client,
                            request,
                            response_sender,
                            span_context,
                            subgraph_name,
                            metrics,
                        } = *progress;

                        tracing::debug!("Progress index: {index}");

                        if let Some(state) = batch_state.get_mut(&index) {
                            state.committed.insert(get_query_hash(&request));
                        }

                        Span::current().add_link(span_context.span().span_context().clone());
                        requests[index].push(BatchQueryInfo {
                            http_client,
                            request,
                            sender: response_sender,
                            subgraph_name,
                            metrics,
                        })
                    }
                }
            }

            // Make sure that we are actually ready and haven't forgotten to update something somewhere
            if batch_state.values().any(|f| !f.is_ready()) {
                tracing::error!("All senders for the batch have dropped before reaching the ready state: {batch_state:#?}");
                // There's not much else we can do, so perform an early return
                return Err(SubgraphBatchingError::ProcessingFailed("batch senders not ready when required".to_string()).into());
            }

            tracing::debug!("Assembling {size} requests into batches");

            // We now have a bunch of requests which are organised by index and we would like to
            // convert them into a bunch of requests organised by service...

            let all_in_one: Vec<_> = requests.into_iter().flatten().collect();

            // Now build up a Service oriented view to use in constructing our batches. A batch
            // goes out as one HTTP request, so only requests to the same URL with the same
            // headers share one.
            let mut svc_map: Vec<(String, Vec<BatchQueryInfo>)> = Vec::new();
            for info in all_in_one {
                let same_destination = |(service, batch): &&mut (String, Vec<BatchQueryInfo>)| {
                    let first = &batch[0].request.http_request;
                    let request = &info.request.http_request;
                    *service == *info.subgraph_name
                        && first.method() == request.method()
                        && first.uri() == request.uri()
                        && same_headers(first.headers(), request.headers())
                };
                match svc_map.iter_mut().find(same_destination) {
                    Some((_, batch)) => batch.push(info),
                    None => svc_map.push((info.subgraph_name.to_string(), vec![info])),
                }
            }

            super::join_batch_requests_layer::process_batches(svc_map, source).await?;
            Ok(())
        }.instrument(tracing::info_span!("batch_request", size)));

        Self {
            senders: PMutex::new(senders),
            spawn_handle,
            size,
        }
    }

    /// Create a batch query for a specific index in this batch
    ///
    /// This function may fail if the index doesn't exist or has already been taken
    pub(super) fn query_for_index(
        batch: Arc<Batch>,
        index: usize,
    ) -> Result<BatchQuery, SubgraphBatchingError> {
        let mut guard = batch.senders.lock();
        // It's a serious error if we try to get a query at an index which doesn't exist or which has already been taken
        if index >= guard.len() {
            return Err(SubgraphBatchingError::ProcessingFailed(format!(
                "tried to retriever sender for index: {index} which does not exist"
            )));
        }
        let opt_sender = std::mem::take(&mut guard[index]);
        if opt_sender.is_none() {
            return Err(SubgraphBatchingError::ProcessingFailed(format!(
                "tried to retriever sender for index: {index} which has already been taken"
            )));
        }
        drop(guard);
        Ok(BatchQuery {
            index,
            sender: Arc::new(Mutex::new(opt_sender)),
            remaining: Arc::new(AtomicUsize::new(0)),
            batch,
        })
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        // Failsafe: make sure that we kill the background task if the batch itself is dropped
        self.spawn_handle.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use http::header::ACCEPT;
    use http::header::CONTENT_TYPE;
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers;

    use super::Batch;
    use crate::Context;
    use crate::TestHarness;
    use crate::graphql;
    use crate::graphql::Request;
    use crate::layers::ServiceExt as LayerExt;
    use crate::plugins::batching::metrics::BatchMetrics;
    use crate::plugins::batching::metrics::BatchSource;
    use crate::services::http::HttpRequest;
    use crate::services::http::HttpResponse;
    use crate::services::router;
    use crate::services::router::body;
    use crate::services::subgraph;
    use crate::services::subgraph::http::APPLICATION_JSON_HEADER_VALUE;
    use crate::spec::QueryHash;

    fn metrics() -> Arc<BatchMetrics> {
        Arc::new(BatchMetrics::new())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_rejects_index_out_of_bounds() {
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        assert!(Batch::query_for_index(batch.clone(), 2).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_rejects_duplicated_index_get() {
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        assert!(Batch::query_for_index(batch.clone(), 0).is_ok());
        assert!(Batch::query_for_index(batch.clone(), 0).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_limits_the_number_of_cancelled_sends() {
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        let bq = Batch::query_for_index(batch.clone(), 0).expect("its a valid index");

        assert!(
            bq.set_query_hashes(vec![Arc::new(QueryHash::default())])
                .await
                .is_ok()
        );
        assert!(!bq.finished());
        assert!(bq.signal_cancelled("why not?".to_string()).await.is_ok());
        assert!(bq.finished());
        assert!(
            bq.signal_cancelled("only once though".to_string())
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_limits_the_number_of_progressed_sends() {
        let (mock, handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        let bq = Batch::query_for_index(batch.clone(), 0).expect("its a valid index");

        let http_client = mock.boxed_clone();

        let body = serde_json::to_vec(&graphql::Request::default()).unwrap();
        let request = HttpRequest {
            http_request: http::Request::builder()
                .body(body::from_bytes(body.clone()))
                .unwrap(),
            context: Context::new(),
        };
        assert!(
            bq.set_query_hashes(vec![Arc::new(QueryHash::default())])
                .await
                .is_ok()
        );
        assert!(!bq.finished());

        assert!(
            bq.signal_progress("whatever".into(), http_client.clone(), request, metrics())
                .await
                .is_ok()
        );
        assert!(bq.finished());

        let request = HttpRequest {
            http_request: http::Request::builder()
                .body(body::from_bytes(body.clone()))
                .unwrap(),
            context: Context::new(),
        };
        assert!(
            bq.signal_progress("whatever".into(), http_client, request, metrics())
                .await
                .is_err()
        );

        // We're only finishing one of two batch queries in this test,
        // so we should not see a subgraph request actually being sent.
        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_limits_the_number_of_mixed_sends() {
        let (mock, handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        let bq = Batch::query_for_index(batch.clone(), 0).expect("its a valid index");

        let http_client = mock.boxed_clone();
        let body = serde_json::to_vec(&graphql::Request::default()).unwrap();
        let request = HttpRequest {
            http_request: http::Request::builder()
                .body(body::from_bytes(body))
                .unwrap(),
            context: Context::new(),
        };
        assert!(
            bq.set_query_hashes(vec![Arc::new(QueryHash::default())])
                .await
                .is_ok()
        );
        assert!(!bq.finished());
        assert!(
            bq.signal_progress("whatever".into(), http_client, request, metrics())
                .await
                .is_ok()
        );
        assert!(bq.finished());
        assert!(
            bq.signal_cancelled("only once though".to_string())
                .await
                .is_err()
        );

        // We're only finishing one of two batch queries in this test,
        // so we should not see a subgraph request actually being sent.
        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_limits_the_number_of_mixed_sends_two_query_hashes() {
        let (mock, handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        let bq = Batch::query_for_index(batch.clone(), 0).expect("its a valid index");

        let http_client = mock.boxed_clone();
        let body = serde_json::to_vec(&graphql::Request::default()).unwrap();
        let request = HttpRequest {
            http_request: http::Request::builder()
                .body(body::from_bytes(body))
                .unwrap(),
            context: Context::new(),
        };
        let qh = Arc::new(QueryHash::default());
        assert!(bq.set_query_hashes(vec![qh.clone(), qh]).await.is_ok());
        assert!(!bq.finished());
        assert!(
            bq.signal_progress("whatever".into(), http_client, request, metrics())
                .await
                .is_ok()
        );
        assert!(!bq.finished());
        assert!(
            bq.signal_cancelled("only twice though".to_string())
                .await
                .is_ok()
        );
        assert!(bq.finished());
        assert!(
            bq.signal_cancelled("only twice though".to_string())
                .await
                .is_err()
        );

        // We're only finishing one of two batch queries in this test,
        // so we should not see a subgraph request actually being sent.
        crate::plugin::test::assert_no_mock_calls(handle).await;
    }

    fn expect_batch(request: &wiremock::Request) -> ResponseTemplate {
        let requests: Vec<Request> = request.body_json().unwrap();

        // Extract info about this operation
        let (subgraph, count): (String, usize) = {
            let re = regex::Regex::new(r"entry([AB])\(count: ?([0-9]+)\)").unwrap();
            let captures = re.captures(requests[0].query.as_ref().unwrap()).unwrap();

            (captures[1].to_string(), captures[2].parse().unwrap())
        };

        // We should have gotten `count` elements
        assert_eq!(requests.len(), count);

        // Each element should have be for the specified subgraph and should have a field selection
        // of index.
        // Note: The router appends info to the query, so we append it at this check
        for (index, request) in requests.into_iter().enumerate() {
            assert_eq!(
                request.query,
                Some(format!(
                    "query op{index}__{}__0 {{ entry{}(count: {count}) {{ index }} }}",
                    subgraph.to_lowercase(),
                    subgraph
                ))
            );
        }

        ResponseTemplate::new(200).set_body_json(
            (0..count)
                .map(|index| {
                    serde_json::json!({
                        "data": {
                            format!("entry{subgraph}"): {
                                "index": index
                            }
                        }
                    })
                })
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_matches_subgraph_request_ids_to_responses() {
        // Create a wiremock server for each handler
        let mock_server = MockServer::start().await;
        mock_server
            .register(
                wiremock::Mock::given(matchers::method("POST"))
                    .and(matchers::path("/a"))
                    .respond_with(expect_batch)
                    .expect(1),
            )
            .await;

        let schema = include_str!("../../../tests/fixtures/batching/schema.graphql");
        let service = TestHarness::builder()
            .configuration_json(serde_json::json!({
                "include_subgraph_errors": {
                    "all": true
                },
                "batching": {
                    "enabled": true,
                    "mode": "batch_http_link",
                    "subgraph": {
                        "all": {
                            "enabled": true
                        }
                    }
                },
                "override_subgraph_url": {
                    "a": format!("{}/a", mock_server.uri())
                },
            }))
            .unwrap()
            .schema(schema)
            .subgraph_hook(move |_subgraph_name, service| {
                service
                    .map_future_with_request_data(
                        |r: &subgraph::Request| r.id.clone(),
                        |id, f| async move {
                            let r: subgraph::ServiceResult = f.await;
                            assert_eq!(id, r.as_ref().map(|r| r.id.clone()).unwrap());
                            r
                        },
                    )
                    .boxed_clone()
            })
            .with_subgraph_network_requests()
            .build_router()
            .await
            .unwrap();

        let requests: Vec<_> = (0..3)
            .map(|index| {
                graphql::Request::builder()
                    .query(format!("query op{index}{{ entryA(count: 3) {{ index }} }}"))
                    .build()
            })
            .collect();
        let request = serde_json::to_value(requests).unwrap();

        let context = Context::new();
        let request = router::Request {
            context,
            router_request: http::Request::builder()
                .method("POST")
                .header(CONTENT_TYPE, "application/json")
                .header(ACCEPT, "application/json")
                .body(body::from_bytes(serde_json::to_vec(&request).unwrap()))
                .unwrap(),
        };

        let response = service
            .oneshot(request)
            .await
            .unwrap()
            .next_response()
            .await
            .unwrap()
            .unwrap();

        let response: serde_json::Value = serde_json::from_slice(&response).unwrap();
        insta::assert_json_snapshot!(response);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn it_sends_batched_request() {
        let (mock, mut handle) = tower_test::mock::pair::<HttpRequest, HttpResponse>();
        let batch = Arc::new(Batch::spawn_handler(2, BatchSource::Client));

        let http_client = mock.boxed_clone();

        let query1 = Batch::query_for_index(batch.clone(), 0).unwrap();
        let query2 = Batch::query_for_index(batch.clone(), 1).unwrap();

        let body =
            serde_json::to_vec(&graphql::Request::builder().query("{ field1 }").build()).unwrap();
        let request1 = HttpRequest {
            http_request: http::Request::builder()
                .body(body::from_bytes(body))
                .unwrap(),
            context: Context::new(),
        };

        let body =
            serde_json::to_vec(&graphql::Request::builder().query("{ field2 }").build()).unwrap();
        let request2 = HttpRequest {
            http_request: http::Request::builder()
                .body(body::from_bytes(body))
                .unwrap(),
            context: Context::new(),
        };

        // We have to provide pre-readied HTTP clients.
        let client1 = http_client.clone().ready_oneshot().await.unwrap();
        let response1 = query1
            .signal_progress("a".into(), client1, request1, metrics())
            .await
            .unwrap();
        let client2 = http_client.clone().ready_oneshot().await.unwrap();
        let response2 = query2
            .signal_progress("a".into(), client2, request2, metrics())
            .await
            .unwrap();

        let (request, responder) =
            tokio::time::timeout(Duration::from_secs(5), handle.next_request())
                .await
                .expect("should get a request")
                .expect("service closed without request?");

        let body = request
            .http_request
            .into_body()
            .collect()
            .await
            .expect("should read subgraph request body");
        let (body1, body2) =
            serde_json::from_slice::<(graphql::Request, graphql::Request)>(&body.to_bytes())
                .expect("should have a two-element array json body");
        assert_eq!(body1.query.as_deref(), Some("{ field1 }"));
        assert_eq!(body2.query.as_deref(), Some("{ field2 }"));

        responder.send_response(HttpResponse {
            http_response: http::Response::builder()
                .header(CONTENT_TYPE, APPLICATION_JSON_HEADER_VALUE.clone())
                .body(router::body::from_bytes(
                    r#"[
                    { "data": { "field1": "value1" } },
                    { "data": { "field2": "value2" } }
                ]"#,
                ))
                .unwrap(),
            context: request.context,
        });

        // Check that the batch response was split up correctly
        let response1 = response1
            .await
            .expect("channel should be open")
            .expect("successful response");
        let response1 = body::into_bytes(response1.http_response.into_body())
            .await
            .unwrap();
        let response1: graphql::Response = serde_json::from_slice(&response1).unwrap();

        assert_eq!(
            response1.data,
            Some(serde_json_bytes::json!({ "field1": "value1" }))
        );

        let response2 = response2
            .await
            .expect("channel should be open")
            .expect("successful response");
        let response2 = body::into_bytes(response2.http_response.into_body())
            .await
            .unwrap();
        let response2: graphql::Response = serde_json::from_slice(&response2).unwrap();
        assert_eq!(
            response2.data,
            Some(serde_json_bytes::json!({ "field2": "value2" }))
        );

        // Only 1 call is expected
        drop(http_client);
        crate::plugin::test::assert_no_mock_calls(handle).await;
    }
}
